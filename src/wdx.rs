use std::{
    cmp::Ordering as Comparison,
    ffi::{CStr, CString, OsStr, c_char, c_int, c_void},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use rustix::fs::{OFlags, fcntl_setfl};

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_VALUE_REPLY: usize = 8192;
const MAX_FIELDS_REPLY: usize = 1024 * 1024;
const WORKER: &str = "--wdx-read";

#[derive(Clone)]
pub struct Filter {
    pub plugin: PathBuf,
    pub field: String,
    predicate: Predicate,
}

#[derive(Clone)]
enum Predicate {
    Contains(String),
    Integer(Operator, i64),
    Real(Operator, f64),
}

#[derive(Clone, Copy)]
enum Operator {
    Equal,
    AtLeast,
    AtMost,
}

impl Operator {
    fn from_index(index: u32) -> Result<Self, String> {
        match index {
            1 => Ok(Self::Equal),
            2 => Ok(Self::AtLeast),
            3 => Ok(Self::AtMost),
            _ => Err(crate::tr!("Выберите оператор сравнения.").into()),
        }
    }

    fn matches(self, order: Comparison) -> bool {
        match self {
            Self::Equal => order.is_eq(),
            Self::AtLeast => order.is_ge(),
            Self::AtMost => order.is_le(),
        }
    }
}

pub struct Field {
    pub name: String,
    pub kind: u8,
}

pub fn is_numeric(kind: u8) -> bool {
    matches!(kind, 1..=3)
}

fn plugin_path(plugin: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(plugin.trim());
    if path.is_absolute()
        && path.is_file()
        && matches!(
            path.extension().and_then(OsStr::to_str),
            Some("wdx" | "so" | "lua")
        )
    {
        Ok(path)
    } else {
        Err(crate::tr!("Укажите полный путь к Linux-плагину .wdx, .so или .lua.").into())
    }
}

fn number(value: &str) -> Option<f64> {
    value
        .trim()
        .replace(',', ".")
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn parse_fields(reply: &str) -> Vec<Field> {
    reply
        .lines()
        .filter_map(|line| {
            let (kind, name) = line.split_once('\t')?;
            let kind = kind.parse::<u8>().ok()?;
            (kind > 0 && !name.is_empty() && !name.chars().any(char::is_control)).then(|| Field {
                name: name.into(),
                kind,
            })
        })
        .take(512)
        .collect()
}

pub fn fields(plugin: &str, cancel: &AtomicBool) -> Result<Vec<Field>, String> {
    let reply = run_worker(&plugin_path(plugin)?, "", None, cancel)?;
    let fields = parse_fields(&reply);
    if fields.is_empty() {
        return Err(crate::tr!("Плагин не вернул поддерживаемых полей.").into());
    }
    Ok(fields)
}

impl Filter {
    pub fn new(
        plugin: &str,
        field: Option<(&str, u8)>,
        value: &str,
        operator: u32,
    ) -> Result<Option<Self>, String> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(None);
        }
        let (field, kind) = field.ok_or(crate::tr!(
            "Загрузите поля плагина и выберите поле для поиска."
        ))?;
        let predicate = if operator == 0 {
            Predicate::Contains(value.to_lowercase())
        } else {
            let op = Operator::from_index(operator)?;
            match kind {
                1 | 2 => Predicate::Integer(
                    op,
                    value
                        .parse()
                        .map_err(|_| crate::tr!("Введите целое число для сравнения."))?,
                ),
                3 => Predicate::Real(
                    op,
                    number(value).ok_or(crate::tr!("Введите число для сравнения."))?,
                ),
                _ => return Err(crate::tr!("Это поле не поддерживает числовое сравнение.").into()),
            }
        };
        Ok(Some(Self {
            plugin: plugin_path(plugin)?,
            field: field.into(),
            predicate,
        }))
    }

    pub fn matches(&self, value: &str) -> bool {
        match self.predicate {
            Predicate::Contains(ref needle) => value.to_lowercase().contains(needle),
            Predicate::Integer(op, expected) => value
                .trim()
                .parse::<i64>()
                .is_ok_and(|actual| op.matches(actual.cmp(&expected))),
            Predicate::Real(op, expected) => number(value)
                .and_then(|actual| actual.partial_cmp(&expected))
                .is_some_and(|order| op.matches(order)),
        }
    }

    pub fn read(&self, file: Option<&Path>, cancel: &AtomicBool) -> Result<String, String> {
        run_worker(&self.plugin, &self.field, file, cancel)
    }
}

fn run_worker(
    plugin: &Path,
    field: &str,
    file: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let mut command = if plugin.extension() == Some(OsStr::new("lua")) {
        let mut command = Command::new("luajit");
        command.args(["-e", LUA_WORKER, "-"]);
        command
            .env_remove("LUA_INIT")
            .env_remove("LUA_PATH")
            .env_remove("LUA_CPATH");
        command
    } else {
        let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
        command.arg(WORKER);
        command
    };
    command.arg(plugin).arg(field);
    if let Some(file) = file {
        command.arg(file);
    }
    let max_reply = if field.is_empty() {
        MAX_FIELDS_REPLY
    } else {
        MAX_VALUE_REPLY
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| crate::trf!("Не удалось запустить WDX-плагин: {error}", error = error))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let result = (|| {
        fcntl_setfl(&stdout, OFlags::NONBLOCK).map_err(|error| error.to_string())?;
        let start = Instant::now();
        let mut reply = Vec::new();
        let mut buf = [0; 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(crate::tr!("Поиск остановлен.").into());
            }
            if start.elapsed() >= TIMEOUT {
                return Err(crate::tr!("WDX-плагин не ответил за 3 секунды.").into());
            }
            match stdout.read(&mut buf) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                        if !status.success() {
                            return Err(crate::trf!(
                                "Сбой WDX-плагина ({status}).",
                                status = status
                            ));
                        }
                        let reply = String::from_utf8_lossy(&reply);
                        return match reply.split_once('\n') {
                            Some(("value", value)) => Ok(value.to_string()),
                            Some(("error", error)) => Err(error.to_string()),
                            _ => Err(crate::tr!("WDX-плагин вернул некорректный ответ.").into()),
                        };
                    }
                }
                Ok(size) => {
                    reply.extend_from_slice(&buf[..size]);
                    if reply.len() > max_reply {
                        return Err(crate::tr!("Ответ WDX-плагина слишком велик.").into());
                    }
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error.to_string()),
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

const LUA_WORKER: &str = r#"
local ok, value = pcall(function()
    local plugin, field, file = arg[1], arg[2], arg[3]
    package.path = plugin:match("^(.*/)") .. "?.lua;" .. package.path
    io.popen, os.execute = nil, nil
    assert(loadfile(plugin))()
    if ContentSetDefaultParams then ContentSetDefaultParams("", 2, 0) end
    local fields = {}
    for i = 0, 511 do
        local name, _, kind = ContentGetSupportedField(i)
        if not kind or kind == 0 then break end
        if field == "" then
            if type(name) == "string" and name ~= "" and not name:find("[%c]") then
                fields[#fields + 1] = kind .. "\t" .. name
            end
        elseif name == field then
            if not file then return "" end
            local result = ContentGetValue(file, i, 0, 0)
            if result == nil then return "" end
            if type(result) == "number" and kind >= 1 and kind <= 3 then
                if (kind == 1 or kind == 2) and result % 1 == 0 then
                    return string.format("%.0f", result)
                end
                return string.format("%.17g", result)
            end
            return tostring(result)
        end
    end
    if field == "" then return table.concat(fields, "\n") end
    error("Unknown WDX field: " .. field, 0)
end)
io.write(ok and "value\n" or "error\n", value)
"#;

pub fn maybe_run_worker() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER)) {
        return false;
    }
    let result = (|| {
        let plugin = args.next().ok_or("Missing plugin path")?;
        let field = args.next().ok_or("Missing field")?;
        let file = args.next();
        native_value(&plugin, &field, file.as_deref())
    })();
    match result {
        Ok(value) => print!("value\n{value}"),
        Err(error) => print!("error\n{error}"),
    }
    true
}

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

fn native_value(plugin: &OsStr, field: &OsStr, file: Option<&OsStr>) -> Result<String, String> {
    type GetField = unsafe extern "C" fn(c_int, *mut c_char, *mut c_char, c_int) -> c_int;
    type GetValue =
        unsafe extern "C" fn(*mut c_char, c_int, c_int, *mut c_void, c_int, c_int) -> c_int;
    let c_string =
        |value: &OsStr| CString::new(value.as_bytes()).map_err(|error| error.to_string());
    let plugin = c_string(plugin)?;
    // This worker owns the library until exit. The two exports use the Linux WDX C ABI.
    unsafe {
        let handle = dlopen(plugin.as_ptr(), 2); // RTLD_NOW
        if handle.is_null() {
            let error = dlerror();
            return Err(if error.is_null() {
                "Не удалось открыть WDX-плагин.".into()
            } else {
                CStr::from_ptr(error).to_string_lossy().into_owned()
            });
        }
        let get_field = dlsym(handle, c"ContentGetSupportedField".as_ptr());
        let get_value = dlsym(handle, c"ContentGetValue".as_ptr());
        if get_field.is_null() || get_value.is_null() {
            return Err("В библиотеке отсутствуют функции WDX.".into());
        }
        let get_field: GetField = std::mem::transmute(get_field);
        let get_value: GetValue = std::mem::transmute(get_value);
        let mut fields = String::new();
        for index in 0..512 {
            let mut name = [0u8; 1024];
            let mut units = [0u8; 1024];
            let kind = get_field(
                index,
                name.as_mut_ptr().cast(),
                units.as_mut_ptr().cast(),
                name.len() as c_int,
            );
            if kind <= 0 {
                break;
            }
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            if field.is_empty() {
                if matches!(kind, 1..=3 | 6..=8) && !name.is_empty() {
                    if let Ok(name) = std::str::from_utf8(name) {
                        if !name.chars().any(char::is_control) {
                            use std::fmt::Write;
                            let _ = writeln!(fields, "{kind}\t{name}");
                        }
                    }
                }
                continue;
            }
            if name != field.as_bytes() {
                continue;
            }
            if !matches!(kind, 1..=3 | 6..=8) {
                return Err("Тип этого поля WDX пока не поддерживается.".into());
            }
            let Some(file) = file else {
                return Ok(String::new());
            };
            let mut file = c_string(file)?.into_bytes_with_nul();
            let mut value = [0u64; 512];
            let buffer = value.as_mut_ptr().cast();
            let kind = get_value(file.as_mut_ptr().cast(), index, 0, buffer, 4096, 0);
            return match kind {
                1 => Ok(buffer.cast::<i32>().read().to_string()),
                2 => Ok(buffer.cast::<i64>().read().to_string()),
                3 => Ok(buffer.cast::<f64>().read().to_string()),
                6 => Ok((buffer.cast::<i32>().read() != 0).to_string()),
                7 | 8 => {
                    let bytes = std::slice::from_raw_parts(buffer.cast::<u8>(), 4096);
                    Ok(String::from_utf8_lossy(
                        bytes.split(|byte| *byte == 0).next().unwrap_or_default(),
                    )
                    .into_owned())
                }
                -5..=-2 => Ok(String::new()),
                _ => Err(format!("Неподдерживаемый результат WDX ({kind}).")),
            };
        }
        if field.is_empty() {
            return Ok(fields);
        }
    }
    Err(format!(
        "Поле WDX «{}» не найдено.",
        field.to_string_lossy()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_finite_numeric_fields_instead_of_matching_substrings() {
        let mut filter = Filter {
            plugin: PathBuf::new(),
            field: "Width".into(),
            predicate: Predicate::Integer(Operator::AtLeast, 1920),
        };
        assert!(filter.matches("1920"));
        assert!(!filter.matches("1919"));
        assert!(!filter.matches("NaN"));
        assert!(!filter.matches(""));
        filter.predicate = Predicate::Real(Operator::AtMost, 2.5);
        assert!(filter.matches("2,5"));
        assert!(!filter.matches("2.51"));
        assert!(!filter.matches("inf"));
    }

    #[test]
    fn compares_adjacent_64_bit_integers_without_rounding() {
        let filter = Filter {
            plugin: PathBuf::new(),
            field: "Frames".into(),
            predicate: Predicate::Integer(Operator::Equal, 9_007_199_254_740_993),
        };
        assert!(filter.matches("9007199254740993"));
        assert!(!filter.matches("9007199254740992"));
    }

    #[test]
    fn parses_long_field_lists_and_preserves_numeric_types() {
        let mut reply = String::from("0\tInvalid\n1\tHas\tTab\n2\tFrames\n3\tFrame rate\n");
        for i in 0..510 {
            reply.push_str(&format!("8\tAn example searchable metadata field {i}\n"));
        }
        assert!(reply.len() > MAX_VALUE_REPLY);
        let fields = parse_fields(&reply);
        assert_eq!(fields.len(), 512);
        assert_eq!(fields[0].name, "Frames");
        assert_eq!(fields[0].kind, 2);
        assert_eq!(fields[1].kind, 3);
        assert!(!is_numeric(fields[511].kind));
    }
}
