//! Shared protocol between the panel and a persistent WFX worker. No plugin
//! entry point is called in the file manager process.
use serde::{Deserialize, Serialize};
use std::{ffi::OsStr, fs, path::PathBuf};

mod native;
mod operations;
mod session;

pub use operations::{Action, Job, Opened};
pub use session::{Client, Pool, Prompt};

const WORKER: &str = "--wfx-worker";
const MAX_ENTRIES: usize = 100_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Hash, Serialize)]
pub struct Capabilities {
    pub get: bool,
    pub put: bool,
    pub mkdir: bool,
    pub delete: bool,
    pub rmdir: bool,
    pub rename: bool,
    pub execute: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WfxEntry {
    pub name: String,
    pub size: Option<u64>,
    pub modified: Option<u64>,
    pub attributes: u32,
    pub is_dir: bool,
    pub is_link: bool,
    pub is_special: bool,
    pub hidden: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct Listing {
    root_name: String,
    entries: Vec<WfxEntry>,
    wide_api: bool,
    truncated: bool,
    capabilities: Capabilities,
}

#[derive(Deserialize, Serialize)]
enum Operation {
    List,
    Get { local: PathBuf, entry: WfxEntry },
    Put { local: PathBuf },
    Mkdir,
    Rename { target: String, entry: WfxEntry },
    Remove { directory: bool },
    Open,
}

#[derive(Deserialize, Serialize)]
struct Request {
    path: String,
    operation: Operation,
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Listing(Listing),
    Done,
    Navigate(String),
    View,
}

pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', '\0'])
        && name.encode_utf16().count() < 260
}

pub fn maybe_run_worker() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER)) {
        return false;
    }
    let args: Vec<_> = args.collect();
    match args.as_slice() {
        [operation, plugin, ini] if operation == "serve" => {
            session::serve(plugin.as_ref(), ini.as_ref());
        }
        [operation, plugin, root, result] if operation == "probe" || operation == "list" => {
            // Keep the original one-shot ABI probe for diagnostic tools.
            let reply = (|| {
                let root = root.to_str().ok_or("Invalid WFX path")?;
                if operation == "probe" {
                    serde_json::to_string(&native::probe(plugin.as_ref(), root)?)
                } else {
                    serde_json::to_string(&native::native_list(plugin.as_ref(), root)?)
                }
                .map_err(|e| e.to_string())
            })();
            let output = match reply {
                Ok(value) => format!("ok\n{value}"),
                Err(error) => format!("error\n{error}"),
            };
            let _ = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(result)
                .and_then(|mut file| std::io::Write::write_all(&mut file, output.as_bytes()));
        }
        _ => {}
    }
    true
}
