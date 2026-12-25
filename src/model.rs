//! Folder contents: reading, searching, sorting, filtering, formatting. No UI code.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{DirEntry, Metadata};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::songs::Song;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{
    GetDateFormatEx, GetTimeFormatEx, LCMapStringEx, DATE_SHORTDATE, LCMAP_SORTKEY,
    NORM_IGNORECASE, SORT_DIGITSASNUMBERS, TIME_NOSECONDS,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// Nul-terminated UTF-16, exactly as the file system reports it.
pub type Name = Arc<[u16]>;

pub struct Drive {
    pub label: String,
    pub total: u64,
    pub free: u64,
}

pub struct Entry {
    wide: Name,
    /// Where the last part starts; search results are relative paths.
    start: usize,
    sort_key: Box<[u8]>,
    pub size: u64,
    /// Last write time as a raw FILETIME value.
    pub modified: u64,
    /// The reparse bit is only set for real links, see `list`.
    pub attributes: u32,
    pub drive: Option<Box<Drive>>,
    /// For sound files, once it has been read.
    pub song: Option<Arc<Song>>,
}

impl Entry {
    /// `name` may be a relative path such as `sub\a.txt`.
    pub fn new(name: &OsStr, size: u64, modified: u64, attributes: u32) -> Self {
        let wide: Name = to_wide(name).into();
        let end = wide.len() - 1;
        // A trailing backslash belongs to the name: "C:\".
        let start = wide[..end.saturating_sub(1)]
            .iter()
            .rposition(|&c| c == b'\\' as u16)
            .map_or(0, |i| i + 1);
        let sort_key = sort_key(&wide[start..end]);
        Entry { wide, start, sort_key, size, modified, attributes, drive: None, song: None }
    }
    pub fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }
    pub fn is_hidden(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_HIDDEN != 0
    }
    /// A symbolic link or junction.
    #[cfg(test)]
    pub fn is_link(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    /// Reading the content would download it (or fetch it from slow storage).
    pub fn is_cloud_only(&self) -> bool {
        const AWAY: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_OFFLINE;
        self.attributes & AWAY != 0
    }
    pub fn wide(&self) -> &Name {
        &self.wide
    }
    /// The full name, including the relative folder in search results.
    pub fn name(&self) -> OsString {
        OsString::from_wide(&self.wide[..self.wide.len() - 1])
    }
    pub fn last(&self) -> &[u16] {
        &self.wide[self.start..self.wide.len() - 1]
    }
    pub fn file_name(&self) -> String {
        String::from_utf16_lossy(self.last())
    }
    /// The relative folder of a search result, or an empty string.
    pub fn folder_part(&self) -> String {
        String::from_utf16_lossy(&self.wide[..self.start.saturating_sub(1)])
    }
    /// Lower-case extension, or an empty string.
    pub fn extension(&self) -> String {
        if self.is_dir() {
            return String::new();
        }
        let last = self.last();
        match last.iter().rposition(|&c| c == b'.' as u16) {
            Some(dot) if dot > 0 => String::from_utf16_lossy(&last[dot + 1..]).to_lowercase(),
            _ => String::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SortKey {
    Name,
    Modified,
    Type,
    Size,
    Track,
    Title,
    Artist,
    Album,
    Length,
}

/// The columns after the name, from left to right.
pub const COLUMNS: [SortKey; 8] = [
    SortKey::Track, SortKey::Title, SortKey::Artist, SortKey::Album, SortKey::Length,
    SortKey::Modified, SortKey::Type, SortKey::Size,
];

impl SortKey {
    /// Whether this is about songs.
    pub fn of_songs(self) -> bool {
        COLUMNS[..5].contains(&self)
    }
    /// What its column is called.
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "Name",
            SortKey::Modified => "Modified",
            SortKey::Type => "Type",
            SortKey::Size => "Size",
            SortKey::Track => "#",
            SortKey::Title => "Title",
            SortKey::Artist => "Artist",
            SortKey::Album => "Album",
            SortKey::Length => "Length",
        }
    }
    /// Numbers line up on the right.
    pub fn is_number(self) -> bool {
        matches!(self, SortKey::Track | SortKey::Length | SortKey::Size)
    }
    /// Its place in `COLUMNS`; the name has none.
    pub fn column(self) -> Option<usize> {
        COLUMNS.iter().position(|c| *c == self)
    }
}

/// Lists a folder until `each` returns false. Cloud placeholders carry the
/// same attribute as links, so it is cleared for everything but real links.
fn list(path: &Path, mut each: impl FnMut(&DirEntry, &Metadata, u32) -> bool) -> io::Result<()> {
    for item in std::fs::read_dir(path)? {
        let Ok(item) = item else { continue };
        // On Windows this comes from the directory listing; no extra disk access.
        let Ok(meta) = item.metadata() else { continue };
        let mut attributes = meta.file_attributes();
        if !meta.file_type().is_symlink() {
            attributes &= !FILE_ATTRIBUTE_REPARSE_POINT;
        }
        if !each(&item, &meta, attributes) {
            break;
        }
    }
    Ok(())
}

pub fn read_folder(path: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    list(path, |item, meta, attributes| {
        out.push(Entry::new(
            &item.file_name(),
            meta.file_size(),
            meta.last_write_time(),
            attributes,
        ));
        true
    })?;
    Ok(out)
}

const MAX_HITS: usize = 10_000;

/// Finds files and folders below `root` whose name contains `text`, nearest
/// first. Never follows links, so it can't loop. Hits arrive in batches.
pub fn search(
    root: &Path,
    text: &str,
    hidden: bool,
    cancel: &AtomicBool,
    batch: &mut dyn FnMut(Vec<Entry>),
) {
    let filter = Filter::new(text);
    if filter.is_empty() {
        return;
    }
    let mut found = Vec::new();
    let mut total = 0;
    let mut sent = Instant::now();
    let mut queue = VecDeque::from([OsString::new()]);
    while let Some(folder) = queue.pop_front() {
        // Folders that can't be read are skipped.
        let _ = list(&root.join(&folder), |item, meta, attributes| {
            if cancel.load(Relaxed) {
                return false;
            }
            if hidden || attributes & FILE_ATTRIBUTE_HIDDEN == 0 {
                let last = item.file_name();
                let hit = filter.matches(&last.encode_wide().collect::<Vec<_>>());
                let descend = attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0;
                if hit || descend {
                    let mut name = folder.clone();
                    if !name.is_empty() {
                        name.push("\\");
                    }
                    name.push(&last);
                    if hit {
                        found.push(Entry::new(
                            &name,
                            meta.file_size(),
                            meta.last_write_time(),
                            attributes,
                        ));
                        total += 1;
                    }
                    if descend {
                        queue.push_back(name);
                    }
                }
            }
            if !found.is_empty() && sent.elapsed() >= Duration::from_millis(150) {
                batch(std::mem::take(&mut found));
                sent = Instant::now();
            }
            total < MAX_HITS
        });
        if cancel.load(Relaxed) {
            return;
        }
        if total >= MAX_HITS {
            break;
        }
    }
    if !found.is_empty() {
        batch(found);
    }
}

/// A byte string that orders names the way the user's language does, ignoring
/// case and treating digits as numbers ("file2" before "file10").
pub fn sort_key(name: &[u16]) -> Box<[u8]> {
    let flags = LCMAP_SORTKEY | NORM_IGNORECASE | SORT_DIGITSASNUMBERS;
    let map = |out: *mut u8, len: usize| unsafe {
        LCMapStringEx(
            std::ptr::null(), // the user's locale
            flags,
            name.as_ptr(),
            name.len() as i32,
            out as *mut u16,
            len as i32, // in bytes, for sort keys
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
        .max(0) as usize
    };
    if name.is_empty() {
        return Box::default();
    }
    let mut short = [0u8; 512];
    let len = map(short.as_mut_ptr(), short.len());
    if len > 0 {
        return short[..len].into();
    }
    // Too long for the buffer: ask for the size first.
    let mut key = vec![0u8; map(std::ptr::null_mut(), 0)];
    if !key.is_empty() {
        map(key.as_mut_ptr(), key.len());
    }
    key.into()
}

fn compare_names(a: &Entry, b: &Entry) -> Ordering {
    a.sort_key.cmp(&b.sort_key).then_with(|| a.wide.cmp(&b.wide))
}

/// Files without the detail come last, whichever direction the sort goes. Songs
/// of one artist stay in the order of their albums, and those in track order.
fn compare_songs(a: &Entry, b: &Entry, key: SortKey, descending: bool) -> Ordering {
    let by = |key: SortKey, down: bool| {
        let (a, b) = (a.song.as_deref(), b.song.as_deref());
        let number = |s: Option<&Song>| s.map_or(0, |s| if key == SortKey::Track { s.track } else { s.seconds });
        let at = match key {
            SortKey::Title => 0,
            SortKey::Artist => 1,
            _ => 2,
        };
        let (none, order) = if matches!(key, SortKey::Track | SortKey::Length) {
            let (a, b) = (number(a), number(b));
            ((a == 0).cmp(&(b == 0)), a.cmp(&b))
        } else {
            let (a, b) = (a.map_or(&[][..], |s| &s.keys[at]), b.map_or(&[][..], |s| &s.keys[at]));
            (a.is_empty().cmp(&b.is_empty()), a.cmp(&b))
        };
        none.then(if down { order.reverse() } else { order })
    };
    let first = by(key, descending);
    match key {
        SortKey::Artist => first.then_with(|| by(SortKey::Album, false)).then_with(|| by(SortKey::Track, false)),
        SortKey::Album => first.then_with(|| by(SortKey::Track, false)),
        _ => first,
    }
}

/// Folders always come first, whichever direction the sort goes.
pub fn sort(entries: &mut [Entry], key: SortKey, descending: bool) {
    let directed = |o: Ordering| if descending { o.reverse() } else { o };
    match key {
        SortKey::Type => {
            // Extensions are derived, so work them out once per entry.
            entries.sort_by(compare_names);
            entries.sort_by_cached_key(|e| (!e.is_dir(), e.extension()));
            if descending {
                let split = entries.partition_point(|e| e.is_dir());
                entries[split..].reverse();
            }
        }
        _ if key.of_songs() => entries.sort_by(|a, b| {
            b.is_dir().cmp(&a.is_dir()).then_with(|| compare_songs(a, b, key, descending)).then_with(|| compare_names(a, b))
        }),
        _ => entries.sort_by(|a, b| {
            b.is_dir().cmp(&a.is_dir()).then_with(|| {
                directed(match key {
                    SortKey::Modified => a.modified.cmp(&b.modified),
                    SortKey::Size => a.size.cmp(&b.size),
                    _ => Ordering::Equal,
                }
                .then_with(|| compare_names(a, b)))
            })
        }),
    }
}

/// Case-insensitive "contains".
struct Filter(Vec<char>);

/// Lower case without the special final sigma, so "ΟΣ" finds "οσα".
fn fold(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|c| if c == 'ς' { 'σ' } else { c })
}

impl Filter {
    fn new(text: &str) -> Self {
        Filter(text.trim().chars().flat_map(fold).collect())
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn matches(&self, name: &[u16]) -> bool {
        let text = &self.0;
        if text.is_empty() {
            return true;
        }
        if name.iter().all(|&c| c < 128) {
            // The usual case, without allocating.
            let same = |(a, b): (&u16, &char)| (*a as u8).to_ascii_lowercase() as u32 == *b as u32;
            return name.windows(text.len()).any(|w| w.iter().zip(text).all(same));
        }
        let name: Vec<char> = char::decode_utf16(name.iter().copied())
            .flat_map(|c| fold(c.unwrap_or(char::REPLACEMENT_CHARACTER)))
            .collect();
        name.windows(text.len()).any(|w| w == text)
    }
}

/// Indexes of the entries to show.
pub fn visible(entries: &[Entry], filter: &str, show_hidden: bool) -> Vec<usize> {
    let filter = Filter::new(filter);
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| (show_hidden || !e.is_hidden()) && filter.matches(e.last()))
        .map(|(i, _)| i)
        .collect()
}

/// The name to show: without the extension when that is known and not wanted.
pub fn display_name<'a>(
    file_name: &'a str,
    is_dir: bool,
    extension_known: bool,
    show_extensions: bool,
) -> &'a str {
    if is_dir || !extension_known || show_extensions {
        return file_name;
    }
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.trim().is_empty() && !ext.is_empty() => stem,
        _ => file_name,
    }
}

/// The full new name after editing `display_name(old, ..)`. A hidden extension
/// comes back exactly as it was. Empty if nothing was typed.
pub fn renamed(
    old: &str,
    typed: &str,
    is_dir: bool,
    extension_known: bool,
    show_extensions: bool,
) -> String {
    let shown = display_name(old, is_dir, extension_known, show_extensions);
    if typed == shown {
        return old.to_string();
    }
    let typed = typed.trim();
    if typed.is_empty() {
        return String::new(); // never just ".txt"
    }
    format!("{typed}{}", &old[shown.len()..])
}

/// The folders from just below `top` down to `path`, or None if it isn't inside.
pub fn below(path: &Path, top: &Path) -> Option<Vec<PathBuf>> {
    let lower = |p: &Path| -> Vec<String> {
        p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect()
    };
    let (all, start) = (lower(path), lower(top));
    if start.is_empty() || !all.starts_with(&start) {
        return None;
    }
    let mut rest: Vec<_> = path.ancestors().take(all.len() - start.len()).map(Path::to_path_buf).collect();
    rest.reverse();
    Some(rest)
}

/// A size without needless decimals, for tight places: 168 GB, 1.8 TB.
pub fn short_size(bytes: u64) -> String {
    let text = format_size(bytes);
    match text.split_once('.') {
        Some((whole, rest)) if whole.len() > 1 => format!("{whole} {}", &rest[2..]),
        _ => text,
    }
}

/// A size as people read it, such as 168.4 GB.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 would otherwise print as "1024.0".
    while value >= 1023.95 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Date and time in the user's own regional format.
pub fn format_time(filetime: u64) -> String {
    if filetime == 0 {
        return String::new();
    }
    unsafe {
        let ft = FILETIME {
            dwLowDateTime: filetime as u32,
            dwHighDateTime: (filetime >> 32) as u32,
        };
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return String::new();
        }
        let mut date = [0u16; 64];
        let mut time = [0u16; 64];
        GetDateFormatEx(
            std::ptr::null(),
            DATE_SHORTDATE,
            &local,
            std::ptr::null(),
            date.as_mut_ptr(),
            date.len() as i32,
            std::ptr::null(),
        );
        GetTimeFormatEx(
            std::ptr::null(),
            TIME_NOSECONDS,
            &local,
            std::ptr::null(),
            time.as_mut_ptr(),
            time.len() as i32,
        );
        format!("{} {}", from_wide(&date), from_wide(&time))
    }
}

/// Turns what was typed in the address bar into a full path.
/// The folder a program was started with. Windows passes a drive as "C:\", where
/// the backslash turns the closing quote into a part of the text.
pub fn start_folder(arg: &OsStr) -> Option<PathBuf> {
    let text = arg.to_string_lossy();
    match text.strip_suffix('"') {
        Some(cut) => resolve_input(cut, Path::new("")),
        None if text.ends_with(':') => resolve_input(&text, Path::new("")),
        None => std::path::absolute(arg).ok(),
    }
}

pub fn resolve_input(input: &str, current: &Path) -> Option<PathBuf> {
    let text = input.trim().trim_matches('"').trim();
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        // A bare "D:" means the drive's root here.
        return Some(PathBuf::from(format!("{text}\\")));
    }
    std::path::absolute(current.join(text)).ok()
}

/// An error in words, without the "(os error 5)" part.
pub fn plain(e: &std::io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error").next().unwrap_or(&text).trim_end_matches('.').to_string()
}

/// "New folder", "New folder (2)", ...
pub fn unused_name(folder: &Path, base: &str) -> String {
    let taken = |n: &str| std::fs::symlink_metadata(folder.join(n)).is_ok();
    if !taken(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base} ({n})")).find(|n| !taken(n)).unwrap()
}

/// Checks a new file name; returns why it can't be used.
pub fn check_name(name: &str) -> Result<(), &'static str> {
    // Windows drops dots and spaces at the end, so these would name nothing.
    if name.trim_end_matches(['.', ' ']).is_empty() {
        return Err("Please type a name.");
    }
    if name.chars().any(|c| (c as u32) < 32 || "\\/:*?\"<>|".contains(c)) {
        return Err("A name can't contain any of these characters:  \\ / : * ? \" < > |");
    }
    // Moving a file to a device name such as NUL could destroy it.
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let port = |p: &str| {
        stem.strip_prefix(p).is_some_and(|n| {
            let mut n = n.chars();
            matches!((n.next(), n.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
        })
    };
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || port("COM")
        || port("LPT")
    {
        return Err("Windows keeps this name for itself. Please choose another.");
    }
    Ok(())
}

pub fn to_wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_songs() {
        let song = |name: &str, track, artist: &str, album: &str| {
            let mut e = Entry::new(OsStr::new(name), 1, 0, 0);
            e.song = Some(Arc::new(Song::new(track, track * 60, String::new(), artist.into(), album.into())));
            e
        };
        let mut all = vec![
            song("a", 2, "Zoe", "Blue"), song("b", 0, "", ""), song("c", 10, "ann", "X"), song("d", 9, "Ann", "X"),
            song("e", 1, "Zoe", "Red"), Entry::new(OsStr::new("f"), 1, 0, 0), song("g", 1, "Zoe", "Blue"),
            Entry::new(OsStr::new("z"), 0, 0, FILE_ATTRIBUTE_DIRECTORY),
        ];
        let mut order = |key, down| {
            sort(&mut all, key, down);
            all.iter().map(Entry::file_name).collect::<String>()
        };
        assert_eq!(order(SortKey::Artist, false), "zdcgaebf");
        assert_eq!(order(SortKey::Artist, true), "zgaedcbf");
        assert_eq!(order(SortKey::Album, false), "zgaedcbf");
        assert_eq!(order(SortKey::Track, false), "zegadcbf");
        assert_eq!(order(SortKey::Length, true), "zcdaegbf");
        assert_eq!(order(SortKey::Title, true), "zabcdefg");
    }

    #[test]
    fn start_folders() {
        let f = |s: &str| start_folder(OsStr::new(s)).unwrap();
        assert_eq!(f("C:\""), Path::new(r"C:\"));
        assert_eq!(f("D:"), Path::new(r"D:\"));
        assert_eq!(f(r"C:\a b"), Path::new(r"C:\a b"));
        assert_eq!(f("\\\\srv\\share\\\""), Path::new(r"\\srv\share\"));
    }

    #[test]
    fn folders_below_a_place() {
        let list = |a: &str, b: &str| below(Path::new(a), Path::new(b));
        assert_eq!(list(r"C:\a\b", r"c:\"), Some(vec![r"C:\a".into(), r"C:\a\b".into()]));
        assert_eq!(list(r"C:\Users\Me\x", r"C:\users\me"), Some(vec![r"C:\Users\Me\x".into()]));
        assert_eq!(list(r"C:\a", r"C:\a"), Some(vec![]));
        assert_eq!(list(r"C:\ab", r"C:\a"), None);
        assert_eq!(list(r"C:\a", ""), None);
        assert_eq!(list("", r"C:\"), None);
    }

    #[test]
    fn short_sizes() {
        let gb = 1u64 << 30;
        assert_eq!(short_size(168 * gb + gb / 2), "168 GB");
        assert_eq!(short_size(gb * 1024 * 18 / 10), "1.8 TB");
        assert_eq!(short_size(500), "500 B");
    }

    fn file(name: &str, size: u64, modified: u64) -> Entry {
        Entry::new(name.as_ref(), size, modified, 0)
    }
    fn dir(name: &str) -> Entry {
        Entry::new(name.as_ref(), 0, 0, FILE_ATTRIBUTE_DIRECTORY)
    }
    fn names(e: &[Entry]) -> Vec<String> {
        e.iter().map(|e| e.name().into_string().unwrap()).collect()
    }

    #[test]
    fn sorts_naturally_with_folders_first() {
        let mut e = vec![file("file10", 1, 3), file("File2", 5, 1), dir("zeta")];
        sort(&mut e, SortKey::Name, false);
        assert_eq!(names(&e), ["zeta", "File2", "file10"]);
        sort(&mut e, SortKey::Name, true);
        assert_eq!(names(&e), ["zeta", "file10", "File2"]);
        sort(&mut e, SortKey::Size, false);
        assert_eq!(names(&e), ["zeta", "file10", "File2"]);
        sort(&mut e, SortKey::Modified, true);
        assert_eq!(names(&e), ["zeta", "file10", "File2"]);
    }

    #[test]
    fn sorts_by_type() {
        let mut e = vec![file("a.txt", 0, 0), file("b.PNG", 0, 0), file("c.png", 0, 0), dir("d")];
        sort(&mut e, SortKey::Type, false);
        assert_eq!(names(&e), ["d", "b.PNG", "c.png", "a.txt"]);
        sort(&mut e, SortKey::Type, true);
        assert_eq!(names(&e), ["d", "a.txt", "c.png", "b.PNG"]);
    }

    #[test]
    fn filters_and_hides() {
        let e = vec![
            file("Report.pdf", 0, 0),
            Entry::new("report.tmp".as_ref(), 0, 0, FILE_ATTRIBUTE_HIDDEN),
            file("photo.jpg", 0, 0),
        ];
        assert_eq!(visible(&e, "REPORT", false), [0]);
        assert_eq!(visible(&e, "report", true), [0, 1]);
        assert_eq!(visible(&e, "", false), [0, 2]);
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(format_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn resolves_typed_paths() {
        let cur = Path::new(r"C:\Users\me");
        let r = |s| resolve_input(s, cur);
        assert_eq!(r("D:").unwrap(), Path::new(r"D:\"));
        assert_eq!(r("..").unwrap(), Path::new(r"C:\Users"));
        assert_eq!(r("Docs").unwrap(), Path::new(r"C:\Users\me\Docs"));
        assert_eq!(r(" \"C:\\Program Files\" ").unwrap(), Path::new(r"C:\Program Files"));
        assert!(r("  ").is_none());
    }

    #[test]
    fn checks_names() {
        for good in ["notes.txt", ".gitignore", "console", "COM10", "com", "a.nul", "ünï 😀"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "..", "...", " . ", "NUL", "con.txt", "Com1", "lpt².x", "a/b", r"a\b", "a:b", "what?"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }


    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ledge-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reads_folder_and_finds_unused_name() {
        let d = temp("model");
        std::fs::create_dir_all(d.join("New folder")).unwrap();
        std::fs::write(d.join("ünï 😀.txt"), b"hello").unwrap();
        let mut e = read_folder(&d).unwrap();
        sort(&mut e, SortKey::Name, false);
        assert_eq!(names(&e), ["New folder", "ünï 😀.txt"]);
        assert_eq!(e[1].size, 5);
        assert!(!format_time(e[1].modified).is_empty());
        assert_eq!(unused_name(&d, "New folder"), "New folder (2)");
        std::fs::remove_dir_all(&d).unwrap();
        assert!(read_folder(&d).is_err());
    }

    #[test]
    fn splits_relative_names() {
        fn sendable<T: Send>(_: &T) {}
        let e = file(r"b\deep.er\Z a.TXT", 0, 0);
        sendable(&e);
        assert_eq!(e.name(), r"b\deep.er\Z a.TXT");
        assert_eq!((e.file_name(), e.folder_part()), ("Z a.TXT".into(), r"b\deep.er".into()));
        assert_eq!(e.extension(), "txt");
        assert_eq!(e.wide().last(), Some(&0));
        assert_eq!(file(r"b.c\noext", 0, 0).extension(), "");
        assert_eq!(file(".gitignore", 0, 0).extension(), "");
        assert_eq!(file("a.", 0, 0).extension(), "");
        assert_eq!(dir("x.txt").extension(), "");
        let drive = dir(r"C:\");
        assert_eq!((drive.file_name(), drive.folder_part()), (r"C:\".into(), String::new()));
        file("", 0, 0);

        let mut e = vec![file(r"a\z.txt", 0, 0), file(r"z\a.txt", 0, 0)];
        assert!(visible(&e, "z\\", true).is_empty());
        assert_eq!(visible(&e, "z", true), [0]);
        sort(&mut e, SortKey::Name, false);
        assert_eq!(names(&e), [r"z\a.txt", r"a\z.txt"]);
    }

    #[test]
    fn reads_attributes() {
        let with = |a| Entry::new("x".as_ref(), 0, 0, a);
        assert!(with(FILE_ATTRIBUTE_REPARSE_POINT).is_link() && !with(0).is_link());
        for a in [0x40_0000, 0x4_0000, 0x1000] {
            assert!(with(a).is_cloud_only());
        }
        assert!(!with(0x20).is_cloud_only());
    }

    #[test]
    fn filters_other_alphabets() {
        let e = vec![file("ÜBER 😀.txt", 0, 0), file("ΟΔΟΣ", 0, 0), file("uber", 0, 0)];
        assert_eq!(visible(&e, " über ", false), [0]);
        assert_eq!(visible(&e, "😀.T", false), [0]);
        assert_eq!(visible(&e, "οδος", false), [1]);
        assert_eq!(visible(&e, "ΟΣ", false), [1]);
        assert_eq!(visible(&e, "uberlong", false), []);
    }

    #[test]
    fn sorts_very_long_names() {
        let long = |c: char| "x".repeat(254) + &c.to_string();
        let mut e = vec![file(&long('b'), 0, 0), file(&long('a'), 0, 0)];
        sort(&mut e, SortKey::Name, false);
        assert_eq!(names(&e), [long('a'), long('b')]);
    }

    #[test]
    fn hides_extensions() {
        let d = |n| display_name(n, false, true, false);
        assert_eq!(d("a.b.TXT"), "a.b");
        assert_eq!(d(".gitignore"), ".gitignore");
        assert_eq!(d("plain"), "plain");
        assert_eq!(d("dot."), "dot.");
        assert_eq!(d(" .txt"), " .txt");
        assert_eq!(d(""), "");
        assert_eq!(d("ünï 😀.jpg"), "ünï 😀");
        assert_eq!(display_name("a.txt", true, true, false), "a.txt");
        assert_eq!(display_name("a.txt", false, false, false), "a.txt");
        assert_eq!(display_name("a.txt", false, true, true), "a.txt");
    }

    #[test]
    fn keeps_hidden_extension_when_renaming() {
        let r = |old, typed| renamed(old, typed, false, true, false);
        assert_eq!(r("Old.TxT", "New"), "New.TxT");
        assert_eq!(r("Old.TxT", "New.txt"), "New.txt.TxT"); // as Explorer does
        assert_eq!(r("a.tar.GZ", " b "), "b.GZ");
        assert_eq!(r("😀.jPg", "ü"), "ü.jPg");
        assert_eq!(r(" odd .txt", " odd "), " odd .txt"); // unchanged stays unchanged
        assert_eq!(r("a.txt", "  "), "");
        assert_eq!(r(".gitignore", ".gitattributes"), ".gitattributes");
        assert_eq!(renamed("a.txt", "b.md", false, true, true), "b.md");
        assert_eq!(renamed("a.xyz", "b.zyx", false, false, false), "b.zyx");
        assert_eq!(renamed("a.txt", "b", true, true, false), "b");
    }

    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(ok.status.success());
    }

    fn find(root: &Path, text: &str, hidden: bool) -> Vec<String> {
        let mut all = Vec::new();
        search(root, text, hidden, &AtomicBool::new(false), &mut |b| {
            assert!(!b.is_empty());
            all.extend(b);
        });
        names(&all)
    }

    #[test]
    fn searches_below_without_following_links() {
        let d = temp("search");
        std::fs::create_dir_all(d.join(r"a\b\Match ü")).unwrap();
        std::fs::create_dir_all(d.join("secret")).unwrap();
        for f in [r"a\b\match.txt", r"a\b\Match ü\x.log", r"MATCH.md", r"a\other", r"secret\match"] {
            std::fs::write(d.join(f), "1").unwrap();
        }
        junction(&d.join(r"a\match loop"), &d);
        let hide = std::process::Command::new("attrib").arg("+h").arg(d.join("secret")).status();
        assert!(hide.unwrap().success());

        let hits = find(&d, " match ", false);
        assert_eq!(hits[..2], ["MATCH.md", r"a\match loop"], "nearest first");
        assert_eq!(hits.len(), 4);
        assert!(hits.contains(&r"a\b\match.txt".into()) && hits.contains(&r"a\b\Match ü".into()));
        assert_eq!(find(&d, "match", true).len(), 5);
        assert_eq!(find(&d, "Ü", false), [r"a\b\Match ü"]);
        assert!(find(&d, "  ", true).is_empty());
        assert!(find(&d.join("missing"), "a", true).is_empty());
        let a = read_folder(&d.join("a")).unwrap();
        assert!(a.iter().all(|e| e.is_link() == (e.file_name() == "match loop") && !e.is_cloud_only()));

        std::fs::remove_dir(d.join(r"a\match loop")).unwrap(); // the link only
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cancelled_search_reports_nothing() {
        let d = temp("cancel");
        std::fs::write(d.join("x"), "").unwrap();
        search(&d, "x", true, &AtomicBool::new(true), &mut |_| panic!("cancelled"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Timings with 100,000 files: cargo test --release -- --ignored --nocapture
    #[test]
    #[ignore]
    fn big_folder() {
        let d = temp("big");
        for i in 0..100_000u32 {
            let ext = ["txt", "jpg", "pdf", "docx", "rs"][i as usize % 5];
            std::fs::write(d.join(format!("Some file number {}.{ext}", i.wrapping_mul(7919) % 100_000)), "")
                .unwrap();
        }
        let time = |what: &str, f: &mut dyn FnMut()| {
            let t = Instant::now();
            f();
            println!("{what}: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        };
        let mut e = Vec::new();
        time("first read", &mut || e = read_folder(&d).unwrap());
        time("second read", &mut || e = read_folder(&d).unwrap());
        assert_eq!(e.len(), 100_000);
        for key in [SortKey::Name, SortKey::Type, SortKey::Modified, SortKey::Size] {
            time(&format!("sort by {key:?}"), &mut || sort(&mut e, key, false));
            time(&format!("sort by {key:?}, descending"), &mut || sort(&mut e, key, true));
        }
        time("filter", &mut || assert_eq!(visible(&e, "NUMBER 9999", false).len(), 11));
        time("filter, no match", &mut || assert!(visible(&e, "ünmatched", false).is_empty()));
        let mut hits = 0;
        time("search, no match", &mut || search(&d, "nothing here", true, &AtomicBool::new(false), &mut |b| hits += b.len()));
        assert_eq!(hits, 0);
        time("search to the limit", &mut || search(&d, "file", true, &AtomicBool::new(false), &mut |b| hits += b.len()));
        assert_eq!(hits, MAX_HITS);

        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                while !cancel.load(Relaxed) {
                    search(&d, "nothing here", true, &cancel, &mut |_| {});
                }
            });
            std::thread::sleep(Duration::from_millis(30));
            let t = Instant::now();
            cancel.store(true, Relaxed);
            worker.join().unwrap();
            println!("cancel took {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
        });
        std::fs::remove_dir_all(&d).unwrap();
    }
}
