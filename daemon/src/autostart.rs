//! Starting the daemon with the computer, for this user (`daepilot autostart`; remote access turns it on).

/// Whether the daemon starts when the user logs in.
pub fn is_on() -> std::io::Result<bool> {
    Ok(false)
}

/// Turns it on or off. Asking for what already is does nothing.
pub fn set(_on: bool) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}
