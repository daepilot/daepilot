//! A home to install `daepilot` in, and copies of the program that say they are another version.

#![allow(dead_code)]

use crate::common::{Home, wait_for};
use daepilot::server::{VERSION, files};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub const EXE: &str = if cfg!(windows) {
    "daepilot.exe"
} else {
    "daepilot"
};

pub fn mine() -> PathBuf {
    env!("CARGO_BIN_EXE_daepilot").into()
}

/// As long as `VERSION`, and older (`0.0.1`) or newer (`9.9.9`) than any real one.
pub fn like(start: &str, digit: &str) -> String {
    format!("{start}{}", digit.repeat(VERSION.len() - start.len()))
}

/// Homes whose daemons are stopped at the end, and the programs to install there.
pub struct Place {
    pub home: Home,
    programs: Home,
}

impl Place {
    pub fn new() -> Place {
        let p = Place {
            home: Home::new(),
            programs: Home::new(),
        };
        std::fs::write(p.home.0.join("consent"), "allow").unwrap();
        p
    }

    /// This program, but with another version number in it.
    pub fn program(&self, version: &str) -> PathBuf {
        let path = self.programs.0.join(format!("{version}-{EXE}"));
        if path.exists() {
            return path;
        }
        let mut bytes = std::fs::read(mine()).unwrap();
        let (from, to) = (VERSION.as_bytes(), version.as_bytes());
        assert_eq!(from.len(), to.len());
        let mut at = 0;
        while let Some(i) = bytes[at..].windows(from.len()).position(|w| w == from) {
            bytes[at + i..at + i + from.len()].copy_from_slice(to);
            at += i + from.len();
        }
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }
        #[cfg(target_os = "macos")]
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["-f", "-s", "-"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(said(&path), version);
        path
    }

    pub fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(program);
        c.args(args)
            .env("DAEPILOT_HOME", &self.home.0)
            // no dialog, whoever starts the daemon
            .env("DAEPILOT_CONSENT", self.home.0.join("consent"))
            .stdin(Stdio::null());
        c
    }

    pub fn run(&self, program: &Path, args: &[&str]) -> String {
        let o: Output = self.command(program, args).output().unwrap();
        let err = String::from_utf8(o.stderr).unwrap();
        assert!(o.status.success(), "{args:?}: {err}");
        assert_eq!(err, "");
        String::from_utf8(o.stdout).unwrap().trim().into()
    }

    pub fn install(&self, program: &Path) {
        let said = self.run(program, &["install"]);
        assert_eq!(Path::new(&said), self.installed());
    }

    pub fn installed(&self) -> PathBuf {
        self.home.0.join("bin").join(EXE)
    }

    pub fn info(&self) -> files::Info {
        files::read_info(&self.home.0).expect("daemon.json")
    }

    /// Until the daemon that runs is of this version.
    pub fn runs(&self, version: &str) {
        wait_for(&format!("daemon {version}"), || {
            files::read_info(&self.home.0).is_some_and(|i| i.version == version)
        });
    }

    pub fn files(&self) -> Vec<String> {
        let all = std::fs::read_dir(self.home.0.join("bin")).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let out = self.command(&mine(), &["daemon", "stop"]).output();
        drop(out);
        wait_for("the daemon to go", || !files::lock_held(&self.home.0));
    }
}

/// The version a program says it has.
pub fn said(program: &Path) -> String {
    // on Linux it can't run while what another test starts at this moment still holds the file that was written
    let mut o = Err(ErrorKind::ExecutableFileBusy.into());
    wait_for("the program to be free", || {
        o = Command::new(program).arg("--version").output();
        !matches!(&o, Err(e) if e.kind() == ErrorKind::ExecutableFileBusy)
    });
    let o = o.unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    text.trim().strip_prefix("daepilot ").unwrap().into()
}
