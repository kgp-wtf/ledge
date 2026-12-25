//! Copying, moving and deleting.
//!
//! Nothing is ever replaced: a taken name becomes "a (2).txt". What is copied
//! grows in a hidden folder beside its place and gets the real name when it is
//! complete, so an item is always wholly there or not at all.

use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{disks, FileOp};
use crate::model::plain;
use crate::trash;

#[derive(Debug)]
pub enum Failure {
    Stopped,
    Problem(String),
    /// A problem that all other items would have as well: the disk is full.
    Full(String),
}

pub type Result<T> = std::result::Result<T, Failure>;

pub fn problem(text: impl Into<String>) -> Failure {
    Failure::Problem(text.into())
}

fn because(what: String, e: &io::Error) -> Failure {
    let text = format!("{what}: {}.", plain(e));
    match e.raw_os_error() {
        Some(libc::ENOSPC | libc::EDQUOT) => Failure::Full(text),
        _ => Failure::Problem(text),
    }
}

fn cant_read(path: &Path, e: &io::Error) -> Failure {
    because(format!("Couldn't read \u{201C}{}\u{201D}", name_of(path)), e)
}

pub fn cant_write(path: &Path, e: &io::Error) -> Failure {
    if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EILSEQ)) {
        return problem(format!("\u{201C}{}\u{201D} has a name that this disk can't hold.", name_of(path)));
    }
    because(format!("Couldn't write \u{201C}{}\u{201D}", name_of(path)), e)
}

pub fn cant_move(path: &Path, e: &io::Error) -> Failure {
    because(format!("Couldn't move \u{201C}{}\u{201D}", name_of(path)), e)
}

pub fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

pub fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

// ---- progress --------------------------------------------------------------

/// How many actions are running, which share these counters.
static ACTIVE: Mutex<u32> = Mutex::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicU64 = AtomicU64::new(1);
/// Actions up to this number have to stop.
static STOPPED: AtomicU64 = AtomicU64::new(0);

/// How far the running actions are, in thousandths, once that is known.
pub fn progress() -> Option<u32> {
    let (done, total) = (DONE.load(Relaxed), TOTAL.load(Relaxed));
    (total > 0).then(|| (done as f64 / total as f64 * 1000.0).min(1000.0) as u32)
}

/// Stops the running actions, but none that start later.
pub fn cancel() {
    STOPPED.store(NEXT.load(Relaxed) - 1, Relaxed);
}

/// Stops the running actions and waits until they have cleaned up.
pub fn finish() {
    cancel();
    let start = Instant::now();
    while *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) > 0 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Counts for one action, and notices a stop.
pub struct Meter {
    id: u64,
    buffer: Vec<u8>,
}

impl Meter {
    pub fn new() -> Meter {
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if *active == 0 {
            DONE.store(0, Relaxed);
            TOTAL.store(0, Relaxed);
        }
        *active += 1;
        Meter { id: NEXT.fetch_add(1, Relaxed), buffer: Vec::new() }
    }

    pub fn expect(&self, amount: u64) {
        TOTAL.fetch_add(amount, Relaxed);
    }

    pub fn add(&self, amount: u64) -> Result<()> {
        if STOPPED.load(Relaxed) >= self.id {
            return Err(Failure::Stopped);
        }
        DONE.fetch_add(amount, Relaxed);
        Ok(())
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        *active -= 1;
        if *active == 0 {
            TOTAL.store(0, Relaxed);
        }
    }
}

/// What a file counts beside its content, so that many small ones show too.
const EACH: u64 = 4096;

// ---- names -----------------------------------------------------------------

/// "a (2).txt" for "a.txt" and 2; the name itself for 1. Never longer than `most` bytes.
pub fn numbered(name: &OsStr, dir: bool, n: u32, most: usize) -> OsString {
    let bytes = name.as_bytes();
    let dot = |b: &[u8]| b.iter().rposition(|&c| c == b'.').filter(|&d| d > 0);
    let mut cut = dot(bytes).filter(|&d| !dir && bytes.len() - d < 40).unwrap_or(bytes.len());
    // "a.tar.gz" is one ending.
    if let Some(tar) = dot(&bytes[..cut]).filter(|&d| cut < bytes.len() && bytes[d..cut].eq_ignore_ascii_case(b".tar")) {
        cut = tar;
    }
    let (stem, end) = bytes.split_at(cut);
    let number = if n > 1 { format!(" ({n})") } else { String::new() };
    let mut room = most.saturating_sub(number.len() + end.len()).min(stem.len());
    // Not in the middle of a letter.
    while room > 0 && room < stem.len() && stem[room] & 0xC0 == 0x80 {
        room -= 1;
    }
    OsString::from_vec([&stem[..room], number.as_bytes(), end].concat())
}

const LONGEST: usize = 255;

pub fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::from)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Moves within a disk. Never replaces anything, not even a file made this very moment.
pub fn put(from: &Path, to: &Path) -> io::Result<()> {
    let (a, b) = (c_path(from)?, c_path(to)?);
    let moved = check(unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) });
    match moved.as_ref().err().and_then(io::Error::raw_os_error) {
        // Some file systems don't know this way.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => put_slowly(from, to),
        _ => moved,
    }
}

/// Takes the name with something empty first, which a rename may then replace.
fn put_slowly(from: &Path, to: &Path) -> io::Result<()> {
    if from.symlink_metadata()?.is_dir() {
        fs::create_dir(to)?;
        // Only goes through while the new folder is still empty.
        return fs::rename(from, to).inspect_err(|_| drop(fs::remove_dir(to)));
    }
    let taken = OpenOptions::new().write(true).create_new(true).open(to)?.metadata()?;
    let ours = || to.symlink_metadata().is_ok_and(|m| m.len() == 0 && (m.dev(), m.ino()) == (taken.dev(), taken.ino()));
    if !ours() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to).inspect_err(|_| {
        if ours() {
            let _ = fs::remove_file(to);
        }
    })
}

/// Moves something into a folder, under the first name that is free.
pub fn put_free(from: &Path, folder: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let dir = from.symlink_metadata()?.is_dir();
    for n in 1..100_000 {
        let to = folder.join(numbered(name, dir, n, LONGEST));
        if exists(&to) {
            continue;
        }
        match put(from, &to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            other => return other.map(|()| to),
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

// ---- checks ----------------------------------------------------------------

/// The path with everything but its last part resolved.
pub fn real(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(path.parent().unwrap_or(path).canonicalize()?.join(name))
}

/// Refuses to put a folder into itself, however its path is written.
fn check_inside(source: &Path, dest: &Path, verb: &str) -> Result<()> {
    let info = source.symlink_metadata().map_err(|e| cant_read(source, &e))?;
    if !info.is_dir() {
        return Ok(());
    }
    let dest = dest.canonicalize().map_err(|e| cant_read(dest, &e))?;
    let same = |p: &Path| p.metadata().is_ok_and(|m| (m.dev(), m.ino()) == (info.dev(), info.ino()));
    if dest.ancestors().any(same) {
        return Err(problem(format!("\u{201C}{}\u{201D} can't be {verb} into itself.", name_of(source))));
    }
    Ok(())
}

/// Refuses to take away what the system or the person's own files hang on.
fn check_removable(source: &Path, mounts: &[disks::Mount]) -> Result<()> {
    let path = real(source).map_err(|e| cant_read(source, &e))?;
    let info = path.symlink_metadata().map_err(|e| cant_read(source, &e))?;
    if !info.is_dir() {
        return Ok(());
    }
    if mounts.iter().any(|m| m.point.starts_with(&path)) {
        return Err(problem(format!("\u{201C}{}\u{201D} is a disk or has one in it. Eject that first.", name_of(source))));
    }
    let home = super::home();
    if home.canonicalize().unwrap_or(home).starts_with(&path) {
        return Err(problem(format!("\u{201C}{}\u{201D} holds all of your own files, so it stays.", name_of(source))));
    }
    Ok(())
}

fn may_change(folder: &Path) -> bool {
    c_path(folder).is_ok_and(|p| unsafe { libc::faccessat(libc::AT_FDCWD, p.as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) } == 0)
}

// ---- copying ---------------------------------------------------------------

struct Item {
    path: PathBuf,
    /// Its place in the stage, starting with what was chosen.
    place: PathBuf,
    info: Metadata,
}

struct Plan {
    items: Vec<Item>,
    /// Pipes, devices and links that can't be kept there.
    skipped: usize,
    /// For a move, which has to be complete.
    strict: bool,
}

impl Plan {
    fn new(source: &Path, place: PathBuf, strict: bool, meter: &Meter) -> Result<Plan> {
        let mut plan = Plan { items: Vec::new(), skipped: 0, strict };
        plan.gather(source.into(), place, meter)?;
        Ok(plan)
    }

    /// Lists a file, or a folder with all in it. Links aren't followed.
    fn gather(&mut self, path: PathBuf, place: PathBuf, meter: &Meter) -> Result<()> {
        meter.add(0)?;
        let info = path.symlink_metadata().map_err(|e| cant_read(&path, &e))?;
        if !info.is_dir() && !info.is_file() && !info.is_symlink() {
            self.skip(&path)?;
            return Ok(());
        }
        let dir = info.is_dir();
        self.items.push(Item { path: path.clone(), place: place.clone(), info });
        if dir {
            let inside = fs::read_dir(&path).and_then(Iterator::collect::<io::Result<Vec<_>>>).map_err(|e| cant_read(&path, &e))?;
            if self.strict && !inside.is_empty() && !may_change(&path) {
                return Err(cant_move(&path, &io::Error::from_raw_os_error(libc::EACCES)));
            }
            for entry in inside {
                self.gather(entry.path(), place.join(entry.file_name()), meter)?;
            }
        }
        Ok(())
    }

    fn skip(&mut self, path: &Path) -> Result<()> {
        if self.strict {
            let name = name_of(path);
            return Err(problem(format!("\u{201C}{name}\u{201D} is a pipe, device or link that can't be moved to another disk, so it all stays.")));
        }
        self.skipped += 1;
        Ok(())
    }

    fn weight(&self) -> u64 {
        self.items.iter().map(|i| if i.info.is_file() { i.info.len() + EACH } else { EACH }).sum()
    }

    /// What it takes at least; files with holes take less than their length.
    fn size(&self) -> u64 {
        self.items.iter().filter(|i| i.info.is_file()).map(|i| i.info.len().min(i.info.blocks() * 512)).sum()
    }

    fn copy(&mut self, stage: &Stage, meter: &mut Meter) -> Result<()> {
        let mut without = 0;
        for i in 0..self.items.len() {
            meter.add(EACH)?;
            let item = &self.items[i];
            let new = stage.0.join(&item.place);
            let cant = |e: io::Error| cant_write(&item.path, &e);
            if item.info.is_dir() {
                fs::DirBuilder::new().mode(0o700).create(&new).map_err(cant)?;
            } else if item.info.is_symlink() {
                let to = fs::read_link(&item.path).map_err(|e| cant_read(&item.path, &e))?;
                match std::os::unix::fs::symlink(to, &new) {
                    Ok(()) => dress_link(&new, &item.info, self.strict),
                    // Memory sticks don't know links.
                    Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS)) => {
                        if self.strict {
                            let path = item.path.clone();
                            self.skip(&path)?;
                        }
                        without += 1;
                    }
                    Err(e) => return Err(cant(e)),
                }
            } else {
                copy_file(item, &new, self.strict, meter)?;
            }
        }
        self.skipped += without;
        // Filling a folder changes its time, so these come last.
        for item in self.items.iter().rev().filter(|i| i.info.is_dir()) {
            if let (Ok(from), Ok(to)) = (File::open(&item.path), File::open(stage.0.join(&item.place))) {
                dress(&from, &to, &item.info, self.strict);
            }
        }
        Ok(())
    }

    /// Removes exactly what was copied; whatever changed or came since stays.
    /// Returns the first thing that should have gone.
    fn remove_sources(&self) -> std::result::Result<(), String> {
        let mut left = None;
        for item in self.items.iter().rev() {
            let same = |now: &Metadata| {
                let id = |m: &Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
                id(now) == id(&item.info)
            };
            let removed = if item.info.is_dir() {
                // Only goes through for empty ones.
                fs::remove_dir(&item.path)
            } else {
                match item.path.symlink_metadata() {
                    Ok(now) if same(&now) => fs::remove_file(&item.path),
                    Ok(_) => Err(io::ErrorKind::Other.into()),
                    Err(e) => Err(e),
                }
            };
            if removed.is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
                left = left.or(Some(name_of(&item.path)));
            }
        }
        left.map_or(Ok(()), Err)
    }
}

/// A new hidden folder for unfinished work. It goes away with this value.
pub struct Stage(PathBuf);

impl Stage {
    pub fn new(folder: &Path) -> Result<Stage> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            let path = folder.join(format!(".ledge-part-{}-{}", std::process::id(), NEXT.fetch_add(1, Relaxed)));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Stage(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(because(format!("Couldn't write to \u{201C}{}\u{201D}", name_of(folder)), &e)),
            }
        }
    }

    /// Gives something finished its real place.
    fn settle(&self, plan: &Plan, land: &dyn Fn(&Path) -> io::Result<PathBuf>) -> io::Result<PathBuf> {
        let top = &plan.items[0];
        let now = self.0.join(&top.place);
        // A folder that is write-protected can't be moved out of the stage.
        let mode = |p: &Path| p.symlink_metadata().map(|m| m.mode() & 0o7777);
        let shut = if top.info.is_dir() { mode(&now).ok().filter(|m| m & 0o300 != 0o300) } else { None };
        if let Some(mode) = shut {
            fs::set_permissions(&now, PermissionsExt::from_mode(mode | 0o300))?;
        }
        let new = land(&now)?;
        if let Some(mode) = shut {
            let _ = fs::set_permissions(&new, PermissionsExt::from_mode(mode));
        }
        Ok(new)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        wipe(&self.0);
    }
}

/// Removes unfinished copies, even those that are write-protected already.
fn wipe(path: &Path) {
    if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let _ = fs::set_permissions(path, PermissionsExt::from_mode(0o700));
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            wipe(&entry.path());
        }
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn changed(path: &Path) -> Failure {
    problem(format!("\u{201C}{}\u{201D} changed while it was being copied.", name_of(path)))
}

fn copy_file(item: &Item, new: &Path, moving: bool, meter: &mut Meter) -> Result<()> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    let from = OpenOptions::new().read(true).custom_flags(flags).open(&item.path).map_err(|e| cant_read(&item.path, &e))?;
    let info = from.metadata().map_err(|e| cant_read(&item.path, &e))?;
    if !info.is_file() {
        return Err(changed(&item.path));
    }
    let to = OpenOptions::new().write(true).create_new(true).mode(0o600).open(new).map_err(|e| cant_write(&item.path, &e))?;
    copy_data(&from, &to, info.len(), &item.path, meter)?;
    dress(&from, &to, &item.info, moving);
    // Network disks may only say here that something went wrong.
    let fd = std::os::fd::IntoRawFd::into_raw_fd(to);
    check(unsafe { libc::close(fd) }).map_err(|e| cant_write(&item.path, &e))
}

fn copy_data(from: &File, to: &File, size: u64, path: &Path, meter: &mut Meter) -> Result<()> {
    if size == 0 {
        // Empty, or one of the system's own files, which don't tell their size.
        let end = copy_part(from, to, 0, u64::MAX, path, meter)?;
        return if end < 1 << 30 { Ok(()) } else { Err(changed(path)) };
    }
    // The same data can belong to both files on some file systems.
    const FICLONE: libc::c_ulong = 0x4004_9409;
    if unsafe { libc::ioctl(to.as_raw_fd(), FICLONE as _, from.as_raw_fd()) } == 0 {
        return meter.add(size);
    }
    // Keeps holes in files such as virtual disks.
    let sparse = from.metadata().is_ok_and(|m| m.blocks() * 512 < size) && disks::kind_of_disk(from) != disks::ZFS;
    let seek = |at: u64, what| unsafe { libc::lseek(from.as_raw_fd(), at as i64, what) };
    let mut at = 0;
    while at < size {
        let (mut start, mut end) = (at, size);
        if sparse {
            start = match seek(at, libc::SEEK_DATA) {
                n if n >= 0 => (n as u64).min(size),
                // Nothing but a hole is left.
                _ if io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) => size,
                _ => at,
            };
            if start < size {
                end = u64::try_from(seek(start, libc::SEEK_HOLE)).ok().filter(|&n| n > start).unwrap_or(size).min(size);
            }
        }
        meter.add(start - at)?;
        if start < size && copy_part(from, to, start, end, path, meter)? < end {
            return Err(changed(path));
        }
        at = end;
    }
    if sparse {
        to.set_len(size).map_err(|e| cant_write(path, &e))?;
    }
    Ok(())
}

/// Copies up to `end` or the end of the file, and returns where that was.
fn copy_part(from: &File, to: &File, start: u64, end: u64, path: &Path, meter: &mut Meter) -> Result<u64> {
    let mut at = start;
    // The system can do it on its own, on network disks even without sending anything.
    while at < end && end != u64::MAX {
        meter.add(0)?;
        let (mut a, mut b) = (at as i64, at as i64);
        let most = (end - at).min(4 << 20) as usize;
        let n = unsafe { libc::copy_file_range(from.as_raw_fd(), &mut a, to.as_raw_fd(), &mut b, most, 0) };
        if n <= 0 {
            break; // the other way finds out what is wrong, if anything
        }
        at += n as u64;
        meter.add(n as u64)?;
    }
    if at >= end {
        return Ok(at);
    }
    let mut buffer = std::mem::take(&mut meter.buffer);
    buffer.resize(256 * 1024, 0);
    while at < end {
        meter.add(0)?;
        let most = (end - at).min(buffer.len() as u64) as usize;
        match from.read_at(&mut buffer[..most], at) {
            Ok(0) => break,
            Ok(n) => {
                to.write_all_at(&buffer[..n], at).map_err(|e| cant_write(path, &e))?;
                at += n as u64;
                meter.add(n as u64)?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(cant_read(path, &e)),
        }
    }
    meter.buffer = buffer;
    Ok(at)
}

fn times(info: &Metadata) -> [libc::timespec; 2] {
    [
        libc::timespec { tv_sec: info.atime(), tv_nsec: info.atime_nsec() },
        libc::timespec { tv_sec: info.mtime(), tv_nsec: info.mtime_nsec() },
    ]
}

fn dress_link(new: &Path, info: &Metadata, moving: bool) {
    let Ok(path) = c_path(new) else { return };
    unsafe {
        if moving {
            libc::lchown(path.as_ptr(), info.uid(), info.gid());
        }
        libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times(info).as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

/// Gives a copy the permissions, extra attributes and times of the original,
/// as far as the disk can keep them.
fn dress(from: &File, to: &File, info: &Metadata, moving: bool) {
    let fd = to.as_raw_fd();
    unsafe {
        if moving && libc::fchown(fd, info.uid(), info.gid()) != 0 {
            libc::fchown(fd, u32::MAX, info.gid());
        }
        // A program that runs as its owner mustn't do so for someone else.
        let same = to.metadata().is_ok_and(|m| (m.uid(), m.gid()) == (info.uid(), info.gid()));
        let mode = info.mode() & if same { 0o7777 } else { 0o1777 };
        libc::fchmod(fd, mode);
        if !copy_attributes(from, to) {
            // Without its access list, the bits of the group mean something else.
            libc::fchmod(fd, mode & !0o070);
        }
        libc::futimens(fd, times(info).as_ptr());
    }
}

/// False if there is an access list that couldn't be copied.
fn copy_attributes(from: &File, to: &File) -> bool {
    let (a, b) = (from.as_raw_fd(), to.as_raw_fd());
    let mut names = vec![0u8; 0];
    unsafe {
        let size = libc::flistxattr(a, std::ptr::null_mut(), 0);
        if size <= 0 {
            return true;
        }
        names.resize(size as usize, 0);
        let size = libc::flistxattr(a, names.as_mut_ptr().cast(), names.len());
        names.truncate(size.max(0) as usize);
    }
    let mut good = true;
    for name in names.split(|&c| c == 0).filter(|n| !n.is_empty()) {
        // Others belong to the system, which sets them itself.
        if !name.starts_with(b"user.") && !name.starts_with(b"system.posix_acl_") {
            continue;
        }
        let Ok(key) = CString::new(name) else { continue };
        let done = unsafe {
            let size = libc::fgetxattr(a, key.as_ptr(), std::ptr::null_mut(), 0);
            let mut value = vec![0u8; size.max(0) as usize];
            let size = libc::fgetxattr(a, key.as_ptr(), value.as_mut_ptr().cast(), value.len());
            size >= 0 && libc::fsetxattr(b, key.as_ptr(), value.as_ptr().cast(), size as usize, 0) == 0
        };
        good &= done || name.starts_with(b"user.");
    }
    good
}

// ---- actions ---------------------------------------------------------------

/// What went wrong with some items while the others went on.
#[derive(Default)]
struct Trouble {
    texts: Vec<String>,
    stopped: bool,
    skipped: usize,
}

impl Trouble {
    /// Notes a failure; true if nothing more should be tried.
    fn note(&mut self, failure: Failure) -> bool {
        match failure {
            Failure::Stopped => self.stopped = true,
            Failure::Problem(text) => self.texts.push(text),
            Failure::Full(text) => {
                self.texts.push(text);
                return true;
            }
        }
        self.stopped
    }

    fn result(self) -> std::result::Result<bool, String> {
        match self.texts.len() {
            0 if self.stopped => Ok(false),
            0 if self.skipped > 0 => Err(match self.skipped {
                1 => "Copied, except for 1 pipe, device or link that can't be kept there.".into(),
                n => format!("Copied, except for {n} pipes, devices or links that can't be kept there."),
            }),
            0 => Ok(true),
            1 => Err(self.texts.into_iter().next().unwrap_or_default()),
            n => Err(format!("{} {} more had a problem as well.", self.texts[0], n - 1)),
        }
    }
}

/// Runs an action. `landed` gets (original path, path now) for each item that
/// was copied, moved or put in the Trash.
pub fn run(op: FileOp, sources: &[PathBuf], dest: Option<&Path>, landed: &mut Vec<(PathBuf, PathBuf)>) -> std::result::Result<bool, String> {
    if sources.is_empty() || sources.iter().any(|p| !p.is_absolute()) {
        return Err("Nothing to do.".into());
    }
    if sources.iter().any(|p| p.file_name().is_none()) {
        return Err("A whole disk can't be changed like this.".into());
    }
    // Something in another chosen folder goes along with it.
    let folders: HashSet<&Path> = match op {
        FileOp::Copy => HashSet::new(),
        _ => sources.iter().filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir())).map(PathBuf::as_path).collect(),
    };
    let sources: Vec<&PathBuf> = sources.iter().filter(|p| !p.ancestors().skip(1).any(|a| folders.contains(a))).collect();
    let mut meter = Meter::new();
    match (op, dest) {
        (FileOp::Copy | FileOp::Move, None) => Err("Nothing to do.".into()),
        (FileOp::Copy | FileOp::Move, Some(dest)) if !dest.is_dir() => Err("That folder no longer exists.".into()),
        (FileOp::Copy, Some(dest)) => copy(&sources, dest, landed, &mut meter),
        (FileOp::Move, Some(dest)) => move_to(&sources, dest, landed, &mut meter),
        (FileOp::Recycle, _) => recycle(&sources, landed, &mut meter),
        (FileOp::Delete, _) => delete(&sources, &meter),
    }
}

fn check_space(dest: &Path, need: u64, from: Option<&Path>) -> Result<()> {
    #[cfg(test)]
    if SKIP_SPACE_CHECK.load(Relaxed) {
        return Ok(());
    }
    // Copies on such disks can share the data and take nothing.
    if from.is_some_and(|p| disks::may_share(p, dest)) {
        return Ok(());
    }
    match disks::free_space(dest) {
        Some(free) if free < need => Err(Failure::Full("There isn't enough free space for this.".into())),
        _ => Ok(()),
    }
}

/// Puts finished things into a folder under free names.
fn into_folder<'a>(source: &'a Path, dest: &'a Path) -> impl Fn(&Path) -> io::Result<PathBuf> + 'a {
    |now| put_free(now, dest, source.file_name().unwrap_or_default())
}

fn copy(sources: &[&PathBuf], dest: &Path, landed: &mut Vec<(PathBuf, PathBuf)>, meter: &mut Meter) -> std::result::Result<bool, String> {
    let mut trouble = Trouble::default();
    let mut plans = Vec::new();
    for (n, source) in sources.iter().enumerate() {
        let plan = check_inside(source, dest, "copied").and_then(|()| Plan::new(source, n.to_string().into(), false, meter));
        match plan {
            Ok(plan) => {
                trouble.skipped += if plan.items.is_empty() { plan.skipped } else { 0 };
                if !plan.items.is_empty() {
                    plans.push((source, plan));
                }
            }
            Err(why) => {
                if trouble.note(why) {
                    return trouble.result();
                }
            }
        }
    }
    if plans.is_empty() {
        return trouble.result();
    }
    meter.expect(plans.iter().map(|(_, p)| p.weight()).sum());
    let need = plans.iter().map(|(_, p)| p.size()).sum();
    let stage = match check_space(dest, need, sources.first().map(|p| p.as_path())).and_then(|()| Stage::new(dest)) {
        Ok(stage) => stage,
        Err(why) => {
            trouble.note(why);
            return trouble.result();
        }
    };
    for (source, mut plan) in plans {
        let result = plan.copy(&stage, meter).and_then(|()| meter.add(0)).and_then(|()| {
            // A chosen link that couldn't be made is only skipped.
            if !exists(&stage.0.join(&plan.items[0].place)) {
                return Ok(None);
            }
            stage.settle(&plan, &into_folder(source, dest)).map(Some).map_err(|e| cant_write(source, &e))
        });
        match result {
            Ok(new) => {
                trouble.skipped += plan.skipped;
                landed.extend(new.map(|new| (source.to_path_buf(), new)));
            }
            Err(why) => {
                // Free again at once what the unfinished copy takes.
                wipe(&stage.0.join(&plan.items[0].place));
                if trouble.note(why) {
                    break;
                }
            }
        }
    }
    trouble.result()
}

fn move_to(sources: &[&PathBuf], dest: &Path, landed: &mut Vec<(PathBuf, PathBuf)>, meter: &mut Meter) -> std::result::Result<bool, String> {
    let mut trouble = Trouble::default();
    let mounts = disks::mounts();
    let home = dest.canonicalize().ok();
    let mut far = Vec::new();
    for source in sources {
        let near = || -> Result<Option<PathBuf>> {
            meter.add(0)?;
            check_removable(source, &mounts)?;
            check_inside(source, dest, "moved")?;
            if source.parent().is_some_and(|p| p.canonicalize().ok() == home) {
                return Ok(Some(source.to_path_buf())); // it is there already
            }
            match put_free(source, dest, source.file_name().unwrap_or_default()) {
                Ok(new) => Ok(Some(new)),
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => Ok(None),
                Err(e) => Err(cant_move(source, &e)),
            }
        };
        match near() {
            Ok(Some(new)) if new == **source => {}
            Ok(Some(new)) => landed.push((source.to_path_buf(), new)),
            Ok(None) => far.push(source),
            Err(why) => {
                if trouble.note(why) {
                    return trouble.result();
                }
            }
        }
    }
    // The others are on another disk. Each is moved completely before the next one.
    let mut plans = Vec::new();
    for source in far {
        match plan_move(source, meter) {
            Ok(plan) => plans.push((source, plan)),
            Err(why) => {
                if trouble.note(why) {
                    return trouble.result();
                }
            }
        }
    }
    meter.expect(plans.iter().map(|(_, p)| p.weight()).sum());
    for (source, plan) in plans {
        match carry(source, plan, dest, &into_folder(source, dest), meter) {
            Ok(new) => landed.push((source.to_path_buf(), new)),
            Err(why) => {
                if trouble.note(why) {
                    break;
                }
            }
        }
    }
    trouble.result()
}

fn plan_move(source: &Path, meter: &Meter) -> Result<Plan> {
    if !source.parent().is_some_and(may_change) {
        return Err(cant_move(source, &io::Error::from_raw_os_error(libc::EACCES)));
    }
    Plan::new(source, "0".into(), true, meter)
}

/// Moves by copying to `folder`, from where `land` gives it its place. The
/// original goes only once the copy is complete and really stored.
fn carry(source: &Path, mut plan: Plan, folder: &Path, land: &dyn Fn(&Path) -> io::Result<PathBuf>, meter: &mut Meter) -> Result<PathBuf> {
    check_space(folder, plan.size(), Some(source))?;
    let stage = Stage::new(folder)?;
    plan.copy(&stage, meter)?;
    let disk = File::open(&stage.0).map_err(|e| cant_write(source, &e))?;
    check(unsafe { libc::syncfs(disk.as_raw_fd()) }).map_err(|e| cant_write(source, &e))?;
    meter.add(0)?;
    let new = stage.settle(&plan, land).map_err(|e| cant_move(source, &e))?;
    // The new name has to be stored as well. From here on the copy is what counts.
    let _ = unsafe { libc::syncfs(disk.as_raw_fd()) };
    plan.remove_sources().map_err(|left| {
        problem(format!("\u{201C}{}\u{201D} was copied completely, but the original \u{201C}{left}\u{201D} couldn't be removed.", name_of(source)))
    })?;
    Ok(new)
}

/// Like `put`, but also to another disk. The copy grows in `folder`.
pub fn carry_to(source: &Path, folder: &Path, land: &dyn Fn(&Path) -> io::Result<PathBuf>, meter: &mut Meter) -> Result<PathBuf> {
    check_removable(source, &disks::mounts())?;
    let plan = plan_move(source, meter)?;
    meter.expect(plan.weight());
    carry(source, plan, folder, land, meter)
}

/// Moves something to exactly this path, on any disk. Never replaces anything.
pub fn move_exactly(from: &Path, to: &Path) -> std::result::Result<(), String> {
    let folder = to.parent().ok_or("That folder no longer exists.")?;
    let result = check_inside(from, folder, "moved").and_then(|()| match put(from, to) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if exists(to) {
                return Err(cant_move(from, &io::Error::from_raw_os_error(libc::EEXIST)));
            }
            let land = |now: &Path| put(now, to).map(|()| to.to_path_buf());
            carry_to(from, folder, &land, &mut Meter::new()).map(|_| ())
        }
        other => other.map_err(|e| cant_move(from, &e)),
    });
    result.map_err(|why| match why {
        Failure::Stopped => "Stopped.".into(),
        Failure::Problem(text) | Failure::Full(text) => text,
    })
}

fn recycle(sources: &[&PathBuf], landed: &mut Vec<(PathBuf, PathBuf)>, meter: &mut Meter) -> std::result::Result<bool, String> {
    let mut trouble = Trouble::default();
    let bins = trash::Bins::find();
    for source in sources {
        let result = meter.add(0).and_then(|()| check_removable(source, &bins.mounts)).and_then(|()| bins.put(source, meter));
        match result {
            Ok(data) => landed.push((source.to_path_buf(), data)),
            Err(why) => {
                if trouble.note(why) {
                    break;
                }
            }
        }
    }
    trouble.result()
}

/// Deletes for good. What can't be deleted doesn't keep the rest from going.
fn delete(sources: &[&PathBuf], meter: &Meter) -> std::result::Result<bool, String> {
    let mut trouble = Trouble::default();
    let mounts = disks::mounts();
    let mut sure = Vec::new();
    for source in sources {
        match check_removable(source, &mounts) {
            Ok(()) => sure.push(source),
            Err(why) => drop(trouble.note(why)),
        }
    }
    let result = (|| {
        for source in &sure {
            count(source, meter)?;
        }
        for source in &sure {
            remove(source, &mut trouble.texts, meter)?;
        }
        Ok(())
    })();
    if let Err(why) = result {
        trouble.note(why);
    }
    trouble.result()
}

fn count(path: &Path, meter: &Meter) -> Result<()> {
    meter.add(0)?;
    meter.expect(1);
    if path.symlink_metadata().is_ok_and(|i| i.is_dir()) {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            count(&entry.path(), meter)?;
        }
    }
    Ok(())
}

/// Whether it is gone. Failures are written down once, where they happen.
fn remove(path: &Path, failed: &mut Vec<String>, meter: &Meter) -> Result<bool> {
    meter.add(0)?;
    let inside = path.symlink_metadata().and_then(|info| match info.is_dir() {
        true => fs::read_dir(path)?.collect::<io::Result<Vec<_>>>().map(Some),
        // Links go themselves, not what they lead to.
        false => fs::remove_file(path).map(|()| None),
    });
    let mut empty = true;
    let result = match inside {
        Ok(Some(entries)) => {
            for entry in entries {
                empty &= remove(&entry.path(), failed, meter)?;
            }
            if empty { fs::remove_dir(path) } else { Ok(()) }
        }
        other => other.map(|_| ()),
    };
    meter.add(1)?;
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            failed.push(format!("Couldn't delete \u{201C}{}\u{201D}: {}.", name_of(path), plain(&e)));
            Ok(false)
        }
        _ => Ok(empty),
    }
}

#[cfg(test)]
static SKIP_SPACE_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
pub fn tests_skip_space_check(skip: bool) {
    SKIP_SPACE_CHECK.store(skip, Relaxed);
}
#[cfg(test)]
pub fn tests_put_slowly(from: &Path, to: &Path) -> io::Result<()> {
    put_slowly(from, to)
}
#[cfg(test)]
pub fn tests_removable(path: &Path) -> Result<()> {
    check_removable(path, &disks::mounts())
}
