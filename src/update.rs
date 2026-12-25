//! Keeps Ledge up to date from its GitHub releases.
//!
//! Each release has an `update.txt` with the version and the SHA-256 of the
//! portable program, which is the same program the installer installs. A newer
//! one takes the place of this file. Windows lets a running program be renamed,
//! so open windows carry on and the next one is the new version.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::{fs, io};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

use crate::model::to_wide;
use crate::{folders, settings};

/// Fixed when building, so nothing on a user's PC can point it elsewhere.
const RELEASES: &str = match option_env!("LEDGE_UPDATE_BASE") {
    Some(test) => test,
    None => "https://github.com/kgp-wtf/ledge/releases",
};
const EVERY: Duration = Duration::from_secs(20 * 60 * 60);
const MAX_PROGRAM: usize = 64 << 20;
const UNINSTALL: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F0B3C52-3E0E-4B0B-9C57-5B7F1D4B8E21}_is1";

type Version = [u32; 3];

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Nothing newer.
    Current,
    /// This version is in place for the next window.
    Installed(String),
}

/// Held while files change places, and for good once the program ends.
static SWAPPING: Mutex<()> = Mutex::new(());

/// Waits for a swap in progress, and prevents a new one, before exiting.
pub fn finish() {
    std::mem::forget(lock());
}

fn lock() -> MutexGuard<'static, ()> {
    SWAPPING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The quiet check after starting. `None` if there was nothing to do.
pub fn automatic(enabled: bool) -> Option<Result<Outcome, String>> {
    let _only = Only::new()?;
    let exe = std::env::current_exe().ok()?;
    tidy(&exe);
    if !enabled || cfg!(debug_assertions) || stamp().is_some_and(|f| recent(&f)) {
        return None;
    }
    Some(run(&exe))
}

pub fn check_now() -> Result<Outcome, String> {
    let _only = Only::new().ok_or("Ledge is already checking for updates.")?;
    run(&std::env::current_exe().map_err(|e| e.to_string())?)
}

fn run(exe: &Path) -> Result<Outcome, String> {
    const OFFLINE: &str = "Couldn't check for updates. Try again later.";
    let text = fetch(&format!("{RELEASES}/latest/download/update.txt"), 4096).ok_or(OFFLINE)?;
    let (version, hash) = parse(&String::from_utf8_lossy(&text)).ok_or(OFFLINE)?;
    if let Some(f) = stamp() {
        let _ = f.parent().map(fs::create_dir_all);
        mark(&f);
    }
    if Some(version) <= numbers(env!("CARGO_PKG_VERSION")) {
        return Ok(Outcome::Current);
    }
    let name = dotted(version);
    // Another window may have done it already.
    if fs::read(exe).ok().and_then(|b| sha256(&b)) != Some(hash) {
        let program = fetch(&format!("{RELEASES}/download/v{name}/Ledge-{name}-Portable.exe"), MAX_PROGRAM)
            .ok_or("Couldn't download the update. Try again later.")?;
        if sha256(&program) != Some(hash) || !program.starts_with(b"MZ") {
            return Err("The update was damaged on the way, so it wasn't installed.".into());
        }
        swap(exe, &program).map_err(|_| "Ledge can't replace its file in this folder.")?;
    }
    relabel(UNINSTALL, exe, &name);
    Ok(Outcome::Installed(name))
}

fn beside(exe: &Path, ending: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(ending);
    name.into()
}

/// Puts `program` where `exe` is; `exe` stays beside it until it is not in use.
fn swap(exe: &Path, program: &[u8]) -> io::Result<()> {
    let _held = lock();
    let new = beside(exe, ".new");
    let write = || {
        let mut f = fs::File::create(&new)?;
        io::Write::write_all(&mut f, program)?;
        f.sync_all()
    };
    let result = write().and_then(|()| {
        // Older windows may still be using an earlier one.
        let old = (0..100)
            .map(|n| beside(exe, &format!(".{n}.old")))
            .find(|p| !p.exists())
            .ok_or(io::ErrorKind::AlreadyExists)?;
        fs::rename(exe, &old)?;
        fs::rename(&new, exe).inspect_err(|_| {
            let _ = fs::rename(&old, exe);
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result
}

/// Removes what earlier updates left. Files still in use stay for next time.
fn tidy(exe: &Path) {
    let _ = fs::remove_file(beside(exe, ".new"));
    for n in 0..100 {
        let old = beside(exe, &format!(".{n}.old"));
        if old.exists() {
            let _ = fs::remove_file(old);
        }
    }
}

/// Shows the new version in Windows' list of apps, if this copy is the one there.
fn relabel(key: &str, exe: &Path, version: &str) {
    let listed = folders::get(key, "InstallLocation");
    if listed.is_some_and(|dir| Some(Path::new(&dir)) == exe.parent()) {
        folders::set(key, "DisplayVersion", version);
        folders::set(key, "DisplayName", &format!("Ledge {version}"));
    }
}

/// Its age tells when the last check was.
fn stamp() -> Option<PathBuf> {
    Some(settings::file()?.with_file_name("last-update-check"))
}

fn recent(stamp: &Path) -> bool {
    let age = || fs::metadata(stamp).ok()?.modified().ok()?.elapsed().ok();
    age().is_some_and(|age| age < EVERY)
}

/// Not empty: writing nothing to an empty file leaves its time as it was.
fn mark(stamp: &Path) {
    let _ = fs::write(stamp, env!("CARGO_PKG_VERSION"));
}

fn numbers(text: &str) -> Option<Version> {
    let parts = text.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u32>>>()?;
    parts.try_into().ok()
}

fn dotted([a, b, c]: Version) -> String {
    format!("{a}.{b}.{c}")
}

fn parse(text: &str) -> Option<(Version, [u8; 32])> {
    let value = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
    let hex = value("sha256").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let mut hash = [0; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some((numbers(value("version")?)?, hash))
}

fn sha256(data: &[u8]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let code = unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), 32)
    };
    (code == 0).then_some(out)
}

/// Only one Ledge looks for updates at a time.
struct Only(HANDLE);

impl Only {
    fn new() -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(null(), 0, to_wide(r"Local\LedgeUpdate").as_ptr());
            let taken = GetLastError() == ERROR_ALREADY_EXISTS;
            let only = (!handle.is_null()).then_some(Only(handle))?;
            (!taken).then_some(only)
        }
    }
}

impl Drop for Only {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct Net(*mut core::ffi::c_void);

impl Net {
    fn new(handle: *mut core::ffi::c_void) -> Option<Self> {
        (!handle.is_null()).then_some(Net(handle))
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Gets a whole file. Windows checks the certificate, follows GitHub's
/// redirects and refuses any from https to http.
fn fetch(url: &str, limit: usize) -> Option<Vec<u8>> {
    let (secure, rest) = match url.strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => (false, url.strip_prefix("http://")?),
    };
    let (host, path) = rest.split_once('/')?;
    let (host, port) = match host.split_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (host, if secure { 443 } else { 80 }),
    };
    let agent = to_wide(concat!("Ledge/", env!("CARGO_PKG_VERSION")));
    let (host, path, get) = (to_wide(host), to_wide(format!("/{path}")), to_wide("GET"));
    unsafe {
        let session = Net::new(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000);
        let connection = Net::new(WinHttpConnect(session.0, host.as_ptr(), port, 0))?;
        let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
        let request = Net::new(WinHttpOpenRequest(
            connection.0, get.as_ptr(), path.as_ptr(), null(), null(), null(), flags,
        ))?;
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return None;
        }
        let (mut status, mut size) = (0u32, 4u32);
        let query = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        if WinHttpQueryHeaders(request.0, query, null(), &mut status as *mut u32 as _, &mut size, null_mut()) == 0
            || status != 200
        {
            return None;
        }
        let (mut out, mut part) = (Vec::new(), vec![0u8; 64 << 10]);
        loop {
            let mut got = 0;
            if WinHttpReadData(request.0, part.as_mut_ptr() as _, part.len() as u32, &mut got) == 0 {
                return None;
            }
            if got == 0 {
                return Some(out);
            }
            out.extend_from_slice(&part[..got as usize]);
            if out.len() > limit {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_once_a_day() {
        let file = std::env::temp_dir().join(format!("ledge-stamp-{}", std::process::id()));
        assert!(!recent(&file));
        // Empty, as older versions left it, and then as this one does.
        fs::write(&file, "").unwrap();
        for _ in 0..2 {
            let old = std::time::SystemTime::now() - EVERY * 2;
            fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
            assert!(!recent(&file));
            mark(&file);
            assert!(recent(&file));
        }
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn reads_the_release_file() {
        let hash = "ab".repeat(32);
        let text = format!("version=1.10.2\r\nsha256={hash}\r\nlater=ignored\r\n");
        assert_eq!(parse(&text), Some(([1, 10, 2], [0xAB; 32])));
        for bad in ["", "Not Found", "version=1.2.3", "version=1.2\nsha256=HASH", "version=1.2.3.4\nsha256=HASH",
            r"version=1.2.3\..\x
sha256=HASH", "version=1.2.3\nsha256=zz", "version=1.2.3\nsha256=HASH00"]
        {
            assert_eq!(parse(&bad.replace("HASH", &hash)), None, "{bad}");
        }
        assert!(numbers("1.10.0") > numbers("1.9.9"));
        assert!(numbers(env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    fn hashes() {
        let hex: String = sha256(b"abc").unwrap().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn relabels_only_the_installed_copy() {
        let key = format!(r"Software\LedgeTest-label-{}", std::process::id());
        folders::set(&key, "InstallLocation", r"C:\Apps\Ledge\");
        relabel(&key, Path::new(r"C:\Downloads\ledge.exe"), "9.9.9");
        assert_eq!(folders::get(&key, "DisplayVersion"), None);
        relabel(&key, Path::new(r"C:\Apps\Ledge\ledge.exe"), "9.9.9");
        assert_eq!(folders::get(&key, "DisplayVersion").as_deref(), Some("9.9.9"));
        assert_eq!(folders::get(&key, "DisplayName").as_deref(), Some("Ledge 9.9.9"));
        let name = to_wide(&key);
        unsafe {
            use windows_sys::Win32::System::Registry::*;
            RegDeleteTreeW(HKEY_CURRENT_USER, name.as_ptr());
        }
    }

    /// Needs the internet: a real download, through GitHub's redirect.
    #[test]
    #[ignore]
    fn downloads_from_github() {
        let base = "https://github.com/kgp-wtf/ledge/releases/download/v1.0.0";
        let program = fetch(&format!("{base}/Ledge-1.0.0-Portable.exe"), MAX_PROGRAM).unwrap();
        let hash = "dc6fb0a04ff905039ae887c4d3f6119ccb7bd729d2aa7cd0bb0a474efa46e839";
        assert_eq!(parse(&format!("version=1.0.0\nsha256={hash}")).unwrap().1, sha256(&program).unwrap());
        assert!(fetch(&format!("{base}/Ledge-1.0.0-Portable.exe"), 1000).is_none());
        assert!(fetch(&format!("{base}/missing.txt"), 4096).is_none());
    }

    #[test]
    fn swaps_and_tidies() {
        let d = std::env::temp_dir().join(format!("ledge-upd-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let exe = d.join("My Ledge.exe");
        fs::write(&exe, "one").unwrap();
        fs::write(d.join("My Ledge.exe.notes.old"), "the user's own").unwrap();
        swap(&exe, b"two").unwrap();
        swap(&exe, b"three").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"three");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 4);
        tidy(&exe);
        let mut left: Vec<_> = fs::read_dir(&d).unwrap().map(|f| f.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["My Ledge.exe", "My Ledge.exe.notes.old"]);
        // Nothing to replace: no leftovers, no program out of nowhere.
        assert!(swap(&d.join("gone.exe"), b"x").is_err());
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2);
        fs::remove_dir_all(&d).unwrap();
    }
}
