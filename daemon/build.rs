//! Windows: compiles `launcher.rs`, the small program that starts the daemon without a console window. It's kept inside
//! `daepilot.exe`, so that an app has one file to bring; `autostart.rs` puts it beside the installed one.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=launcher.rs");
    let var = |name: &str| std::env::var(name).ok();
    if var("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let out = PathBuf::from(var("OUT_DIR").unwrap()).join("daepilotw.exe");
    let mut rustc = Command::new(var("RUSTC").unwrap());
    rustc
        .args(["--edition=2024", "--target", &var("TARGET").unwrap()])
        .args(["-Copt-level=z", "-Cpanic=abort", "-Cstrip=symbols"]);
    if var("CARGO_CFG_TARGET_ENV").as_deref() == Some("msvc") {
        rustc.arg("-Ctarget-feature=+crt-static");
    }
    if let Some(linker) = var("RUSTC_LINKER") {
        rustc.arg(format!("-Clinker={linker}"));
    }
    let done = rustc.arg("-o").arg(&out).arg("launcher.rs").status();
    assert!(
        done.is_ok_and(|s| s.success()),
        "launcher.rs doesn't compile"
    );
}
