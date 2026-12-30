//! `<home>/bin/daepilotw.exe`: starts the daemon of its home when the user logs in to Windows. `daepilot.exe` itself is a
//! console program, for which Windows would open a window.
#![windows_subsystem = "windows"]

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    let Some(bin) = me.parent() else { return };
    let Some(home) = bin.parent() else { return };
    let _ = Command::new(bin.join("daepilot.exe"))
        .args(["daemon", "start"])
        .env("DAEPILOT_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}
