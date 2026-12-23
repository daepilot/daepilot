//! A value under the user's Run key.

use super::Entry;
use crate::safe;
use std::io::{Error, Result};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_BINARY,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Windows keeps what the user switched off in its settings.
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// Windows ignores a longer one.
const COMMAND_MAX: usize = 260;
/// `launcher.rs`
const LAUNCHER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/daepilotw.exe"));

pub fn place() -> Result<Place> {
    Ok(Place::User)
}

/// Windows looks at every login.
pub fn changed() {}

impl Entry<'_> {
    /// It finds its home by where it is.
    fn launcher(&self) -> PathBuf {
        self.home.join("bin").join("daepilotw.exe")
    }

    fn command(&self) -> String {
        format!("\"{}\"", self.launcher().display())
    }

    fn there(&self) -> Result<bool> {
        let run = self.place.text(RUN, &self.name)?;
        Ok(run.as_deref() == Some(&self.command()) && self.launcher().is_file())
    }

    fn switched_off(&self) -> Result<bool> {
        let state = self.place.bytes(APPROVED, &self.name)?;
        Ok(state.is_some_and(|s| s.first().is_some_and(|b| b & 1 == 1)))
    }

    pub fn is_on(&self) -> Result<bool> {
        Ok(self.there()? && !self.switched_off()?)
    }

    pub fn on(&self) -> Result<()> {
        self.program()?;
        if self.switched_off()? {
            let why = "it's switched off in the settings of Windows, under Apps, Startup";
            return Err(Error::other(why));
        }
        if self.there()? {
            return Ok(());
        }
        let command = self.command();
        if command.encode_utf16().count() > COMMAND_MAX {
            return Err(Error::other("the path of the daemon's folder is too long"));
        }
        safe::write_bytes(&self.launcher(), LAUNCHER)?;
        self.place.open(RUN)?.set_text(&self.name, &command)
    }

    pub fn off(&self) -> Result<()> {
        self.place.open(RUN)?.delete(&self.name)?;
        let _ = std::fs::remove_file(self.launcher());
        Ok(())
    }
}

/// Whose registry.
pub enum Place {
    User,
    /// a file of its own, which isn't part of this computer's registry
    #[cfg(test)]
    File(Key),
}

pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by us, closed once
        unsafe { RegCloseKey(self.0) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn ok(code: u32) -> Result<()> {
    match code {
        ERROR_SUCCESS => Ok(()),
        e => Err(Error::from_raw_os_error(e as i32)),
    }
}

impl Place {
    fn root(&self) -> HKEY {
        match self {
            Place::User => HKEY_CURRENT_USER,
            #[cfg(test)]
            Place::File(k) => k.0,
        }
    }

    /// Made if it isn't there.
    fn open(&self, path: &str) -> Result<Key> {
        let mut key = null_mut();
        // SAFETY: the path ends in 0; `key` is a local; what isn't wanted is null
        ok(unsafe {
            RegCreateKeyExW(
                self.root(),
                wide(path).as_ptr(),
                0,
                null(),
                0,
                KEY_READ | KEY_WRITE,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Key(key))
    }

    fn get(&self, path: &str, name: &str, kind: REG_VALUE_TYPE) -> Result<Option<Vec<u8>>> {
        // far more than the two values read here have
        let mut buf = vec![0u16; 4096];
        let mut len = 2 * buf.len() as u32;
        // SAFETY: the buffer is as long as said
        let code = unsafe {
            RegGetValueW(
                self.root(),
                wide(path).as_ptr(),
                wide(name).as_ptr(),
                kind,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        ok(code)?;
        let bytes = buf.iter().flat_map(|w| w.to_le_bytes());
        Ok(Some(bytes.take(len as usize).collect()))
    }

    fn bytes(&self, path: &str, name: &str) -> Result<Option<Vec<u8>>> {
        self.get(path, name, RRF_RT_REG_BINARY)
    }

    fn text(&self, path: &str, name: &str) -> Result<Option<String>> {
        Ok(self.get(path, name, RRF_RT_REG_SZ)?.map(|b| {
            let (wide, _) = b.as_chunks();
            let wide: Vec<u16> = wide.iter().map(|b| u16::from_le_bytes(*b)).collect();
            String::from_utf16_lossy(&wide)
                .trim_end_matches('\0')
                .into()
        }))
    }
}

impl Key {
    #[cfg(test)]
    pub fn file(path: &std::path::Path) -> Key {
        use windows_sys::Win32::System::Registry::RegLoadAppKeyW;
        let mut key = null_mut();
        let path = wide(path.to_str().unwrap());
        // SAFETY: as above
        ok(unsafe { RegLoadAppKeyW(path.as_ptr(), &mut key, KEY_READ | KEY_WRITE, 0, 0) }).unwrap();
        Key(key)
    }

    fn set_text(&self, name: &str, text: &str) -> Result<()> {
        let text = wide(text);
        self.set(name, REG_SZ, text.as_ptr().cast(), 2 * text.len())
    }

    fn set(&self, name: &str, kind: u32, data: *const u8, len: usize) -> Result<()> {
        // SAFETY: private, and both callers give as many bytes as they say
        ok(unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, kind, data, len as u32) })
    }

    #[cfg(test)]
    fn set_bytes(&self, name: &str, b: &[u8]) {
        use windows_sys::Win32::System::Registry::REG_BINARY;
        self.set(name, REG_BINARY, b.as_ptr(), b.len()).unwrap();
    }

    fn delete(&self, name: &str) -> Result<()> {
        // SAFETY: the name ends in 0
        match unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => ok(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::tests::place_in;
    use crate::server::tests::Home;

    #[test]
    fn what_the_user_switched_off_stays_off() {
        let (home, system) = (Home::new(), Home::new());
        let entry = Entry::new(&home.0, place_in(&system.0));
        entry.on().unwrap();
        let approved = entry.place.open(APPROVED).unwrap();
        approved.set_bytes(&entry.name, &[2, 0, 0, 0]);
        assert!(entry.is_on().unwrap());
        approved.set_bytes(&entry.name, &[3, 0, 0, 0]);
        assert!(!entry.is_on().unwrap());
        assert!(entry.on().unwrap_err().to_string().contains("settings"));
        assert!(!entry.is_on().unwrap());
    }

    #[test]
    fn the_launcher_opens_no_window() {
        let at = |i: usize, n: usize| LAUNCHER[i..i + n].iter().rev();
        let number = |i, n| at(i, n).fold(0usize, |v, b| v << 8 | *b as usize);
        let pe = number(0x3c, 4);
        assert_eq!(&LAUNCHER[pe..pe + 4], b"PE\0\0");
        // the optional header's Subsystem: 2 is a program without a console
        assert_eq!(number(pe + 24 + 68, 2), 2);
    }
}
