//! Makes and opens ZIP files.
//!
//! Nothing is ever replaced: results get a name that is free, and an action
//! that fails or is stopped takes away only what it made itself.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
#[cfg(windows)]
use windows_sys::Win32::System::Time::*;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::{model, shell, undo};

#[derive(Debug)]
pub struct Done {
    /// The new ZIP file or folder.
    pub path: PathBuf,
    /// Links that were left out (on Linux also pipes and devices).
    pub skipped: usize,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    Stopped,
    Problem(String),
}

type Result<T> = std::result::Result<T, Failure>;

fn problem(text: impl Into<String>) -> Failure {
    Failure::Problem(text.into())
}

/// Counts bytes, reports thousandths now and then, and notices a stop.
struct Meter<'a> {
    done: u64,
    total: u64,
    told: Instant,
    stop: &'a AtomicBool,
    tell: &'a dyn Fn(u32),
}

impl<'a> Meter<'a> {
    fn new(total: u64, stop: &'a AtomicBool, tell: &'a dyn Fn(u32)) -> Self {
        Meter { done: 0, total, told: Instant::now(), stop, tell }
    }

    fn add(&mut self, bytes: u64) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Failure::Stopped);
        }
        self.done += bytes;
        if self.told.elapsed() > Duration::from_millis(100) {
            self.told = Instant::now();
            (self.tell)((self.done as f64 / self.total.max(1) as f64 * 1000.0).min(1000.0) as u32);
        }
        Ok(())
    }

    /// Copies everything; `limit` is the most there may be.
    fn copy(&mut self, from: &mut impl Read, to: &mut impl Write, limit: u64, what: &str) -> Result<()> {
        let mut buffer = vec![0; 128 * 1024];
        let mut left = limit;
        loop {
            self.add(0)?;
            let n = match from.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof | io::ErrorKind::Other) => {
                    return Err(problem(format!("\u{201C}{what}\u{201D} is damaged.")));
                }
                Err(e) => return Err(problem(format!("Couldn't read \u{201C}{what}\u{201D}: {}", model::plain(&e)))),
            };
            left = match left.checked_sub(n as u64) {
                Some(left) => left,
                None => return Err(problem(format!("\u{201C}{what}\u{201D} is larger than it should be."))),
            };
            to.write_all(&buffer[..n]).map_err(|e| cant_write(what, &e))?;
            self.add(n as u64)?;
        }
    }
}

fn cant_write(what: &str, e: &io::Error) -> Failure {
    problem(format!("Couldn't write \u{201C}{what}\u{201D}: {}", model::plain(e)))
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// "a.txt", "a (2).txt", ... whichever isn't taken.
fn unused(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let (stem, end) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let more = (2..).map(|n| format!("{stem} ({n}){end}"));
    std::iter::once(name.to_string()).chain(more).find(|n| !taken(n)).unwrap()
}

fn on_disk(folder: &Path) -> impl Fn(&str) -> bool + '_ {
    |n| folder.join(n).symlink_metadata().is_ok()
}

// ---- making ----------------------------------------------------------------

struct Item {
    path: PathBuf,
    name: String,
    dir: bool,
    size: u64,
    modified: u64,
    #[cfg(target_os = "linux")]
    mode: u32,
}

/// Lists a file, or a folder with all in it. Links aren't followed: they could
/// lead anywhere, even back here.
fn gather(path: PathBuf, name: String, items: &mut Vec<Item>, skipped: &mut usize, meter: &mut Meter) -> Result<()> {
    meter.add(0)?;
    let cant = |e: io::Error| problem(format!("Couldn't read \u{201C}{}\u{201D}: {}", name_of(&path), model::plain(&e)));
    let info = path.symlink_metadata().map_err(cant)?;
    if info.is_symlink() || !(info.is_dir() || info.is_file()) {
        *skipped += 1;
        return Ok(());
    }
    let dir = info.is_dir();
    let size = if dir { 0 } else { info.len() };
    items.push(Item {
        path: path.clone(),
        name: name.clone(),
        dir,
        size,
        #[cfg(windows)]
        modified: info.last_write_time(),
        #[cfg(target_os = "linux")]
        modified: info.modified().map_or(0, model::filetime),
        #[cfg(target_os = "linux")]
        mode: std::os::unix::fs::PermissionsExt::mode(&info.permissions()) & 0o777,
    });
    if dir {
        for entry in fs::read_dir(&path).map_err(cant)? {
            let entry = entry.map_err(cant)?;
            let Some(child) = entry.file_name().to_str().map(|n| format!("{name}/{n}")) else {
                return Err(problem(format!("\u{201C}{}\u{201D} has a name that ZIP files can't hold.", name_of(&entry.path()))));
            };
            gather(entry.path(), child, items, skipped, meter)?;
        }
    }
    Ok(())
}

/// Already compressed, so trying again would only take time.
fn is_packed(name: &str) -> bool {
    const PACKED: &str = " zip 7z rar gz xz zst jpg jpeg png gif webp heic avif mp3 m4a aac ogg opus flac \
        mp4 m4v mkv webm mov avi docx xlsx pptx epub apk jar msix cab ";
    let end = name.rsplit_once('.').map_or("", |(_, e)| e).to_lowercase();
    !end.is_empty() && PACKED.contains(&format!(" {end} "))
}

/// Puts files and folders into a new ZIP file in `folder`.
pub fn compress(sources: &[PathBuf], folder: &Path, stop: &AtomicBool, tell: &dyn Fn(u32)) -> Result<Done> {
    let (mut items, mut skipped) = (Vec::new(), 0);
    let mut meter = Meter::new(0, stop, tell);
    let mut used = HashSet::new();
    for source in sources {
        let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
            return Err(problem("One of the names can't be put in a ZIP file."));
        };
        // Search results can have the same name in different folders.
        let name = unused(name, |n| used.contains(&n.to_lowercase()));
        used.insert(name.to_lowercase());
        gather(source.clone(), name, &mut items, &mut skipped, &mut meter)?;
    }
    if items.is_empty() {
        return Err(problem("There is nothing to compress: links are left out."));
    }
    let base = match sources {
        [one] if one.is_dir() => name_of(one),
        [one] => one.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
        _ if folder.file_name().is_some() => name_of(folder),
        _ => "Files".into(),
    };
    let base = format!("{base}.zip");
    // Only a finished file gets the real name.
    let part = folder.join(unused(&format!("{base}.part"), on_disk(folder)));
    let file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(|e| cant_write(&base, &e))?;
    meter.total = items.iter().map(|i| i.size).sum();
    let finished = write_zip(file, &items, &mut meter).and_then(|()| {
        let path = folder.join(unused(&base, on_disk(folder)));
        undo::put_back(&part, &path).map_err(|e| cant_write(&base, &e))?;
        Ok(Done { path, skipped })
    });
    if finished.is_err() {
        let _ = fs::remove_file(&part);
    }
    finished
}

fn write_zip(file: File, items: &[Item], meter: &mut Meter) -> Result<()> {
    let mut zip = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    for item in items {
        let shown = name_of(&item.path);
        let failed = |e: ZipError| cant_write(&shown, &io::Error::from(e));
        let method = if is_packed(&item.name) { CompressionMethod::Stored } else { CompressionMethod::Deflated };
        let mut options = SimpleFileOptions::default().compression_method(method).large_file(item.size > 0xF000_0000);
        if let Some(time) = to_zip_time(item.modified) {
            options = options.last_modified_time(time);
        }
        #[cfg(target_os = "linux")]
        {
            options = options.unix_permissions(item.mode);
        }
        if item.dir {
            zip.add_directory(item.name.as_str(), options).map_err(failed)?;
            continue;
        }
        let mut from = File::open(&item.path)
            .map_err(|e| problem(format!("Couldn't read \u{201C}{shown}\u{201D}: {}", model::plain(&e))))?;
        zip.start_file(item.name.as_str(), options).map_err(failed)?;
        meter.copy(&mut from, &mut zip, u64::MAX, &shown)?;
    }
    let mut out = zip.finish().map_err(|e| cant_write("the ZIP file", &e.into()))?;
    out.flush().map_err(|e| cant_write("the ZIP file", &e))
}

// ---- opening ---------------------------------------------------------------

/// The path an entry may have on Linux. `None` if it points outside.
#[cfg(target_os = "linux")]
fn safe_parts(name: &str, windows_made: bool) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for part in name.split(|c| c == '/' || (windows_made && c == '\\')) {
        match part {
            "" | "." => {}
            ".." => return None,
            _ => parts.push(part.chars().map(|c| if (c as u32) < 32 { '_' } else { c }).collect()),
        }
    }
    Some(parts)
}

/// The path an entry may have on Windows. `None` if it points outside.
#[cfg(windows)]
fn safe_parts(name: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return None,
            _ => {
                // A colon would write to a hidden stream or another drive.
                let bad = |c: char| (c as u32) < 32 || ":*?\"<>|".contains(c);
                let clean: String = part.chars().map(|c| if bad(c) { '_' } else { c }).collect();
                let clean = clean.trim_end_matches(['.', ' ']);
                parts.push(if model::check_name(clean).is_ok() { clean.into() } else { format!("_{clean}") });
            }
        }
    }
    Some(parts)
}

struct Entry {
    index: usize,
    parts: Vec<String>,
    dir: bool,
    size: u64,
}

/// Unpacks a ZIP file into a new folder beside it.
pub fn extract(zip: &Path, stop: &AtomicBool, tell: &dyn Fn(u32)) -> Result<Done> {
    let shown = name_of(zip);
    let failed = |e: ZipError| match e {
        ZipError::Io(e) if e.kind() != io::ErrorKind::UnexpectedEof => {
            problem(format!("Couldn't read \u{201C}{shown}\u{201D}: {}", model::plain(&e)))
        }
        ZipError::UnsupportedArchive(_) => {
            problem(if cfg!(windows) {
                "This ZIP file is packed in a way Ledge can't open. Try \u{201C}Show Windows menu\u{201D}."
            } else {
                "This ZIP file is packed in a way Ledge can't open. Try \u{201C}Open with\u{201D}."
            })
        }
        _ => problem(format!("\u{201C}{shown}\u{201D} is damaged or isn't a ZIP file.")),
    };
    let file = File::open(zip).map_err(|e| failed(e.into()))?;
    let mut archive = ZipArchive::new(BufReader::with_capacity(256 * 1024, file)).map_err(failed)?;
    let mut meter = Meter::new(0, stop, tell);
    let (mut entries, mut skipped) = (Vec::new(), 0);
    // Some old Windows programs write "a\b", which is a plain name here.
    #[cfg(target_os = "linux")]
    let windows_made = !archive.file_names().any(|n| n.contains('/'));
    for index in 0..archive.len() {
        meter.add(0)?;
        let e = archive.by_index_raw(index).map_err(failed)?;
        if e.encrypted() {
            return Err(problem("This ZIP file has a password, which Ledge can't open yet."));
        }
        if e.is_symlink() {
            skipped += 1;
            continue;
        }
        #[cfg(windows)]
        let parts = safe_parts(e.name());
        // Many programs don't say that their names are UTF-8.
        #[cfg(target_os = "linux")]
        let parts = safe_parts(std::str::from_utf8(e.name_raw()).unwrap_or(e.name()), windows_made);
        let Some(parts) = parts else {
            return Err(problem("This ZIP file tries to write outside its folder, so it wasn't extracted."));
        };
        if !parts.is_empty() {
            entries.push(Entry { index, parts, dir: e.is_dir(), size: e.size() });
        }
    }
    if entries.is_empty() {
        return Err(problem(format!("\u{201C}{shown}\u{201D} is empty.")));
    }
    meter.total = entries.iter().fold(0, |sum, e| sum.saturating_add(e.size));
    let folder = zip.parent().unwrap_or(zip);
    if shell::free_space(folder).is_some_and(|free| free < meter.total) {
        return Err(problem("There isn't enough free space to extract this."));
    }
    // Photos.zip with only a folder Photos in it shouldn't become Photos\Photos.
    let stem = zip.file_stem().unwrap_or_default().to_string_lossy().trim_end_matches(['.', ' ']).to_string();
    let stem = if stem.is_empty() { "Files".to_string() } else { stem };
    let inside = |e: &Entry| e.parts[0].to_lowercase() == stem.to_lowercase() && (e.dir || e.parts.len() > 1);
    if entries.iter().all(inside) {
        entries.iter_mut().for_each(|e| drop(e.parts.remove(0)));
    }

    let root = folder.join(model::unused_name(folder, &stem));
    let mut made = Made { files: Vec::new(), dirs: Vec::new(), known: HashSet::new() };
    made.dir(&root)?;
    // Windows warns about programs from the internet by this mark.
    #[cfg(windows)]
    let mark = fs::read(stream(zip)).ok();
    let mut work = || -> Result<()> {
        for e in &entries {
            let mut dir = root.clone();
            let (last, above) = match e.parts.split_last() {
                Some((last, above)) if !e.dir => (Some(last), above),
                _ => (None, &e.parts[..]),
            };
            for part in above {
                dir.push(part);
                made.dir(&dir)?;
            }
            let Some(name) = last else { continue };
            let mut from = archive.by_index(e.index).map_err(failed)?;
            // Names that differ only in case, or by what was cleaned up.
            let path = dir.join(unused(name, on_disk(&dir)));
            let mut to = OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| cant_write(name, &e))?;
            made.files.push(path.clone());
            meter.copy(&mut from, &mut to, e.size, name)?;
            #[cfg(windows)]
            if let Some(mark) = &mark {
                let _ = fs::write(stream(&path), mark);
            }
            #[cfg(target_os = "linux")]
            if let Some(mode) = from.unix_mode() {
                keep_mode(&to, mode);
            }
            if let Some(time) = from.last_modified().and_then(from_zip_time) {
                let _ = to.set_modified(time);
            }
        }
        Ok(())
    };
    let result = work();
    match result {
        Ok(()) => Ok(Done { path: root, skipped }),
        Err(why) => {
            made.undo();
            Err(why)
        }
    }
}

/// A program stays one, and a file that only its owner may read stays private.
/// Nobody gets more rights than new files give, and never those of the owner.
#[cfg(target_os = "linux")]
fn keep_mode(file: &File, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(info) = file.metadata() {
        let new = info.permissions().mode() & 0o666;
        let most = new | (new & 0o444) >> 2;
        let _ = file.set_permissions(PermissionsExt::from_mode(most & mode | 0o600));
    }
}

#[cfg(windows)]
fn stream(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(":Zone.Identifier");
    name.into()
}

/// What an extraction has made so far.
struct Made {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    known: HashSet<PathBuf>,
}

impl Made {
    fn dir(&mut self, path: &Path) -> Result<()> {
        if self.known.contains(path) {
            return Ok(());
        }
        match fs::create_dir(path) {
            Ok(()) => self.dirs.push(path.into()),
            // The same folder, spelled in another case.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(e) => return Err(cant_write(&name_of(path), &e)),
        }
        self.known.insert(path.into());
        Ok(())
    }

    fn undo(self) {
        for file in self.files {
            let _ = fs::remove_file(file);
        }
        // Only goes through for empty ones.
        for dir in self.dirs.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

// ---- times -----------------------------------------------------------------

/// ZIP files hold local time in steps of two seconds, from 1980 on.
#[cfg(target_os = "linux")]
fn to_zip_time(ticks: u64) -> Option<DateTime> {
    let t = model::clock::local(ticks)?;
    DateTime::from_date_and_time(t.wYear, t.wMonth as u8, t.wDay as u8, t.wHour as u8, t.wMinute as u8, t.wSecond as u8).ok()
}

#[cfg(target_os = "linux")]
fn from_zip_time(t: DateTime) -> Option<SystemTime> {
    use model::clock::{from_local, SYSTEMTIME};
    const TO_1970: u64 = 116_444_736_000_000_000;
    let ticks = from_local(&SYSTEMTIME {
        wYear: t.year(),
        wMonth: t.month() as u16,
        wDayOfWeek: 0,
        wDay: t.day() as u16,
        wHour: t.hour() as u16,
        wMinute: t.minute() as u16,
        wSecond: t.second() as u16,
    })?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(ticks.checked_sub(TO_1970)? * 100))
}

/// ZIP files hold local time in steps of two seconds, from 1980 on.
#[cfg(windows)]
fn to_zip_time(ticks: u64) -> Option<DateTime> {
    let f = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let (mut utc, mut t): (SYSTEMTIME, SYSTEMTIME) = (std::mem::zeroed(), std::mem::zeroed());
        if FileTimeToSystemTime(&f, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut t) == 0 {
            return None;
        }
        DateTime::from_date_and_time(t.wYear, t.wMonth as u8, t.wDay as u8, t.wHour as u8, t.wMinute as u8, t.wSecond as u8).ok()
    }
}

#[cfg(windows)]
fn from_zip_time(t: DateTime) -> Option<SystemTime> {
    const TO_1970: u64 = 116_444_736_000_000_000;
    unsafe {
        let mut local: SYSTEMTIME = std::mem::zeroed();
        (local.wYear, local.wMonth, local.wDay) = (t.year(), t.month() as u16, t.day() as u16);
        (local.wHour, local.wMinute, local.wSecond) = (t.hour() as u16, t.minute() as u16, t.second() as u16);
        let (mut utc, mut f) = (std::mem::zeroed(), FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 });
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 || SystemTimeToFileTime(&utc, &mut f) == 0 {
            return None;
        }
        let ticks = ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64).checked_sub(TO_1970)?;
        Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(ticks * 100))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ledge-zip-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn go() -> AtomicBool {
        AtomicBool::new(false)
    }
    fn names(d: &Path) -> Vec<String> {
        let mut all: Vec<_> = fs::read_dir(d).unwrap().map(|e| name_of(&e.unwrap().path())).collect();
        all.sort();
        all
    }
    /// A ZIP file with these entries, however odd.
    fn odd(path: &Path, entries: &[(&str, &str)]) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        for (name, text) in entries {
            zip.start_file(*name, SimpleFileOptions::default().compression_method(CompressionMethod::Stored)).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    fn why(result: Result<Done>) -> String {
        match result.unwrap_err() {
            Failure::Problem(text) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn there_and_back() {
        let d = temp("round");
        let photos = d.join("Photos");
        fs::create_dir_all(photos.join("empty")).unwrap();
        fs::create_dir_all(photos.join("día/深い")).unwrap();
        let big: Vec<u8> = (0..700_000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
        fs::write(photos.join("día/深い/big.bin"), &big).unwrap();
        fs::write(photos.join("a.jpg"), "not really").unwrap();
        fs::write(photos.join("none.txt"), "").unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        File::options().write(true).open(photos.join("a.jpg")).unwrap().set_modified(old).unwrap();

        let made = compress(&[photos.clone()], &d, &go(), &|_| ()).unwrap();
        assert_eq!((name_of(&made.path).as_str(), made.skipped), ("Photos.zip", 0));
        assert!(made.path.metadata().unwrap().len() < big.len() as u64 / 2);
        assert_eq!(name_of(&compress(&[photos.clone()], &d, &go(), &|_| ()).unwrap().path), "Photos (2).zip");

        // The first one is still there, so this gets a new name and no second level.
        let out = extract(&made.path, &go(), &|_| ()).unwrap().path;
        assert_eq!(name_of(&out), "Photos (2)");
        assert_eq!(names(&out), ["a.jpg", "día", "empty", "none.txt"]);
        assert!(fs::read(out.join("día/深い/big.bin")).unwrap() == big);
        assert_eq!(out.join("a.jpg").metadata().unwrap().modified().unwrap(), old);
        assert_eq!(names(&d), ["Photos", "Photos (2)", "Photos (2).zip", "Photos.zip"]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn several_files_and_same_names() {
        let d = temp("several");
        for n in ["x", "y"] {
            fs::create_dir(d.join(n)).unwrap();
            fs::write(d.join(n).join("a.txt"), n).unwrap();
        }
        let made = compress(&[d.join("x/a.txt"), d.join("y/a.txt")], &d, &go(), &|_| ()).unwrap();
        assert_eq!(name_of(&made.path), format!("{}.zip", name_of(&d)));
        let out = extract(&made.path, &go(), &|_| ()).unwrap().path;
        assert_eq!(fs::read_to_string(out.join("a.txt")).unwrap(), "x");
        assert_eq!(fs::read_to_string(out.join("a (2).txt")).unwrap(), "y");
        assert_eq!(name_of(&compress(&[d.join("x/a.txt")], &d, &go(), &|_| ()).unwrap().path), "a.zip");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_gets_out_of_the_folder() {
        let d = temp("unsafe");
        let zip = d.join("in/bad.zip");
        fs::create_dir(d.join("in")).unwrap();
        for name in ["../evil.txt", "ok/../../evil.txt", "..\\evil.txt", "a\\..\\..\\evil.txt"] {
            odd(&zip, &[("fine.txt", "1"), (name, "2")]);
            assert!(why(extract(&zip, &go(), &|_| ())).contains("outside"), "{name}");
            assert_eq!((names(&d), names(&d.join("in"))), (vec!["in".to_string()], vec!["bad.zip".to_string()]));
        }
        #[cfg(target_os = "linux")]
        {
            odd(&zip, &[("/abs.txt", "1"), ("a\\b:c", "2"), ("x/dot.", "3"), ("\u{1}", "4"), ("ü 😀", "5")]);
            let out = extract(&zip, &go(), &|_| ()).unwrap().path;
            assert_eq!(names(&out), ["_", "a\\b:c", "abs.txt", "x", "ü 😀"]);
            fs::remove_dir_all(&d).unwrap();
        }
        #[cfg(windows)]
        odd(&zip, &[("/abs.txt", "1"), ("C:\\win.txt", "2"), ("a.txt:hidden", "3"), ("NUL", "4"), ("Dot.", "5"), ("dot", "6"), ("q?/x", "7")]);
        #[cfg(windows)]
        let out = extract(&zip, &go(), &|_| ()).unwrap().path;
        #[cfg(windows)]
        assert_eq!(names(&out), ["C_", "Dot", "_NUL", "a.txt_hidden", "abs.txt", "dot (2)", "q_"]);
        #[cfg(windows)]
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keeps_programs_but_no_special_rights() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = temp("modes");
        let from = d.join("in");
        fs::create_dir(&from).unwrap();
        for (name, mode) in [("run", 0o4755), ("own", 0o600), ("text", 0o644), ("fixed", 0o444), ("all", 0o777)] {
            fs::write(from.join(name), name).unwrap();
            fs::set_permissions(from.join(name), PermissionsExt::from_mode(mode)).unwrap();
        }
        symlink("/etc/passwd", from.join("link")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(from.join("pipe")).status().unwrap().success());
        let made = compress(&[from], &d, &go(), &|_| ()).unwrap();
        assert_eq!(made.skipped, 2);
        let out = extract(&made.path, &go(), &|_| ()).unwrap().path;
        let mode = |n: &str| out.join(n).metadata().unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode("run"), mode("own"), mode("text"), mode("fixed"), mode("all")), (0o755, 0o600, 0o644, 0o644, 0o755));
        // A ZIP file with a link that leads out, and files "in" it.
        let bad = d.join("bad.zip");
        let mut zip = ZipWriter::new(File::create(&bad).unwrap());
        zip.add_symlink("out", "/tmp", SimpleFileOptions::default()).unwrap();
        zip.start_file("out/ledge-escaped", SimpleFileOptions::default().unix_permissions(0o6777)).unwrap();
        zip.finish().unwrap();
        let done = extract(&bad, &go(), &|_| ()).unwrap();
        assert_eq!((done.skipped, Path::new("/tmp/ledge-escaped").exists()), (1, false));
        assert!(done.path.join("out").symlink_metadata().unwrap().is_dir());
        assert_eq!(done.path.join("out/ledge-escaped").metadata().unwrap().permissions().mode() & 0o7000, 0);
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn keeps_the_mark_of_the_internet() {
        let d = temp("mark");
        odd(&d.join("a.zip"), &[("run.exe", "MZ")]);
        fs::write(stream(&d.join("a.zip")), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        let out = extract(&d.join("a.zip"), &go(), &|_| ()).unwrap().path;
        assert!(fs::read_to_string(stream(&out.join("run.exe"))).unwrap().contains("ZoneId=3"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn stopping_and_damage_leave_nothing() {
        let d = temp("stop");
        fs::create_dir(d.join("in")).unwrap();
        let noise: Vec<u8> = (0..3_000_000u64).map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8).collect();
        for n in 0..12 {
            fs::write(d.join(format!("in/{n}.bin")), &noise).unwrap();
        }
        let (stop, calls) = (go(), Cell::new(0));
        let halt = |_| {
            calls.set(calls.get() + 1);
            stop.store(true, Ordering::Relaxed);
        };
        assert_eq!(compress(&[d.join("in")], &d, &stop, &halt).unwrap_err(), Failure::Stopped);
        assert_eq!((calls.get(), names(&d)), (1, vec!["in".to_string()]));
        assert_eq!(compress(&[d.join("in")], &d, &stop, &|_| ()).unwrap_err(), Failure::Stopped);

        odd(&d.join("a.zip"), &[("one.txt", "fine"), ("sub/two.txt", "find me here")]);
        let mut bytes = fs::read(d.join("a.zip")).unwrap();
        let at = bytes.windows(7).position(|w| w == b"find me").unwrap();
        bytes[at] = b'F';
        fs::write(d.join("a.zip"), &bytes).unwrap();
        assert!(why(extract(&d.join("a.zip"), &go(), &|_| ())).contains("damaged"));
        fs::write(d.join("a.zip"), "hello").unwrap();
        assert!(why(extract(&d.join("a.zip"), &go(), &|_| ())).contains("isn't a ZIP"));
        assert_eq!(names(&d), ["a.zip", "in"]);
        assert!(compress(&[d.join("gone")], &d, &go(), &|_| ()).is_err());
        fs::remove_dir_all(&d).unwrap();
    }
}
