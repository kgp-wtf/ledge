//! Talks to the Linux desktop: file operations, clipboard, places, launching.
//! Has the same functions as `shell.rs` for Windows.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::model::{self, clock};
use crate::theme::Mood;
use crate::window::{self, Handle};

pub mod apps;
pub mod disks;
pub mod look;
pub mod mime;
pub mod ops;

pub use apps::{apps_for, open_with, App};
pub use disks::{drives, free_space, is_local, unreal_places};
pub use look::{animations_on, system_dark};
pub use ops::{cancel, finish, move_exactly, progress};

// ---- file operations -------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FileOp {
    Copy,
    Move,
    /// Sends to the Trash; fails when that isn't possible.
    Recycle,
    /// Deletes for good. The window has asked before.
    Delete,
}

/// Runs a file operation. Nothing is ever replaced or merged: something with a
/// taken name gets a new one. Blocks until done, so call it off the UI thread.
/// `Ok(false)` means the user cancelled.
pub fn run_file_op(owner: Handle, op: FileOp, sources: &[PathBuf], dest: Option<&Path>, flags: u32) -> Result<bool, String> {
    run_file_op_mapped(owner, op, sources, dest, flags, &mut Vec::new())
}

/// Also reports where each item is now, as (original path, path now), even
/// when others had a problem. That is all of them, not only those that got
/// another name.
pub fn run_file_op_mapped(
    _: Handle,
    op: FileOp,
    sources: &[PathBuf],
    dest: Option<&Path>,
    _: u32,
    landed: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<bool, String> {
    ops::run(op, sources, dest, landed)
}

/// Runs file actions away from the window's thread. Windows needs more for this.
pub fn on_thread<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Renames without ever replacing an existing file.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_absolute() || from.file_name().is_none() || to.file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match ops::put(from, to) {
        // "a" to "A" on a memory stick, where both are the same file.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && only_case_differs(from, to) => fs::rename(from, to),
        other => other,
    }
}

fn only_case_differs(from: &Path, to: &Path) -> bool {
    let id = |p: &Path| p.symlink_metadata().map(|m| (m.dev(), m.ino())).ok();
    let folded = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    // Listed under exactly the new name, it is another file after all.
    let listed = || fs::read_dir(to.parent()?).ok()?.map(|e| e.ok()).find(|e| e.as_ref().is_none_or(|e| Some(&*e.file_name()) == to.file_name()));
    from != to && from.parent() == to.parent() && folded(from) == folded(to) && id(from).is_some() && id(from) == id(to) && listed().is_none()
}

// ---- file addresses --------------------------------------------------------

/// Writes a path the way web addresses do, such as "/a%20b".
pub fn encode(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The other way round.
pub fn decode(text: &str) -> OsString {
    let text = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(text.len()), 0);
    while i < text.len() {
        let code = text.get(i + 1..i + 3).filter(|c| text[i] == b'%' && c.iter().all(u8::is_ascii_hexdigit));
        match code.and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(text[i]);
                i += 1;
            }
        }
    }
    OsString::from_vec(out)
}

pub fn uri(path: &Path) -> String {
    format!("file://{}", encode(path))
}

/// The path of a file:// address, if it is on this computer.
pub fn from_uri(text: &str) -> Option<PathBuf> {
    let rest = text.get(..5).filter(|s| s.eq_ignore_ascii_case("file:")).map(|_| &text[5..])?;
    let path = match rest.strip_prefix("//") {
        Some(rest) => {
            let (host, _) = rest.split_once('/')?;
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") && host != host_name() {
                return None;
            }
            &rest[host.len()..]
        }
        None => rest,
    };
    let path = PathBuf::from(decode(path));
    (path.is_absolute() && !path.as_os_str().as_bytes().contains(&0)).then_some(path)
}

fn host_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

/// Files as "text/uri-list", for the clipboard and for dragging.
pub fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    paths.iter().map(|p| uri(p) + "\r\n").collect::<String>().into_bytes()
}

/// The files in such a list. Web addresses are left out.
pub fn from_uri_list(data: &[u8]) -> Vec<PathBuf> {
    String::from_utf8_lossy(data).split(['\r', '\n', '\0']).filter(|l| !l.starts_with('#')).filter_map(|l| from_uri(l.trim())).collect()
}

// ---- clipboard -------------------------------------------------------------

const URIS: &str = "text/uri-list";
const GNOME: &str = "x-special/gnome-copied-files";
const KDE_CUT: &str = "application/x-kde-cutselection";
/// Plain text, the best one first.
const TEXTS: [&str; 4] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];

/// In the formats of other file managers, so files can be pasted there and back.
pub fn clipboard_set_files(owner: Handle, paths: &[PathBuf], cut: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    let uris: Vec<String> = paths.iter().map(|p| uri(p)).collect();
    let word = if cut { "cut" } else { "copy" };
    let text = paths.iter().map(|p| p.as_os_str().as_bytes()).collect::<Vec<_>>().join(&b'\n');
    let mut all = vec![
        (URIS, uri_list(paths)),
        (GNOME, format!("{word}\n{}", uris.join("\n")).into_bytes()),
        (KDE_CUT, if cut { b"1".to_vec() } else { b"0".to_vec() }),
    ];
    all.extend(TEXTS[..3].iter().map(|t| (*t, text.clone())));
    window::clipboard_set(owner, all);
    true
}

pub fn clipboard_has_files() -> bool {
    window::clipboard_types(0).iter().any(|t| t == URIS || t == GNOME)
}

/// The files on the clipboard, and whether they were cut.
pub fn clipboard_get_files(owner: Handle) -> Option<(Vec<PathBuf>, bool)> {
    let types = window::clipboard_types(owner);
    let get = |mime: &str| types.iter().any(|t| t == mime).then(|| window::clipboard_get(owner, mime)).flatten();
    let gnome = get(GNOME);
    let cut = gnome.as_ref().is_some_and(|g| g.starts_with(b"cut")) || get(KDE_CUT).is_some_and(|k| k.starts_with(b"1"));
    // The first line of the other list is no address, so it goes by itself.
    let mut paths = get(URIS).map(|l| from_uri_list(&l)).unwrap_or_default();
    if paths.is_empty() {
        paths = from_uri_list(&gnome?);
    }
    (!paths.is_empty()).then_some((paths, cut))
}

/// Changes whenever anything is put on the clipboard.
pub fn clipboard_state() -> u32 {
    window::clipboard_serial(0)
}

pub fn clipboard_clear(owner: Handle) {
    window::clipboard_set(owner, Vec::new());
}

pub fn clipboard_set_text(owner: Handle, text: &OsStr) -> bool {
    window::clipboard_set(owner, TEXTS.iter().map(|t| (*t, text.as_bytes().to_vec())).collect());
    true
}

pub fn clipboard_get_text(owner: Handle) -> Option<String> {
    let types = window::clipboard_types(owner);
    let mime = TEXTS.iter().find(|t| types.iter().any(|have| have.eq_ignore_ascii_case(t)))?;
    let have = types.iter().find(|have| have.eq_ignore_ascii_case(mime))?;
    let text = String::from_utf8_lossy(&window::clipboard_get(owner, have)?).into_owned();
    Some(text.split('\0').next().unwrap_or_default().to_string())
}

// ---- launching -------------------------------------------------------------

/// Opens a file or web address with its default app. False if there is none.
/// The other verbs of Windows are `apps_for`, `open_with` and `details` here.
pub fn execute(_: Handle, verb: Option<&str>, file: &Path, _: &str, dir: &Path) -> bool {
    verb.is_none() && apps::open(file, dir)
}

/// Does nothing if there is no terminal; see `has_terminal`.
pub fn open_terminal(_: Handle, dir: &Path) {
    if let Some(terminal) = apps::terminal() {
        terminal.open(dir);
    }
}

pub fn has_terminal() -> bool {
    apps::terminal().is_some()
}

/// Fills in "~", "$NAME" and "${NAME}". Unknown names stay as they are.
pub fn expand_environment(text: &str) -> String {
    let get = |name: &str| if name.is_empty() { None } else { std::env::var(name).ok() };
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    if let Some(after) = text.strip_prefix('~').filter(|a| a.is_empty() || a.starts_with('/')) {
        if let Some(home) = home().to_str() {
            out.push_str(home);
            rest = after;
        }
    }
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, len) = match after.strip_prefix('{').and_then(|a| a.split_once('}')) {
            Some((name, _)) => (name, name.len() + 2),
            None => {
                let end = after.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        match get(name) {
            Some(value) => {
                out.push_str(&value);
                rest = &after[len..];
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out + rest
}

/// Creates an empty text file under a name that isn't taken.
pub fn new_file(folder: &Path) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let path = folder.join(ops::numbered(OsStr::new("New text file.txt"), false, n, 255));
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

// ---- the person's folders and settings -------------------------------------

/// There is no setting of its own for the bar here.
pub fn taskbar_dark() -> bool {
    system_dark()
}

/// A folder from the environment. Relative ones don't count.
fn folder_from(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute())
}

fn folders_from(name: &str, usual: &str) -> Vec<PathBuf> {
    let list = std::env::var_os(name).filter(|v| !v.is_empty()).unwrap_or_else(|| usual.into());
    std::env::split_paths(&list).filter(|p| p.is_absolute()).collect()
}

pub fn home() -> PathBuf {
    folder_from("HOME").or_else(|| person(unsafe { libc::geteuid() }).map(|p| p.1)).unwrap_or_else(|| "/".into())
}

pub fn data_home() -> PathBuf {
    folder_from("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share"))
}

/// Where apps keep their data, the person's own folder first.
pub fn data_dirs() -> Vec<PathBuf> {
    let mut all = vec![data_home()];
    all.extend(folders_from("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
    all
}

pub fn config_home() -> PathBuf {
    folder_from("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
}

pub fn config_dirs() -> Vec<PathBuf> {
    let mut all = vec![config_home()];
    all.extend(folders_from("XDG_CONFIG_DIRS", "/etc/xdg"));
    all
}

/// A small settings file as text.
fn text(path: &Path) -> Option<String> {
    path.metadata().ok().filter(|m| m.is_file() && m.len() < 4 << 20)?;
    Some(String::from_utf8_lossy(&fs::read(path).ok()?).into_owned())
}

/// A value in the text of a settings file with [groups].
pub fn ini<'a>(text: &'a str, group: &str, key: &str) -> Option<&'a str> {
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            inside = rest.strip_prefix(group).is_some_and(|r| r == "]" || r.starts_with("][$"));
        } else if inside && !line.starts_with('#') {
            let Some((name, value)) = line.split_once('=') else { continue };
            // KDE marks settings that can't be changed like "Name[$i]".
            let name = name.split("[$").next().unwrap_or(name).trim();
            if name == key {
                return Some(value.trim());
            }
        }
    }
    None
}

pub struct Place {
    pub label: String,
    pub path: PathBuf,
    pub mood: Mood,
}

/// The user's own folders, where xdg-user-dirs keeps them.
pub fn places() -> Vec<Place> {
    let home = home();
    let dirs = text(&config_home().join("user-dirs.dirs")).unwrap_or_default();
    let mut all = vec![Place { label: "Home".into(), path: home.clone(), mood: Mood::Home }];
    for (label, key, mood) in [
        ("Desktop", "DESKTOP", Mood::Desktop),
        ("Documents", "DOCUMENTS", Mood::Documents),
        ("Downloads", "DOWNLOAD", Mood::Downloads),
        ("Pictures", "PICTURES", Mood::Pictures),
        ("Music", "MUSIC", Mood::Music),
        ("Videos", "VIDEOS", Mood::Videos),
    ] {
        let path = user_dir(&dirs, key, &home).unwrap_or_else(|| home.join(label));
        // The home folder itself stands for "none".
        if path != home && path.is_dir() {
            all.push(Place { label: label.into(), path, mood });
        }
    }
    all
}

/// Reads a line such as XDG_MUSIC_DIR="$HOME/Music".
fn user_dir(text: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = text.lines().filter_map(|l| l.trim().strip_prefix("XDG_")?.strip_prefix(key)?.strip_prefix("_DIR=")).next_back()?;
    let value = value.trim().trim_matches('"').replace("\\\"", "\"").replace("\\\\", "\\");
    match value.strip_prefix("$HOME") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => Some(home.join(rest.trim_matches('/'))),
        _ => Some(PathBuf::from(value)).filter(|p| p.is_absolute()),
    }
}

// ---- kinds and details -----------------------------------------------------

pub struct Kind {
    pub label: String,
    /// The extension is a known one, so it may be hidden.
    pub known: bool,
}

/// Describes a kind of file without touching the file.
pub fn kind(ext: &str, is_dir: bool) -> Kind {
    if is_dir {
        return Kind { label: "Folder".into(), known: false };
    }
    let (label, known) = mime::describe(ext);
    Kind { label, known }
}

/// What there is to know about a file or folder. Adds up big folders for a
/// moment at most, so call it off the UI thread.
pub fn details(path: &Path) -> Vec<(&'static str, String)> {
    let mut all = Vec::new();
    let info = match path.symlink_metadata() {
        Ok(info) => info,
        Err(e) => return vec![("Problem", model::plain(&e))],
    };
    let target = info.is_symlink().then(|| path.metadata().ok()).flatten();
    let shown = target.as_ref().unwrap_or(&info);
    let real = if target.is_some() { path.canonicalize().unwrap_or_default() } else { path.into() };
    let ext = real.extension().unwrap_or_default().to_string_lossy();
    let label = match shown.file_type() {
        t if t.is_dir() => "Folder".to_string(),
        t if t.is_file() => kind(&ext, false).label,
        t if t.is_symlink() => "Link that leads nowhere".into(),
        _ => "Pipe or device".into(),
    };
    all.push(("Type", if target.is_some() { format!("Link to: {label}") } else { label }));
    if info.is_symlink() {
        if let Ok(to) = fs::read_link(path) {
            all.push(("Leads to", to.to_string_lossy().into_owned()));
        }
    }
    if info.is_dir() {
        let sum = add_up(path, Duration::from_millis(1500));
        let more = if sum.complete { "" } else { "More than " };
        let count = |n: u64, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
        all.push(("Size", format!("{more}{}", model::format_size(sum.size))));
        all.push(("Contains", format!("{more}{}, {}", count(sum.files, "file"), count(sum.folders, "folder"))));
    } else if shown.is_file() {
        all.push(("Size", match shown.len() {
            n @ ..1024 => format!("{n} bytes"),
            n => format!("{} ({n} bytes)", model::format_size(n)),
        }));
    }
    if let Some(folder) = path.parent() {
        all.push(("Location", folder.to_string_lossy().into_owned()));
    }
    all.push(("Modified", clock::format(clock::from_unix(shown.mtime(), shown.mtime_nsec()))));
    if let Ok(made) = shown.created() {
        all.push(("Created", clock::format(model::filetime(made))));
    }
    let mode = shown.permissions().mode();
    all.push(("Permissions", format!("{} ({:o})", letters(mode), mode & 0o7777)));
    let owner = person(shown.uid()).map_or_else(|| shown.uid().to_string(), |p| p.0);
    let group = group_name(shown.gid()).unwrap_or_else(|| shown.gid().to_string());
    all.push(("Owner", if owner == group { owner } else { format!("{owner}, group {group}") }));
    all
}

/// "rwxr-xr-x"
fn letters(mode: u32) -> String {
    let mut out: Vec<u8> = (0..9).map(|i| if mode & (0o400 >> i) != 0 { b"rwx"[i % 3] } else { b'-' }).collect();
    for (bit, at, with, without) in [(0o4000, 2, b's', b'S'), (0o2000, 5, b's', b'S'), (0o1000, 8, b't', b'T')] {
        if mode & bit != 0 {
            out[at] = if out[at] == b'x' { with } else { without };
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Sum {
    size: u64,
    files: u64,
    folders: u64,
    complete: bool,
}

/// Everything in a folder, on the same disk. Links aren't followed.
fn add_up(top: &Path, most: Duration) -> Sum {
    let start = Instant::now();
    let mut sum = Sum { size: 0, files: 0, folders: 0, complete: true };
    let disk = top.symlink_metadata().map(|m| m.dev()).ok();
    let mut linked = std::collections::HashSet::new();
    let mut open = vec![top.to_path_buf()];
    while let Some(folder) = open.pop() {
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            if start.elapsed() > most {
                sum.complete = false;
                return sum;
            }
            let Ok(info) = entry.metadata() else { continue };
            if info.is_dir() {
                sum.folders += 1;
                if Some(info.dev()) == disk {
                    open.push(entry.path());
                }
            } else {
                sum.files += 1;
                // One file with several names counts once.
                if info.nlink() < 2 || linked.insert(info.ino()) {
                    sum.size += info.len();
                }
            }
        }
    }
    sum
}

/// The name and home folder of a user.
fn person(id: u32) -> Option<(String, PathBuf)> {
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        libc::getpwuid_r(id, &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found);
        if found.is_null() || entry.pw_name.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        let home = CString::from(CStr::from_ptr(entry.pw_dir)).into_bytes();
        Some((CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned(), OsString::from_vec(home).into()))
    }
}

fn group_name(id: u32) -> Option<String> {
    let mut buffer = vec![0 as libc::c_char; 64 * 1024];
    unsafe {
        let mut entry: libc::group = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        libc::getgrgid_r(id, &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found);
        (!found.is_null() && !entry.gr_name.is_null()).then(|| CStr::from_ptr(entry.gr_name).to_string_lossy().into_owned())
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub mod tests;
