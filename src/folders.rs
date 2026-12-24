//! Lets Windows open folders with Ledge instead of Windows Explorer.
//!
//! Windows has no setting for this, so it is done with registry values for the
//! current user only. What was there before is kept and put back.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

use crate::model::{from_wide, to_wide};

const VERB: &str = "ledge";
const KINDS: [&str; 2] = ["Directory", "Drive"];
/// What Win+E runs.
const WIN_E: &str = r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";
const DELEGATE: &str = "DelegateExecute";

struct Places {
    classes: String,
    /// Remembers what to put back.
    store: String,
}

fn places() -> Places {
    Places { classes: r"Software\Classes".into(), store: r"Software\Ledge\Folders".into() }
}

/// The program Windows opens folders with, if that is a Ledge.
pub fn current() -> Option<PathBuf> {
    places().current()
}

pub fn turn_on() -> bool {
    let done = std::env::current_exe().is_ok_and(|exe| places().turn_on(&exe));
    changed();
    done
}

pub fn turn_off() {
    places().turn_off();
    changed();
}

/// Before this copy is uninstalled.
pub fn release() {
    let me = std::env::current_exe().ok();
    if current().is_some_and(|exe| Some(lower(&exe)) == me.as_deref().map(lower)) {
        turn_off();
    }
}

/// Points Windows here if the Ledge it knew has been moved or deleted, as
/// folders would no longer open at all.
pub fn repair() {
    if current().is_some_and(|exe| !exe.is_file()) {
        turn_on();
    }
}

fn lower(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn changed() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
}

impl Places {
    fn shell(&self, kind: &str) -> String {
        format!(r"{}\{kind}\shell", self.classes)
    }

    fn win_e(&self) -> String {
        format!(r"{}\{WIN_E}", self.classes)
    }

    fn current(&self) -> Option<PathBuf> {
        let on = KINDS.iter().all(|k| get(&self.shell(k), "").as_deref() == Some(VERB));
        get(&self.store, "Program").filter(|_| on).map(PathBuf::from)
    }

    fn win_e_is_ours(&self) -> bool {
        let ours = get(&self.store, "Program").map(|p| format!("\"{p}\""));
        ours.is_some() && get(&self.win_e(), "") == ours
    }

    fn turn_on(&self, exe: &Path) -> bool {
        // Keep what others set, but never our own values from last time.
        for kind in KINDS {
            let before = get(&self.shell(kind), "");
            if before.as_deref() != Some(VERB) {
                keep(&self.store, kind, before);
            }
        }
        if !self.win_e_is_ours() {
            keep(&self.store, "WinE", get(&self.win_e(), ""));
            keep(&self.store, "WinEDelegate", get(&self.win_e(), DELEGATE));
        }
        let exe = exe.to_string_lossy();
        let mut ok = set(&self.store, "Program", &exe);
        for kind in KINDS {
            let verb = format!(r"{}\{VERB}", self.shell(kind));
            ok = ok
                && set(&verb, "", "Open in Ledge")
                && set(&verb, "Icon", &exe)
                && set(&format!(r"{verb}\command"), "", &format!("\"{exe}\" \"%1\""))
                && set(&self.shell(kind), "", VERB);
        }
        ok = ok && set(&self.win_e(), "", &format!("\"{exe}\"")) && set(&self.win_e(), DELEGATE, "");
        if !ok {
            self.turn_off();
        }
        ok
    }

    fn turn_off(&self) {
        for kind in KINDS {
            let shell = self.shell(kind);
            if get(&shell, "").as_deref() == Some(VERB) {
                keep(&shell, "", get(&self.store, kind));
            }
            delete_tree(&format!(r"{shell}\{VERB}"));
            prune(&shell, &self.classes);
        }
        if self.win_e_is_ours() {
            keep(&self.win_e(), "", get(&self.store, "WinE"));
            keep(&self.win_e(), DELEGATE, get(&self.store, "WinEDelegate"));
            prune(&self.win_e(), &self.classes);
        }
        delete_tree(&self.store);
        if let Some((above, _)) = self.store.rsplit_once('\\') {
            prune(above, above.rsplit_once('\\').map_or(above, |k| k.0));
        }
    }
}

/// Removes a key and those above it, up to `top`, for as long as they are empty.
fn prune(key: &str, top: &str) {
    let mut key = key;
    while key.len() > top.len() && is_empty(key) {
        let name = to_wide(key);
        if unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, name.as_ptr()) } != ERROR_SUCCESS {
            return;
        }
        key = key.rsplit_once('\\').map_or("", |k| k.0);
    }
}

pub fn get(key: &str, name: &str) -> Option<String> {
    let (key, name) = (to_wide(key), to_wide(name));
    let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut size = 0u32;
    unsafe {
        let read = |data: *mut u16, size: &mut u32| {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kinds, null_mut(), data as _, size)
        };
        if read(null_mut(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        let mut data = vec![0u16; size as usize / 2 + 2];
        size = data.len() as u32 * 2;
        (read(data.as_mut_ptr(), &mut size) == ERROR_SUCCESS)
            .then(|| from_wide(&data))
    }
}

pub fn set(key: &str, name: &str, value: &str) -> bool {
    // Keeps things like %SystemRoot% working in values that are put back.
    let kind = if value.contains("%SystemRoot%") { REG_EXPAND_SZ } else { REG_SZ };
    let (key, name, value) = (to_wide(key), to_wide(name), to_wide(value));
    let bytes = value.len() as u32 * 2;
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, value.as_ptr() as _, bytes) == ERROR_SUCCESS
    }
}

/// Writes a value, or removes it if there is none.
fn keep(key: &str, name: &str, value: Option<String>) {
    if let Some(value) = value {
        set(key, name, &value);
        return;
    }
    let (key, name) = (to_wide(key), to_wide(name));
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
}

fn delete_tree(key: &str) {
    let key = to_wide(key);
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
}

fn is_empty(key: &str) -> bool {
    let key = to_wide(key);
    let (mut handle, mut keys, mut values) = (null_mut(), 1u32, 1u32);
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut handle) != ERROR_SUCCESS {
            return false;
        }
        let no = null_mut();
        let code = RegQueryInfoKeyW(
            handle, null_mut(), no, null_mut(), &mut keys, no, no, &mut values, no, no, no, null_mut(),
        );
        RegCloseKey(handle);
        code == ERROR_SUCCESS && keys == 0 && values == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything happens below a key of our own, never in the real settings.
    fn temp(name: &str) -> (Places, String) {
        let root = format!(r"Software\LedgeTest-{name}-{}", std::process::id());
        delete_tree(&root);
        set(&root, "marker", "1");
        set(&format!(r"{root}\Classes"), "marker", "1");
        (Places { classes: format!(r"{root}\Classes"), store: format!(r"{root}\Ledge\Store") }, root)
    }

    #[test]
    fn leaves_nothing_behind() {
        let (p, root) = temp("clean");
        let exe = Path::new(r"C:\Some Folder\ledge.exe");
        assert_eq!(p.current(), None);
        assert!(p.turn_on(exe));
        assert_eq!(p.current().as_deref(), Some(exe));
        let command = get(&format!(r"{}\ledge\command", p.shell("Drive")), "");
        assert_eq!(command.as_deref(), Some(r#""C:\Some Folder\ledge.exe" "%1""#));
        assert_eq!(get(&p.win_e(), DELEGATE).as_deref(), Some(""));
        p.turn_off();
        assert_eq!(p.current(), None);
        for key in ["Directory", "Drive", "CLSID"] {
            assert_eq!(unsafe { exists(&format!(r"{}\{key}", p.classes)) }, false, "{key}");
        }
        assert!(!unsafe { exists(&format!(r"{root}\Ledge")) });
        delete_tree(&root);
    }

    #[test]
    fn puts_back_what_was_there() {
        let (p, root) = temp("back");
        set(&p.shell("Directory"), "", "other");
        set(&format!(r"{}\other\command", p.shell("Directory")), "", "other.exe");
        set(&p.win_e(), "", "other.exe");
        // Moving the program must not make us forget the others.
        assert!(p.turn_on(Path::new(r"C:\a\ledge.exe")) && p.turn_on(Path::new(r"C:\b\ledge.exe")));
        assert_eq!(p.current().as_deref(), Some(Path::new(r"C:\b\ledge.exe")));
        p.turn_off();
        assert_eq!(get(&p.shell("Directory"), "").as_deref(), Some("other"));
        assert_eq!(get(&format!(r"{}\other\command", p.shell("Directory")), "").as_deref(), Some("other.exe"));
        assert_eq!(get(&p.win_e(), "").as_deref(), Some("other.exe"));
        assert_eq!(get(&p.win_e(), DELEGATE), None);
        delete_tree(&root);
    }

    #[test]
    fn respects_a_program_that_took_over_later() {
        let (p, root) = temp("later");
        assert!(p.turn_on(Path::new(r"C:\a\ledge.exe")));
        set(&p.shell("Directory"), "", "newer");
        set(&p.win_e(), "", "newer.exe");
        assert_eq!(p.current(), None);
        p.turn_off();
        assert_eq!(get(&p.shell("Directory"), "").as_deref(), Some("newer"));
        assert_eq!(get(&p.win_e(), "").as_deref(), Some("newer.exe"));
        delete_tree(&root);
    }

    unsafe fn exists(key: &str) -> bool {
        let (key, mut handle) = (to_wide(key), null_mut());
        let found = RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut handle) == ERROR_SUCCESS;
        if found {
            RegCloseKey(handle);
        }
        found
    }
}
