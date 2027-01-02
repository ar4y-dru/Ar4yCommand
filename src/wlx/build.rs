//! The WLX host must have no GTK4 symbols. Build it using only std and libdl,
//! then bundle it with the application so existing single-file packages work.
use std::{env, path::PathBuf, process::Command};

fn main() {
    for source in [
        "src/wlx/build.rs",
        "src/wlx/host.rs",
        "src/wlx/protocol.rs",
        "src/plugin_loader.rs",
    ] {
        println!("cargo:rerun-if-changed={source}");
    }
    let host = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("wlx-host");
    let target = env::var("TARGET").unwrap();
    let mut compiler = Command::new(env::var_os("RUSTC").unwrap());
    compiler
        .args([
            "--edition=2024",
            "--crate-name",
            "wlx_host",
            "--target",
            &target,
            "-Copt-level=s",
            "-Cstrip=symbols",
            "-Cpanic=abort",
            "src/wlx/host.rs",
            "-o",
        ])
        .arg(host);
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        let mut option = std::ffi::OsString::from("linker=");
        option.push(linker);
        compiler.arg("-C").arg(option);
    }
    assert!(
        compiler.status().expect("compile WLX host").success(),
        "WLX host build failed"
    );
}
