use std::{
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
const MAX_REPLY: usize = 8192;
const WORKER: &str = "--wdx-read";

#[derive(Clone)]
pub struct Filter {
    pub plugin: PathBuf,
    pub field: String,
    pub value: String,
}

impl Filter {
    pub fn new(plugin: &str, field: &str, value: &str) -> Result<Option<Self>, String> {
        let (plugin, field) = (plugin.trim(), field.trim());
        if plugin.is_empty() && field.is_empty() && value.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(plugin);
        if !path.is_absolute()
            || !path.is_file()
            || !matches!(
                path.extension().and_then(OsStr::to_str),
                Some("wdx" | "so" | "lua")
            )
        {
            return Err("Укажите полный путь к Linux-плагину .wdx, .so или .lua.".into());
        }
        if field.is_empty() || value.is_empty() {
            return Err("Введите имя поля плагина и значение для поиска.".into());
        }
        Ok(Some(Self {
            plugin: path,
            field: field.into(),
            value: value.to_lowercase(),
        }))
    }

    pub fn read(&self, file: Option<&Path>, cancel: &AtomicBool) -> Result<String, String> {
        let mut command = if self.plugin.extension() == Some(OsStr::new("lua")) {
            let mut command = Command::new("luajit");
            command.args(["-e", LUA_WORKER, "-"]);
            command
                .env_remove("LUA_INIT")
                .env_remove("LUA_PATH")
                .env_remove("LUA_CPATH");
            command
        } else {
            let mut command =
                Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
            command.arg(WORKER);
            command
        };
        command.arg(&self.plugin).arg(&self.field);
        if let Some(file) = file {
            command.arg(file);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("Не удалось запустить WDX-плагин: {error}"))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let result = (|| {
            fcntl_setfl(&stdout, OFlags::NONBLOCK).map_err(|error| error.to_string())?;
            let start = Instant::now();
            let mut reply = Vec::new();
            let mut buf = [0; 1024];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Поиск остановлен.".into());
                }
                if start.elapsed() >= TIMEOUT {
                    return Err("WDX-плагин не ответил за 3 секунды.".into());
                }
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                            if !status.success() {
                                return Err(format!("Сбой WDX-плагина ({status})."));
                            }
                            let reply = String::from_utf8_lossy(&reply);
                            return match reply.split_once('\n') {
                                Some(("value", value)) => Ok(value.to_string()),
                                Some(("error", error)) => Err(error.to_string()),
                                _ => Err("WDX-плагин вернул некорректный ответ.".into()),
                            };
                        }
                    }
                    Ok(size) => {
                        reply.extend_from_slice(&buf[..size]);
                        if reply.len() > MAX_REPLY {
                            return Err("Ответ WDX-плагина слишком велик.".into());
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
}

const LUA_WORKER: &str = r#"
local ok, value = pcall(function()
    local plugin, field, file = arg[1], arg[2], arg[3]
    package.path = plugin:match("^(.*/)") .. "?.lua;" .. package.path
    io.popen, os.execute = nil, nil
    assert(loadfile(plugin))()
    if ContentSetDefaultParams then ContentSetDefaultParams("", 2, 0) end
    for i = 0, 511 do
        local name, _, kind = ContentGetSupportedField(i)
        if not kind or kind == 0 then break end
        if name == field then
            if not file then return "" end
            local result = ContentGetValue(file, i, 0, 0)
            if result == nil then return "" end
            return tostring(result)
        end
    end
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
            if name.split(|byte| *byte == 0).next() != Some(field.as_bytes()) {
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
    }
    Err(format!(
        "Поле WDX «{}» не найдено.",
        field.to_string_lossy()
    ))
}
