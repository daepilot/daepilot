//! A file where the system looks for what to start, and with systemd a link to it.

use super::Entry;
use crate::cli::install;
use crate::safe;
use std::io::{Error, Result};
use std::path::{Path, PathBuf};

/// As it goes into a file with a syntax of its own.
fn text(p: &Path) -> Result<&str> {
    p.to_str()
        .filter(|s| !s.contains(|c: char| c.is_control()))
        .ok_or_else(|| Error::other(format!("{} can't be written there", p.display())))
}

/// `s` with each of `signs` replaced.
fn escaped(s: &str, signs: &[(char, &str)]) -> String {
    s.chars().fold(String::new(), |mut out, c| {
        match signs.iter().find(|(from, _)| *from == c) {
            Some((_, to)) => out.push_str(to),
            None => out.push(c),
        }
        out
    })
}

/// Reached by desktops that tell systemd about themselves; a daemon started with it can show its questions.
const GRAPHICAL: &str = "graphical-session.target";
/// Reached at any login, over SSH too.
pub const LOGIN: &str = "default.target";

/// Where the entries of the system are, and which kind it takes.
pub struct Place {
    pub folder: PathBuf,
    pub kind: Kind,
}

/// The entry in `file` of the place's folder, and a link to it, by which systemd knows that it's on.
struct Files {
    file: String,
    text: String,
    link: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// macOS
    LaunchAgent,
    /// a systemd user unit, started with this target
    Unit(&'static str),
    /// for a desktop without systemd: an entry in `autostart`
    Desktop,
}

impl Entry<'_> {
    /// `home`, when the daemon wouldn't find it by itself.
    fn other_home(&self) -> Option<&Path> {
        (self.name != "daepilot").then_some(self.home)
    }

    fn files(&self, kind: Kind) -> Result<Files> {
        let (name, home) = (&self.name, self.other_home());
        let program = install::place(self.home);
        let (program, home) = (text(&program)?, home.map(text).transpose()?);
        Ok(match kind {
            Kind::LaunchAgent => {
                let xml = |s| escaped(s, &[('&', "&amp;"), ('<', "&lt;"), ('>', "&gt;")]);
                let home = home.map_or(String::new(), |h| {
                    let h = xml(h);
                    format!(
                        "  <key>EnvironmentVariables</key>\n  <dict><key>DAEPILOT_HOME</key><string>{h}</string></dict>\n"
                    )
                });
                // the daemon outlives the command that starts it, and isn't held back as a background job: people wait
                // for what runs in it
                let text = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{name}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>daemon</string><string>start</string></array>
{home}  <key>RunAtLoad</key><true/>
  <key>AbandonProcessGroup</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
                    xml(program)
                );
                Files {
                    file: format!("{name}.plist"),
                    text,
                    link: None,
                }
            }
            Kind::Unit(target) => {
                let quoted = |s| escaped(s, &[('\\', r"\\"), ('"', "\\\""), ('%', "%%")]);
                let home = home.map_or(String::new(), |h| {
                    format!("Environment=\"DAEPILOT_HOME={}\"\n", quoted(h))
                });
                // the command ends once the daemon runs, which stays
                let text = format!(
                    "[Unit]\nDescription=daepilot\nAfter={target}\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\n\
                     KillMode=process\n{home}ExecStart=\"{}\" daemon start\n\n[Install]\nWantedBy={target}\n",
                    quoted(program)
                );
                Files {
                    file: format!("systemd/user/{name}.service"),
                    text,
                    link: Some(format!("systemd/user/{target}.wants/{name}.service")),
                }
            }
            Kind::Desktop => {
                // quoted as an argument, then once more as a value of the file
                let signs = [
                    ('\\', r"\\\\"),
                    ('"', "\\\\\""),
                    ('$', r"\\$"),
                    ('`', r"\\`"),
                    ('%', "%%"),
                ];
                let quoted = |s| escaped(s, &signs);
                let home = home.map_or(String::new(), |h| {
                    format!("env \"DAEPILOT_HOME={}\" ", quoted(h))
                });
                let text = format!(
                    "[Desktop Entry]\nType=Application\nName=daepilot\nExec={home}\"{}\" daemon start\nNoDisplay=true\n",
                    quoted(program)
                );
                Files {
                    file: format!("autostart/{name}.desktop"),
                    text,
                    link: None,
                }
            }
        })
    }

    /// Every kind it may have been turned on as: the desktop may be another one since.
    fn all(&self) -> Result<Vec<Files>> {
        let kinds: &[Kind] = if self.place.kind == Kind::LaunchAgent {
            &[Kind::LaunchAgent]
        } else {
            &[Kind::Unit(GRAPHICAL), Kind::Unit(LOGIN), Kind::Desktop]
        };
        kinds.iter().map(|k| self.files(*k)).collect()
    }

    fn there(&self, f: &Files) -> bool {
        let at = |p: &str| self.place.folder.join(p);
        // by what it says: a unit for another target has the same name
        std::fs::read_to_string(at(&f.file)).is_ok_and(|t| t == f.text)
            && f.link
                .as_ref()
                .is_none_or(|l| at(l).symlink_metadata().is_ok())
    }

    pub fn is_on(&self) -> Result<bool> {
        Ok(self.all()?.iter().any(|f| self.there(f)))
    }

    pub fn on(&self) -> Result<()> {
        let program = self.program()?;
        let unit = matches!(self.place.kind, Kind::Unit(_));
        if unit && text(&program)?.contains(['\'', '"', '\\']) {
            let program = program.display();
            return Err(Error::other(format!(
                "systemd starts no program with quotes or a backslash in its path: {program}"
            )));
        }
        if self.is_on()? {
            return Ok(());
        }
        let folder = &self.place.folder;
        let f = self.files(self.place.kind)?;
        let file = folder.join(&f.file);
        std::fs::create_dir_all(file.parent().unwrap_or(folder))?;
        safe::write_bytes(&file, f.text.as_bytes())?;
        if let Some(link) = f.link.map(|l| folder.join(l)) {
            std::fs::create_dir_all(link.parent().unwrap_or(folder))?;
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&file, link)?;
        }
        Ok(())
    }

    pub fn off(&self) -> Result<()> {
        for f in self.all()? {
            for p in f.link.iter().chain([&f.file]) {
                match std::fs::remove_file(self.place.folder.join(p)) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub fn place() -> Result<Place> {
    let home = std::env::home_dir().ok_or_else(|| Error::other("no home folder"))?;
    Ok(Place {
        folder: home.join("Library/LaunchAgents"),
        kind: Kind::LaunchAgent,
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn place() -> Result<Place> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let folder = set("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(std::env::home_dir()?.join(".config")))
        .ok_or_else(|| Error::other("no home folder"))?;
    let active = |target: &str| systemctl(&["--quiet", "is-active", target]);
    let kind = kind(set("XDG_CURRENT_DESKTOP").is_some(), &active);
    Ok(Place { folder, kind })
}

/// systemd may outlive the login, and reads its units once. launchd reads them at every login.
pub fn changed() {
    #[cfg(not(target_os = "macos"))]
    systemctl(&["daemon-reload"]);
}

#[cfg(not(target_os = "macos"))]
fn systemctl(args: &[&str]) -> bool {
    use std::process::{Command, Stdio};
    let mut c = Command::new("systemctl");
    c.arg("--user").args(args);
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c.status().is_ok_and(|s| s.success())
}

/// `active`: whether systemd has reached a target for this user.
#[cfg(any(test, not(target_os = "macos")))]
fn kind(desktop: bool, active: &dyn Fn(&str) -> bool) -> Kind {
    match (desktop, active(LOGIN)) {
        (false, true) => Kind::Unit(LOGIN),
        (true, true) if active(GRAPHICAL) => Kind::Unit(GRAPHICAL),
        _ => Kind::Desktop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::tests::place_in;
    use crate::server::tests::Home;

    const HOME: &str = r#"/home/a b/50% <&> "c" $d\e"#;

    fn text_of(kind: Kind) -> String {
        let home = Path::new(HOME);
        let entry = Entry::new(home, place_in(Path::new("/nowhere")));
        entry.files(kind).unwrap().text
    }

    #[test]
    fn the_files_quote_what_is_special_in_them() {
        let plist = text_of(Kind::LaunchAgent);
        let path = r#"/home/a b/50% &lt;&amp;&gt; "c" $d\e"#;
        assert!(plist.contains(&format!("<array><string>{path}/bin/daepilot</string>")));
        assert!(plist.contains(&format!("<string>{path}</string></dict>")));
        let unit = text_of(Kind::Unit(LOGIN));
        let path = r#"/home/a b/50%% <&> \"c\" $d\\e"#;
        assert!(
            unit.contains(&format!("ExecStart=\"{path}/bin/daepilot\" daemon start\n")),
            "{unit}"
        );
        assert!(unit.contains(&format!("Environment=\"DAEPILOT_HOME={path}\"\n")));
        let desktop = text_of(Kind::Desktop);
        let path = r#"/home/a b/50%% <&> \\"c\\" \\$d\\\\e"#;
        assert!(
            desktop.contains(&format!(
                "Exec=env \"DAEPILOT_HOME={path}\" \"{path}/bin/daepilot\" daemon start\n"
            )),
            "{desktop}"
        );
    }

    /// systemd would leave the unit out at the next login, and only its log would say so.
    #[test]
    fn what_systemd_wouldnt_start_is_an_error() {
        let (home, system) = (Home::new(), Home::new());
        let mut place = place_in(&system.0);
        place.kind = Kind::Unit(LOGIN);
        let odd = home.0.join("it's");
        let entry = Entry::new(&odd, place);
        assert!(entry.on().unwrap_err().to_string().contains("it's"));
        assert!(!entry.is_on().unwrap());
    }

    #[test]
    fn a_line_break_never_gets_into_a_file() {
        assert!(text(Path::new("/home/a\nExecStart=/bin/evil")).is_err());
    }

    #[test]
    fn the_kind_fits_the_desktop() {
        let with = |targets: &'static [&str]| move |t: &str| targets.contains(&t);
        assert_eq!(
            kind(true, &with(&[LOGIN, GRAPHICAL])),
            Kind::Unit(GRAPHICAL)
        );
        assert_eq!(kind(true, &with(&[LOGIN])), Kind::Desktop);
        assert_eq!(kind(false, &with(&[LOGIN])), Kind::Unit(LOGIN));
        assert_eq!(kind(true, &with(&[])), Kind::Desktop);
    }
}
