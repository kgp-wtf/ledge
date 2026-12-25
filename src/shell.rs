//! Talks to the Windows shell: file operations, clipboard, places, launching.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SW_SHOWNORMAL,
};

use crate::model::{from_wide, to_wide, Drive, Entry};
use crate::theme::Mood;

const CF_HDROP: u32 = 15;
const CF_UNICODETEXT: u32 = 13;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;

// ---- file operations -------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FileOp {
    Copy,
    Move,
    /// Sends to the Recycle Bin; Windows warns when that isn't possible.
    Recycle,
    /// Deletes for good, after Windows' own confirmation.
    Delete,
}

fn path_list(paths: &[PathBuf]) -> Vec<u16> {
    let mut list = Vec::new();
    for p in paths {
        list.extend(p.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    list
}

/// Windows drops dots and spaces at the end of a name, so a request for "a."
/// would hit its neighbour "a". Wildcards and nuls would hit other files too.
fn is_exact(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|c| match c {
            Component::Normal(name) => {
                let last = name.encode_wide().last();
                last != Some(b'.' as u16)
                    && last != Some(b' ' as u16)
                    && !name.encode_wide().any(|c| [0, b'*' as u16, b'?' as u16].contains(&c))
            }
            _ => true,
        })
}

fn plan(op: FileOp, extra: u32) -> (u32, u32) {
    match op {
        FileOp::Copy => (FO_COPY, FOF_NOCONFIRMMKDIR | extra),
        FileOp::Move => (FO_MOVE, FOF_NOCONFIRMMKDIR | extra),
        FileOp::Recycle => (
            FO_DELETE,
            (extra & !FOF_NOCONFIRMATION) | FOF_ALLOWUNDO | FOF_WANTNUKEWARNING,
        ),
        // Without undo, and nothing may silence the question.
        FileOp::Delete => (FO_DELETE, extra & !(FOF_NOCONFIRMATION | FOF_ALLOWUNDO)),
    }
}

/// Runs a shell file operation, with the standard Windows progress, conflict
/// and permission dialogs. Blocks until done, so call it off the UI thread.
/// `Ok(false)` means the user cancelled.
pub fn run_file_op(
    owner: HWND,
    op: FileOp,
    sources: &[PathBuf],
    dest: Option<&Path>,
    extra_flags: u32,
) -> Result<bool, String> {
    run_file_op_mapped(owner, op, sources, dest, extra_flags, &mut Vec::new())
}

/// Also reports items that got another name because theirs was taken, as
/// (wanted path, path used).
pub fn run_file_op_mapped(
    owner: HWND,
    op: FileOp,
    sources: &[PathBuf],
    dest: Option<&Path>,
    extra_flags: u32,
    renamed: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<bool, String> {
    // An empty list must never reach the shell.
    if sources.is_empty() || sources.iter().any(|p| !p.is_absolute()) {
        return Err("Nothing to do.".into());
    }
    if !sources.iter().all(|p| is_exact(p)) {
        return Err("Windows can't safely work with a name that ends in a dot or space.".into());
    }
    // The shell would take a missing folder's name as a new name for the file.
    if dest.is_some_and(|d| !d.is_dir()) {
        return Err("That folder no longer exists.".into());
    }
    let from = path_list(sources);
    let to = dest.map(|d| path_list(&[d.to_path_buf()]));
    let (func, mut flags) = plan(op, extra_flags);
    if op == FileOp::Copy && sources.iter().all(|s| s.parent() == dest) {
        flags |= FOF_RENAMEONCOLLISION; // pasting beside the original makes a copy
    }
    unsafe {
        let mut info: SHFILEOPSTRUCTW = std::mem::zeroed();
        info.hwnd = owner;
        info.wFunc = func;
        info.pFrom = from.as_ptr();
        info.pTo = to.as_ref().map_or(null(), |t| t.as_ptr());
        info.fFlags = (flags | FOF_WANTMAPPINGHANDLE) as _;
        let code = SHFileOperationW(&mut info);
        if !info.hNameMappings.is_null() {
            #[repr(C)]
            struct Mappings {
                count: u32,
                list: *const SHNAMEMAPPINGW,
            }
            let all = &*(info.hNameMappings as *const Mappings);
            for i in 0..all.count as usize {
                let m = &*all.list.add(i);
                let text = |p: *const u16, n: i32| PathBuf::from(from_wide(std::slice::from_raw_parts(p, n.max(0) as usize)));
                renamed.push((text(m.pszOldPath, m.cchOldPath), text(m.pszNewPath, m.cchNewPath)));
            }
            SHFreeNameMappings(info.hNameMappings as _);
        }
        let aborted = info.fAnyOperationsAborted != 0;
        match code {
            0 => Ok(!aborted),
            0x75 | 1223 => Ok(false), // cancelled by the user
            _ if aborted => Ok(false),
            0x7C | 0x79 | 0xB7 => {
                Err("Windows couldn't use one of the paths. It may be too long or no longer exist."
                    .into())
            }
            _ => Err(format!("Windows couldn't finish the operation (code 0x{code:X}).")),
        }
    }
}

/// Tells open Explorer windows to look at a folder again.
pub fn folder_changed(path: &Path) {
    let path = to_wide(path);
    unsafe { SHChangeNotify(SHCNE_UPDATEDIR as i32, SHCNF_PATHW, path.as_ptr() as _, null()) };
}

/// Renames without ever replacing an existing file.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    if !is_exact(from) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let (a, b) = (to_wide(from), to_wide(to));
    if unsafe { MoveFileW(a.as_ptr(), b.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ---- clipboard -------------------------------------------------------------

struct Clipboard;

impl Clipboard {
    fn open(owner: HWND) -> Option<Self> {
        // Another program may hold it for a moment.
        for _ in 0..10 {
            if unsafe { OpenClipboard(owner) } != 0 {
                return Some(Clipboard);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

unsafe fn put(format: u32, bytes: &[u8]) -> bool {
    let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
    if mem.is_null() {
        return false;
    }
    let p = GlobalLock(mem) as *mut u8;
    if p.is_null() {
        GlobalFree(mem);
        return false;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
    GlobalUnlock(mem);
    if SetClipboardData(format, mem as HANDLE).is_null() {
        GlobalFree(mem);
        return false;
    }
    true
}

fn wide_bytes(w: &[u16]) -> Vec<u8> {
    w.iter().flat_map(|c| c.to_le_bytes()).collect()
}

fn drop_effect_format() -> u32 {
    unsafe { RegisterClipboardFormatW(to_wide("Preferred DropEffect").as_ptr()) }
}

/// Uses Explorer's own format, so files can be pasted there and back.
pub fn clipboard_set_files(owner: HWND, paths: &[PathBuf], cut: bool) -> bool {
    let Some(_guard) = Clipboard::open(owner) else { return false };
    // DROPFILES: offset of the list, an unused point, two flags (wide = 1).
    let mut data = Vec::new();
    for v in [20u32, 0, 0, 0, 1] {
        data.extend(v.to_le_bytes());
    }
    data.extend(wide_bytes(&path_list(paths)));
    let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };
    unsafe {
        EmptyClipboard();
        // Effect first: a lost "cut" flag must not leave files behind it.
        put(drop_effect_format(), &effect.to_le_bytes()) && put(CF_HDROP, &data)
    }
}

pub fn clipboard_has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP) != 0 }
}

/// The files on the clipboard, and whether they were cut.
pub fn clipboard_get_files(owner: HWND) -> Option<(Vec<PathBuf>, bool)> {
    let _guard = Clipboard::open(owner)?;
    unsafe {
        let drop = GetClipboardData(CF_HDROP) as HDROP;
        if drop.is_null() {
            return None;
        }
        let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, null_mut(), 0) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
            paths.push(PathBuf::from(OsString::from_wide(&buf[..len])));
        }
        let mut cut = false;
        let mem = GetClipboardData(drop_effect_format()) as HGLOBAL;
        if !mem.is_null() && GlobalSize(mem) >= 4 {
            let p = GlobalLock(mem) as *const u32;
            if !p.is_null() {
                cut = p.read_unaligned() & DROPEFFECT_MOVE != 0;
                GlobalUnlock(mem);
            }
        }
        Some((paths, cut))
    }
}

/// Changes whenever anything is put on the clipboard.
pub fn clipboard_state() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn clipboard_clear(owner: HWND) {
    if let Some(_guard) = Clipboard::open(owner) {
        unsafe { EmptyClipboard() };
    }
}

pub fn clipboard_set_text(owner: HWND, text: &std::ffi::OsStr) -> bool {
    let Some(_guard) = Clipboard::open(owner) else { return false };
    unsafe {
        EmptyClipboard();
        put(CF_UNICODETEXT, &wide_bytes(&to_wide(text)))
    }
}

pub fn clipboard_get_text(owner: HWND) -> Option<String> {
    let _guard = Clipboard::open(owner)?;
    unsafe {
        let mem = GetClipboardData(CF_UNICODETEXT) as HGLOBAL;
        if mem.is_null() {
            return None;
        }
        let p = GlobalLock(mem) as *const u16;
        if p.is_null() {
            return None;
        }
        let text = from_wide(std::slice::from_raw_parts(p, GlobalSize(mem) / 2));
        GlobalUnlock(mem);
        Some(text)
    }
}

// ---- launching -------------------------------------------------------------

/// Windows shows its own message when something can't be opened.
pub fn execute(owner: HWND, verb: Option<&str>, file: &Path, args: &str, dir: &Path) -> bool {
    let verb = verb.map(to_wide);
    let (file, args, dir) = (to_wide(file), to_wide(args), to_wide(dir));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.hwnd = owner;
        info.lpVerb = verb.as_ref().map_or(null(), |v| v.as_ptr());
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        info.lpDirectory = dir.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info) != 0
    }
}

pub fn open_terminal(owner: HWND, dir: &Path) {
    let try_run = |program: &str, args: &str| unsafe {
        let r = ShellExecuteW(
            owner,
            null(),
            to_wide(program).as_ptr(),
            to_wide(args).as_ptr(),
            to_wide(dir).as_ptr(),
            SW_SHOWNORMAL,
        );
        r as isize > 32
    };
    if !try_run("wt.exe", "-d .") {
        try_run("powershell.exe", "-NoExit");
    }
}

pub fn expand_environment(text: &str) -> String {
    let src = to_wide(text);
    unsafe {
        let len = ExpandEnvironmentStringsW(src.as_ptr(), null_mut(), 0);
        let mut buf = vec![0u16; len as usize];
        ExpandEnvironmentStringsW(src.as_ptr(), buf.as_mut_ptr(), len);
        from_wide(&buf)
    }
}

/// Creates an empty text file under a name that isn't taken.
pub fn new_file(folder: &Path) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let name = match n {
            1 => "New text file.txt".to_string(),
            _ => format!("New text file ({n}).txt"),
        };
        let path = folder.join(name);
        if std::fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            // Someone else was faster.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

// ---- system preferences ----------------------------------------------------

/// Runs file actions away from the window's thread, as Windows wants it.
pub fn on_thread<R>(f: impl FnOnce() -> R) -> R {
    unsafe { CoInitializeEx(null(), 2) };
    let result = f();
    unsafe { CoUninitialize() };
    result
}

pub fn system_dark() -> bool {
    is_dark("AppsUseLightTheme")
}

/// The taskbar has its own setting. It is dark unless set otherwise.
pub fn taskbar_dark() -> bool {
    is_dark("SystemUsesLightTheme")
}

fn is_dark(setting: &str) -> bool {
    let key = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let mut value = 1u32;
    let mut size = 4u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            to_wide(setting).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut value as *mut u32 as _,
            &mut size,
        )
    };
    code == 0 && value == 0
}

pub fn animations_on() -> bool {
    let mut on: BOOL = 1;
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut on as *mut BOOL as _, 0)
    };
    ok == 0 || on != 0
}

// ---- file types, places and drives -----------------------------------------

pub struct Kind {
    pub label: String,
    /// The extension is registered with Windows, so it may be hidden.
    pub known: bool,
}

fn file_info(path: &Path, attributes: u32, flags: u32) -> SHFILEINFOW {
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        SHGetFileInfoW(
            to_wide(path).as_ptr(),
            attributes,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        info
    }
}

/// Describes a kind of file without touching the disk.
pub fn kind(ext: &str, is_dir: bool) -> Kind {
    let (name, attr) = if is_dir {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else if ext.is_empty() {
        ("file".to_string(), FILE_ATTRIBUTE_NORMAL)
    } else {
        (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL)
    };
    let info = file_info(Path::new(&name), attr, SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME);
    Kind { label: from_wide(&info.szTypeName), known: !is_dir && is_registered(ext) }
}

fn is_registered(ext: &str) -> bool {
    if ext.is_empty() || ext.contains(['\\', '\0']) {
        return false;
    }
    unsafe {
        let mut key = null_mut();
        let name = to_wide(format!(".{ext}"));
        let ok = RegOpenKeyExW(HKEY_CLASSES_ROOT, name.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) == 0;
        if ok {
            RegCloseKey(key);
        }
        ok
    }
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let mut p = null_mut();
        let ok = SHGetKnownFolderPath(id, 0, null_mut(), &mut p) >= 0;
        let result = (ok && !p.is_null()).then(|| {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(p, len)))
        });
        CoTaskMemFree(p as _);
        result
    }
}

pub fn home() -> PathBuf {
    known_folder(&FOLDERID_Profile).unwrap_or_else(|| PathBuf::from("C:\\"))
}

pub struct Place {
    pub label: String,
    pub path: PathBuf,
    pub mood: Mood,
}

/// The user's own folders. Quick: nothing is read from disk.
pub fn places() -> Vec<Place> {
    [
        ("Home", FOLDERID_Profile, Mood::Home),
        ("Desktop", FOLDERID_Desktop, Mood::Desktop),
        ("Documents", FOLDERID_Documents, Mood::Documents),
        ("Downloads", FOLDERID_Downloads, Mood::Downloads),
        ("Pictures", FOLDERID_Pictures, Mood::Pictures),
        ("Music", FOLDERID_Music, Mood::Music),
        ("Videos", FOLDERID_Videos, Mood::Videos),
    ]
    .into_iter()
    .filter_map(|(label, id, mood)| {
        Some(Place { label: label.into(), path: known_folder(&id)?, mood })
    })
    .collect()
}

#[link(name = "kernel32")]
extern "system" {
    fn SetThreadErrorMode(mode: u32, old: *mut u32) -> BOOL;
}

/// Label and space of a drive. Blocks while a disc or network drive responds.
fn describe_drive(letter: char) -> Drive {
    let root = PathBuf::from(format!("{letter}:\\"));
    unsafe {
        // No "please insert a disc" boxes. SEM_FAILCRITICALERRORS = 1
        SetThreadErrorMode(1, null_mut());
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as _) >= 0;
        let mut drive = Drive {
            label: from_wide(&file_info(&root, 0, SHGFI_DISPLAYNAME).szDisplayName),
            total: 0,
            free: 0,
        };
        if drive.label.is_empty() {
            drive.label = fallback_label(letter);
        }
        GetDiskFreeSpaceExW(
            to_wide(&root).as_ptr(),
            &mut drive.free,
            &mut drive.total,
            null_mut(),
        );
        if com {
            CoUninitialize();
        }
        drive
    }
}

fn fallback_label(letter: char) -> String {
    format!("Drive ({letter}:)")
}

/// All drives, named "C:\". Can take a few seconds when a network drive is
/// unreachable; that drive is then listed without its details.
pub fn drives() -> Vec<Entry> {
    let mask = unsafe { GetLogicalDrives() };
    let letters = (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i) as char);
    // Ask all at once, so one slow drive doesn't hold up the others.
    let asked: Vec<_> = letters
        .map(|letter| {
            let (send, answer) = std::sync::mpsc::channel();
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = send.send(describe_drive(letter));
            });
            (letter, answer)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    asked
        .into_iter()
        .map(|(letter, answer)| {
            let left = deadline.saturating_duration_since(Instant::now());
            let drive = answer.recv_timeout(left).unwrap_or_else(|_| Drive {
                label: fallback_label(letter),
                total: 0,
                free: 0,
            });
            let name = format!("{letter}:\\");
            let mut entry = Entry::new(name.as_ref(), 0, 0, FILE_ATTRIBUTE_DIRECTORY);
            entry.drive = Some(Box::new(drive));
            entry
        })
        .collect()
}

/// True for paths on a built-in or removable drive.
pub fn is_local(path: &Path) -> bool {
    let Some(Component::Prefix(p)) = path.components().next() else { return false };
    let std::path::Prefix::Disk(letter) = p.kind() else { return false };
    let root = to_wide(format!("{}:\\", letter as char));
    // DRIVE_REMOVABLE = 2, DRIVE_FIXED = 3
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3)
}

pub fn free_space(path: &Path) -> Option<u64> {
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(to_wide(path).as_ptr(), &mut free, null_mut(), null_mut())
    };
    (ok != 0).then_some(free)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const QUIET: u32 = FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ledge-{name}-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_and_moves() {
        let d = temp("ops");
        let (a, b) = (d.join("a"), d.join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("one.txt"), "1").unwrap();
        fs::write(a.join("sub/deep é.txt"), "2").unwrap();
        let src = [a.join("one.txt"), a.join("sub")];

        assert_eq!(run_file_op(null_mut(), FileOp::Copy, &src, Some(&b), QUIET), Ok(true));
        assert_eq!(fs::read_to_string(b.join("sub/deep é.txt")).unwrap(), "2");
        assert!(a.join("one.txt").exists());

        // Pasting beside the original must keep it and add a copy.
        run_file_op(null_mut(), FileOp::Copy, &src[..1], Some(&a), QUIET).unwrap();
        assert_eq!(fs::read_dir(&a).unwrap().count(), 3);

        let c = d.join("c");
        fs::create_dir(&c).unwrap();
        assert_eq!(run_file_op(null_mut(), FileOp::Move, &src, Some(&c), QUIET), Ok(true));
        assert!(!a.join("sub").exists() && c.join("sub/deep é.txt").exists());

        assert!(run_file_op(null_mut(), FileOp::Copy, &src, Some(&b), QUIET).is_err());
        let missing = d.join("missing");
        assert!(run_file_op(null_mut(), FileOp::Copy, &[c.join("one.txt")], Some(&missing), QUIET).is_err());
        assert!(!missing.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_empty_or_relative_sources() {
        assert!(run_file_op(null_mut(), FileOp::Recycle, &[], None, QUIET).is_err());
        assert!(run_file_op(null_mut(), FileOp::Recycle, &["x".into()], None, QUIET).is_err());
    }

    #[test]
    fn deleting_always_asks() {
        for extra in [0, QUIET, u32::MAX] {
            let (func, flags) = plan(FileOp::Delete, extra);
            assert_eq!((func, flags & (FOF_NOCONFIRMATION | FOF_ALLOWUNDO)), (FO_DELETE, 0));
            let (func, flags) = plan(FileOp::Recycle, extra);
            let keep = FOF_ALLOWUNDO | FOF_WANTNUKEWARNING;
            assert_eq!((func, flags & (keep | FOF_NOCONFIRMATION)), (FO_DELETE, keep));
        }
        assert!(run_file_op(null_mut(), FileOp::Delete, &[], None, 0).is_err());
        assert!(run_file_op(null_mut(), FileOp::Delete, &["x".into()], None, 0).is_err());
    }

    /// Windows would quietly use "a" when asked for "a.".
    #[test]
    fn never_touches_a_similar_name() {
        assert!(is_exact(Path::new(r"C:\a b\.c d.e")) && is_exact(Path::new(r"\\server\share\x")));
        for bad in [r"C:\a.", r"C:\a ", r"C:\b.\c", r"C:\*", r"C:\a?", "C:\\a\0b", r"C:x", r"\x"] {
            assert!(!is_exact(Path::new(bad)), "{bad:?}");
        }
        let d = temp("similar");
        fs::write(d.join("a"), "a").unwrap();
        assert!(run_file_op(null_mut(), FileOp::Move, &[d.join("a.")], Some(&d.join("b")), QUIET).is_err());
        assert!(rename(&d.join("a."), &d.join("c")).is_err());
        assert!(d.join("a").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn makes_new_files() {
        let d = temp("new");
        fs::create_dir(d.join("New text file (2).txt")).unwrap();
        assert_eq!(new_file(&d).unwrap(), d.join("New text file.txt"));
        fs::write(d.join("New text file.txt"), "keep").unwrap();
        assert_eq!(new_file(&d).unwrap(), d.join("New text file (3).txt"));
        assert_eq!(fs::read_to_string(d.join("New text file.txt")).unwrap(), "keep");
        assert!(new_file(&d.join("missing")).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rename_never_overwrites() {
        let d = temp("rename");
        fs::write(d.join("a"), "a").unwrap();
        fs::write(d.join("b"), "b").unwrap();
        assert!(rename(&d.join("a"), &d.join("b")).is_err());
        assert_eq!(fs::read_to_string(d.join("b")).unwrap(), "b");
        rename(&d.join("a"), &d.join("A")).unwrap();
        rename(&d.join("A"), &d.join("c")).unwrap();
        assert!(d.join("c").exists() && !d.join("a").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn describes_kinds_places_and_drives() {
        let txt = kind("txt", false);
        assert!(!txt.label.is_empty() && txt.known);
        for (ext, dir) in [("", false), ("", true), ("zz-not-a-type", false), ("a\\b", false)] {
            let k = kind(ext, dir);
            assert!(!k.known && !k.label.is_empty(), "{ext}");
        }
        let places = places();
        assert!(places[0].label == "Home" && places[0].path == home() && places[0].mood == Mood::Home);
        assert!(free_space(&home()).unwrap() > 0);
        assert!(!is_local(Path::new(r"\\server\share")));

        let t = Instant::now();
        let drives = drives();
        println!("{} drives in {:?}", drives.len(), t.elapsed());
        let system = drives.iter().find(|e| home().starts_with(e.name())).unwrap();
        let info = system.drive.as_ref().unwrap();
        println!("{} {} {}", info.label, info.free, info.total);
        assert!(system.is_dir() && info.free > 0 && info.total > info.free && !info.label.is_empty());
        println!("dark {}, animations {}", system_dark(), animations_on());
    }

    /// Runs on a private window station, which has its own clipboard, so the
    /// real one is left alone.
    #[test]
    fn clipboard_round_trip() {
        use windows_sys::Win32::System::StationsAndDesktops::*;
        use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow};
        const ALL: u32 = 0x1000_0000; // GENERIC_ALL
        unsafe {
            let original = GetProcessWindowStation();
            let station = CreateWindowStationW(null(), 0, ALL, null());
            assert!(!station.is_null() && SetProcessWindowStation(station) != 0);
            let desk = CreateDesktopW(to_wide("t").as_ptr(), null(), null(), 0, ALL, null());
            assert!(!desk.is_null() && SetThreadDesktop(desk) != 0);
            let class = to_wide("STATIC");
            let w = CreateWindowExW(
                0, class.as_ptr(), null(), 0, 0, 0, 0, 0,
                null_mut(), null_mut(), null_mut(), null(),
            );
            assert!(!w.is_null());

            assert!(!clipboard_has_files());
            let files = vec![PathBuf::from(r"C:\a b\ünï.txt"), PathBuf::from(r"D:\two")];
            for cut in [true, false] {
                assert!(clipboard_set_files(w, &files, cut));
                assert!(clipboard_has_files());
                assert_eq!(clipboard_get_files(w), Some((files.clone(), cut)));
            }
            assert_eq!(clipboard_get_text(w), None);
            assert!(clipboard_set_text(w, "C:\\x ünï 😀".as_ref()));
            assert_eq!(clipboard_get_text(w).as_deref(), Some("C:\\x ünï 😀"));
            assert_eq!(clipboard_get_files(w), None);
            DestroyWindow(w);
            SetProcessWindowStation(original);
        }
    }
}
