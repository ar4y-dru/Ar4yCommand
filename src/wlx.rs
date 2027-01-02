use std::{
    ffi::{OsStr, OsString, c_char, c_int, c_void},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    plugin_encoding::decode_c_chars,
    plugin_loader::Library,
    plugin_worker::{self, WorkerMessages},
};

mod display;
mod protocol;
pub use display::{Display, Event, Frame};

const WORKER: &str = "--wlx-worker";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DETECT_STRING: usize = 2048;

#[repr(C)]
pub struct ListDefaultParamStruct {
    pub size: c_int,
    pub plugin_interface_version_low: u32,
    pub plugin_interface_version_high: u32,
    pub default_ini_name: [c_char; 260],
}

type ListLoad = unsafe extern "C" fn(*mut c_void, *mut c_char, c_int) -> *mut c_void;
type ListCloseWindow = unsafe extern "C" fn(*mut c_void);
type ListGetDetectString = unsafe extern "C" fn(*mut c_char, c_int);
type ListSetDefaultParams = unsafe extern "C" fn(*mut ListDefaultParamStruct);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WlxProbe {
    pub detect_string: String,
    pub has_wide_load: bool,
    pub has_close_window: bool,
    pub has_set_default_params: bool,
}

fn default_params() -> ListDefaultParamStruct {
    ListDefaultParamStruct {
        size: std::mem::size_of::<ListDefaultParamStruct>() as c_int,
        plugin_interface_version_low: 0,
        plugin_interface_version_high: 2,
        default_ini_name: [0; 260],
    }
}

fn native_probe(plugin: &Path) -> Result<WlxProbe, String> {
    let dir;
    let library = Library::open(plugin, crate::tr!("Не удалось открыть WLX-плагин."))?;
    let (wide_load, close, detect, set_defaults) = unsafe {
        let load = library.symbol::<ListLoad>(c"ListLoad");
        let wide_load = library.symbol::<ListLoad>(c"ListLoadW");
        let close = library.symbol::<ListCloseWindow>(c"ListCloseWindow");
        let detect = library.symbol::<ListGetDetectString>(c"ListGetDetectString");
        let set_defaults = library.symbol::<ListSetDefaultParams>(c"ListSetDefaultParams");
        if load.is_none() && wide_load.is_none() {
            return Err(crate::tr!("В библиотеке WLX отсутствуют обязательные функции.").into());
        }
        (wide_load, close, detect, set_defaults)
    };
    if let Some(set_defaults) = set_defaults {
        use std::os::unix::ffi::OsStrExt;
        dir = tempfile::Builder::new()
            .prefix(".ar4y-wlx-ini-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let ini = dir.path().join("ar4ycommander.ini");
        let mut params = default_params();
        if ini.as_os_str().len() >= params.default_ini_name.len() {
            return Err(crate::tr!("Слишком длинный путь к файлу настроек плагина.").into());
        }
        for (to, &byte) in params
            .default_ini_name
            .iter_mut()
            .zip(ini.as_os_str().as_bytes())
        {
            *to = byte as c_char;
        }
        unsafe {
            set_defaults(&mut params);
        }
    }
    let detect_string = if let Some(detect) = detect {
        let mut buffer = vec![0 as c_char; MAX_DETECT_STRING];
        unsafe {
            detect(buffer.as_mut_ptr(), MAX_DETECT_STRING as c_int);
        }
        buffer[MAX_DETECT_STRING - 1] = 0;
        decode_c_chars(&buffer)
    } else {
        String::new()
    };
    Ok(WlxProbe {
        detect_string,
        has_wide_load: wide_load.is_some(),
        has_close_window: close.is_some(),
        has_set_default_params: set_defaults.is_some(),
    })
}

fn probe(plugin: &Path, cancelled: &dyn Fn() -> bool) -> Result<WlxProbe, String> {
    let args = [OsString::from("probe"), plugin.as_os_str().to_owned()];
    plugin_worker::run_worker(
        ".ar4y-wlx-",
        WORKER,
        &args,
        TIMEOUT,
        Some(cancelled),
        WorkerMessages {
            create_dir: crate::tr!("Не удалось создать временную папку WLX: {error}"),
            spawn: crate::tr!("Не удалось запустить WLX-плагин: {error}"),
            timeout: crate::tr!("WLX-плагин не ответил вовремя."),
            cancelled: crate::tr!("Операция прервана."),
            failed: crate::tr!("Сбой WLX-плагина ({status})."),
            invalid_response: crate::tr!("WLX-плагин вернул некорректный ответ."),
        },
        |value| {
            serde_json::from_str(value).map_err(|error| {
                crate::trf!(
                    "WLX-плагин вернул некорректный ответ: {error}",
                    error = error
                )
            })
        },
    )
}

pub fn maybe_run_worker() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER)) {
        return false;
    }
    let result = (|| {
        let operation = args
            .next()
            .and_then(|value| value.into_string().ok())
            .ok_or("Missing operation")?;
        if operation != "probe" {
            return Err("Unknown WLX operation".to_owned());
        }
        let plugin = PathBuf::from(args.next().ok_or("Missing plugin")?);
        let result_path = PathBuf::from(args.next().ok_or("Missing result path")?);
        let probe = native_probe(&plugin)?;
        let reply = serde_json::to_string(&probe).map_err(|error| error.to_string())?;
        fs::write(&result_path, format!("ok\n{reply}")).map_err(|error| error.to_string())
    })();
    if let Err(error) = result {
        if let Some(path) = std::env::args_os().nth(4) {
            let _ = fs::write(PathBuf::from(path), format!("error\n{error}"));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn wlx_abi_layout_matches_double_commander_linux_sdk() {
        assert_eq!(size_of::<ListDefaultParamStruct>(), 272);
        assert_eq!(default_params().size, 272);
    }

    #[test]
    fn fixture_exposes_required_symbols_and_detect_string() -> Result<(), String> {
        let Some(plugin) = compile_fixture()? else {
            return Ok(());
        };
        let probe = native_probe(&plugin)?;
        assert_eq!(probe.detect_string, r#"EXT="WLX""#);
        assert!(probe.has_close_window);
        assert!(probe.has_set_default_params);
        assert!(!probe.has_wide_load);
        Ok(())
    }

    fn compile_fixture() -> Result<Option<PathBuf>, String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let source = root.path().join("wlx_fixture.c");
        let library = root.path().join("wlx_fixture.so");
        fs::write(&source, FIXTURE_SOURCE).map_err(|error| error.to_string())?;
        let status = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-o"])
            .arg(&library)
            .arg(&source)
            .status();
        let Ok(status) = status else {
            return Ok(None);
        };
        if !status.success() {
            return Err(format!("cc failed with {status}"));
        }
        Ok(Some(root.keep().join("wlx_fixture.so")))
    }

    const FIXTURE_SOURCE: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    int size;
    uint32_t low;
    uint32_t high;
    char ini[260];
} Params;

static int initialized = 0;
void *ListLoad(void *parent, char *file, int flags) {
    (void)parent; (void)file; (void)flags;
    return (void *)0x1234;
}
void ListCloseWindow(void *window) { (void)window; }
void ListSetDefaultParams(Params *params) {
    initialized = params->size == 272 && params->high == 2 && params->ini[0] == '/';
}
void ListGetDetectString(char *buffer, int maxlen) {
    const char *value = initialized ? "EXT=\"WLX\"" : "UNINITIALIZED";
    if (maxlen > 0) {
        strncpy(buffer, value, (size_t)maxlen - 1);
        buffer[maxlen - 1] = 0;
    }
}
"#;
}
