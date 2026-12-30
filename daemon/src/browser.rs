//! Opens a page in the user's browser.

/// `url` is the daemon's own. Err: why it isn't open; that it is, nobody can tell for sure.
#[cfg(windows)]
pub fn open(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, url) = (wide("open"), wide(url));
    let none = std::ptr::null();
    // SAFETY: both strings end in 0 and outlive the call
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            url.as_ptr(),
            none,
            none,
            SW_SHOWNORMAL,
        )
    } as usize;
    // as it's documented: more than 32 is well
    if code > 32 {
        Ok(())
    } else {
        Err(format!("no browser opens (error {code})"))
    }
}

#[cfg(unix)]
pub fn open(url: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::channel;
    use std::time::Duration;
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        if ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .all(|v| crate::env::var(v).is_none())
        {
            return Err("there is no screen here".into());
        }
        "xdg-open"
    };
    // a group of its own, and no mark: the browser it may start isn't the daemon's to end
    let mut child = Command::new(program)
        .arg(url)
        .env_clear()
        .envs(crate::env::user())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let (ended, wait) = channel();
    std::thread::spawn(move || {
        let _ = ended.send(child.wait());
    });
    match wait.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(status)) if !status.success() => Err(format!("{program}: {status}")),
        // it goes on for as long as a browser it started
        _ => Ok(()),
    }
}

#[cfg(not(any(windows, unix)))]
pub fn open(_: &str) -> Result<(), String> {
    Err("no browser can be opened here".into())
}
