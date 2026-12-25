//! Lets the desktop open folders with Ledge.
//!
//! Desktops look in lists called "mimeapps.list". Ledge is put in front of
//! what is chosen there, so taking it out again brings back the earlier choice.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::shell::{self, apps, ini, mime::FOLDER};

pub const ID: &str = "ledge.desktop";
const GROUP: &str = "Default Applications";
/// Marks a .desktop file that we made because none was installed.
const OURS: &str = "X-Ledge-Portable";

/// The file that makes Ledge open folders, if it does.
pub fn current() -> Option<PathBuf> {
    if apps::default_for(FOLDER)? != ID {
        return None;
    }
    apps::desktop_file(ID)
}

pub fn turn_on() -> bool {
    let list = shell::config_home().join("mimeapps.list");
    let done = write_desktop_file(false) && choose(&list, true);
    // Some desktops have a list of their own, which counts more.
    for other in own_lists().filter(|l| *l != list) {
        if text(&other).is_some_and(|t| ini(&t, GROUP, FOLDER).is_some_and(|v| !v.is_empty())) {
            choose(&other, true);
        }
    }
    changed();
    if done && current().is_some() {
        return true;
    }
    turn_off();
    false
}

pub fn turn_off() {
    for list in own_lists() {
        choose(&list, false);
    }
    let own = own_desktop_file();
    if text(&own).is_some_and(|t| ini(&t, "Desktop Entry", OURS).is_some()) {
        let _ = fs::remove_file(own);
    }
    changed();
}

/// Before this copy is uninstalled.
pub fn release() {
    if current().is_some() {
        turn_off();
    }
}

/// Points folders here if a Ledge that wasn't installed has been moved.
pub fn repair() {
    let gone = |t: String| {
        let made = ini(&t, "Desktop Entry", OURS).map(|p| PathBuf::from(shell::decode(p)));
        made.is_some_and(|p| !p.is_file())
    };
    if text(&own_desktop_file()).is_some_and(gone) {
        write_desktop_file(true);
        changed();
    }
}

fn text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// The lists that belong to this person.
fn own_lists() -> impl Iterator<Item = PathBuf> {
    let home = shell::config_home();
    apps::lists().into_iter().filter(move |l| l.parent() == Some(&*home))
}

fn own_desktop_file() -> PathBuf {
    shell::data_home().join("applications").join(ID)
}

/// Installed copies bring their own; others need one, or no desktop knows them.
fn write_desktop_file(again: bool) -> bool {
    if !again && apps::desktop_file(ID).is_some() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(command) = quoted(exe.as_os_str()) else { return false };
    let text = format!(
        "[Desktop Entry]\nType=Application\nName=Ledge\nGenericName=File Manager\nComment=Browse your files\n\
         Exec={command} %U\nIcon=ledge\nTerminal=false\nCategories=System;FileTools;FileManager;\nMimeType={FOLDER};\n\
         StartupWMClass=ledge\n{OURS}={}\n",
        shell::encode(&exe)
    );
    let path = own_desktop_file();
    path.parent().is_some_and(|p| fs::create_dir_all(p).is_ok()) && replace(&path, &text).is_ok()
}

/// A program for the "Exec" of a .desktop file.
fn quoted(program: &OsStr) -> Option<String> {
    let mut out = String::from("\"");
    for c in program.to_str().filter(|p| !p.contains(['\n', '\r']))?.chars() {
        match c {
            // Escaped once for the quotes and once more for the file.
            '"' | '`' | '$' => out.extend(['\\', '\\', c]),
            '\\' => out.push_str("\\\\\\\\"),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    Some(out + "\"")
}

/// Puts Ledge first in a list, or takes it out. Everything else stays as it is.
fn choose(list: &Path, on: bool) -> bool {
    let before = match fs::read_to_string(list) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound && on => String::new(),
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    let after = with_choice(&before, on);
    if after == before {
        return true;
    }
    if after.is_empty() {
        return fs::remove_file(list).is_ok(); // we made it
    }
    list.parent().is_some_and(|p| fs::create_dir_all(p).is_ok()) && replace(list, &after).is_ok()
}

fn with_choice(text: &str, on: bool) -> String {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let is_group = |l: &String| l.trim_start().starts_with('[');
    let head = lines.iter().position(|l| l.trim() == format!("[{GROUP}]"));
    let end = head.map(|h| lines[h + 1..].iter().position(is_group).map_or(lines.len(), |i| h + 1 + i));
    let entry = head.zip(end).and_then(|(h, e)| {
        (h + 1..e).find(|&i| lines[i].split_once('=').is_some_and(|(k, _)| k.trim() == FOLDER))
    });
    let without = |value: &str| {
        let ended = value.trim().ends_with(';');
        let rest: Vec<_> = value.trim().split(';').filter(|i| i.trim() != ID && !i.trim().is_empty()).collect();
        rest.join(";") + if ended && !rest.is_empty() { ";" } else { "" }
    };
    match (entry, on) {
        (Some(i), _) => {
            let line = lines[i].clone();
            let (key, value) = line.split_once('=').unwrap_or_default();
            if !on && !value.split(';').any(|v| v.trim() == ID) {
                return text.into();
            }
            let end = if value.ends_with("\r\n") { "\r\n" } else if value.ends_with('\n') { "\n" } else { "" };
            let rest = without(value);
            lines[i] = match (on, rest.is_empty()) {
                (true, true) => format!("{key}={ID}{end}"),
                (true, false) => format!("{key}={ID};{rest}{end}"),
                (false, true) => String::new(),
                (false, false) => format!("{key}={rest}{end}"),
            };
            let out = lines.concat();
            // Nothing but our own heading is left.
            if !on && out.trim() == format!("[{GROUP}]") { String::new() } else { out }
        }
        (None, false) => text.into(),
        (None, true) => {
            let new = format!("{FOLDER}={ID}\n");
            match head {
                Some(h) => {
                    if !lines[h].ends_with('\n') {
                        lines[h].push('\n');
                    }
                    lines.insert(h + 1, new);
                }
                None => {
                    if lines.last().is_some_and(|l| !l.ends_with('\n')) {
                        lines.push("\n".into());
                    }
                    lines.push(format!("[{GROUP}]\n{new}"));
                }
            }
            lines.concat()
        }
    }
}

/// Writes a file completely or not at all. A link to it stays one.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let path = path.canonicalize().unwrap_or_else(|_| path.into());
    let mode = path.metadata().map_or(0o644, |m| m.mode() & 0o777);
    let mut name = OsString::from(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    name.push(format!(".ledge-{}", std::process::id()));
    let new = path.with_file_name(name);
    let result = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&new).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    let result = result.and_then(|()| fs::rename(&new, &path));
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result
}

/// KDE keeps a summary of all this, which it can be told to renew.
fn changed() {
    if std::env::var_os("XDG_CURRENT_DESKTOP").is_some_and(|d| d.as_bytes().windows(3).any(|w| w == b"KDE")) {
        apps::spawn(&["kbuildsycoca6".into()], Path::new("/"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_back_what_was_there() {
        for before in [
            "",
            "# mine\n[Added Associations]\ntext/plain=a.desktop;\n",
            "[Default Applications]\ntext/plain=a.desktop",
            "[Default Applications]\ntext/plain=a.desktop\ninode/directory=org.kde.dolphin.desktop\n\n[Removed Associations]\nx/y=z\n",
            "[Default Applications]\r\ninode/directory=a.desktop;b.desktop;\r\n",
            "[Added Associations]\ninode/directory=other.desktop;\n[Default Applications]\n[X]\ninode/directory=1\n",
        ] {
            let on = with_choice(before, true);
            let value = ini(&on, GROUP, FOLDER).unwrap();
            assert!(value == ID || value.starts_with("ledge.desktop;"), "{on}");
            assert_eq!(with_choice(&on, true), on);
            let off = with_choice(&on, false);
            assert_eq!(off.trim_end().trim_end_matches("[Default Applications]").trim_end(), before.trim_end(), "{before}");
            assert_eq!(with_choice(before, false), before);
        }
        // Another app was chosen later.
        let later = "[Default Applications]\ninode/directory=new.desktop;ledge.desktop;\n";
        assert_eq!(with_choice(later, false), "[Default Applications]\ninode/directory=new.desktop;\n");
    }

    #[test]
    fn quotes_programs() {
        assert_eq!(quoted(OsStr::new("/a b/100%/$x\"")).unwrap(), "\"/a b/100%%/\\\\$x\\\\\"\"");
        assert!(quoted(OsStr::new("/a\nb")).is_none());
    }

    /// Changes the settings of whoever runs it: cargo test -- --ignored
    #[test]
    #[ignore]
    fn for_real() {
        let list = shell::config_home().join("mimeapps.list");
        let before = text(&list);
        println!("before: {:?}", apps::default_for(FOLDER));
        assert!(turn_on() && current().is_some());
        println!("on: {:?}\n{}", current(), text(&list).unwrap());
        turn_off();
        assert!(current().is_none());
        assert_eq!(text(&list), before);
    }
}
