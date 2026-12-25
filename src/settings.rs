//! Remembers how the user likes the window: plain `key=value` lines.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::group::GroupBy;
use crate::model::{self, SortKey, COLUMNS};

const MAX_PINS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Theme {
    Auto,
    Dark,
    Light,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub show_extensions: bool,
    pub show_hidden: bool,
    pub zoom: u32,
    pub preview: bool,
    /// Whether the sidebar shows the way to the open folder.
    pub tree: bool,
    pub theme: Theme,
    /// Whether to look for a new version about once a day.
    pub updates: bool,
    pub sort: SortKey,
    pub descending: bool,
    /// The same for folders that show the details of songs.
    pub song_sort: Option<(SortKey, bool)>,
    /// Favorite folders, then favorite files.
    pub pins: Vec<PathBuf>,
    pub pin_files: Vec<PathBuf>,
    /// Folders grouped in another way than they would be by default.
    pub groups: Vec<(PathBuf, GroupBy)>,
    /// Folders shown as a grid; the others are lists.
    pub grids: Vec<PathBuf>,
    /// Folders with other columns than they would have by default.
    pub shown: Vec<(PathBuf, Vec<SortKey>)>,
    /// Whether the sidebar shows the folders used most.
    pub quick: bool,
    /// The most tabs in a window; 0 for no limit.
    pub max_tabs: usize,
    /// Widths, in the order of `COLUMNS`.
    pub columns: [f32; 8],
    /// x, y, width, height.
    pub window: Option<[i32; 4]>,
    pub maximized: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            show_extensions: false,
            show_hidden: false,
            zoom: 96,
            preview: false,
            tree: true,
            theme: Theme::Auto,
            updates: true,
            sort: SortKey::Name,
            descending: false,
            song_sort: None,
            pins: Vec::new(),
            pin_files: Vec::new(),
            groups: Vec::new(),
            grids: Vec::new(),
            shown: Vec::new(),
            quick: true,
            max_tabs: 8,
            columns: [44.0, 160.0, 130.0, 130.0, 66.0, 150.0, 160.0, 84.0],
            window: None,
            maximized: false,
        }
    }
}

const THEMES: [(&str, Theme); 3] =
    [("auto", Theme::Auto), ("dark", Theme::Dark), ("light", Theme::Light)];
const SORTS: [(&str, SortKey); 9] = [
    ("name", SortKey::Name),
    ("modified", SortKey::Modified),
    ("type", SortKey::Type),
    ("size", SortKey::Size),
    ("track", SortKey::Track),
    ("title", SortKey::Title),
    ("artist", SortKey::Artist),
    ("album", SortKey::Album),
    ("length", SortKey::Length),
];
const GROUPS: [(&str, GroupBy); 5] = [
    ("none", GroupBy::None),
    ("date", GroupBy::Date),
    ("type", GroupBy::Type),
    ("size", GroupBy::Size),
    ("name", GroupBy::Name),
];

pub fn file() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    #[cfg(windows)]
    let folder = || Some(var("LOCALAPPDATA")?.join("Ledge"));
    #[cfg(target_os = "linux")]
    let folder = || {
        let own = var("XDG_CONFIG_HOME").filter(|d| d.is_absolute());
        Some(own.or_else(|| Some(var("HOME")?.join(".config")))?.join("ledge"))
    };
    var("LEDGE_SETTINGS").or_else(|| Some(folder()?.join("settings.txt")))
}

impl Settings {
    /// Anything missing or unreadable keeps its default.
    pub fn load() -> Self {
        let Some(f) = file() else { return Self::default() };
        // Before it was called Ledge.
        let old = f.parent().and_then(Path::parent).map(|d| d.join("SwiftExplorer").join("settings.txt"));
        match old.filter(|_| !f.exists()) {
            Some(old) => Self::load_from(&old),
            None => Self::load_from(&f),
        }
    }

    /// Favorites, groups, columns and views stay as they are on disk: another window may have
    /// changed them.
    pub fn save(&self) {
        let mut s = self.clone();
        s.take_shared();
        s.save_all();
    }

    /// Picks up what all windows share. True if anything was different.
    pub fn take_shared(&mut self) -> bool {
        let disk = Self::load();
        let new = (disk.pins, disk.pin_files, disk.groups, disk.grids, disk.shown);
        let now = (&self.pins, &self.pin_files, &self.groups, &self.grids, &self.shown);
        let same = now == (&new.0, &new.1, &new.2, &new.3, &new.4);
        (self.pins, self.pin_files, self.groups, self.grids, self.shown) = new;
        !same
    }

    pub fn save_all(&self) {
        if let Some(f) = file() {
            let _ = replace(&f, &self.to_text());
        }
    }

    fn load_from(path: &Path) -> Self {
        let mut bytes = Vec::new();
        if let Ok(f) = std::fs::File::open(path) {
            let _ = f.take(1 << 20).read_to_end(&mut bytes);
        }
        Self::parse(&String::from_utf8_lossy(&bytes))
    }

    fn to_text(&self) -> String {
        fn name<T: PartialEq>(list: &[(&'static str, T)], value: T) -> &'static str {
            list.iter().find(|(_, v)| *v == value).map_or("", |(n, _)| *n)
        }
        // Older versions know only the last three.
        let list = |w: &[f32]| w.iter().map(f32::to_string).collect::<Vec<_>>().join(",");
        let (songs, plain) = self.columns.split_at(5);
        let mut out = format!(
            "show_extensions={}\nshow_hidden={}\nzoom={}\npreview={}\ntree={}\ntheme={}\nupdates={}\nquick={}\nmax_tabs={}\n\
             sort={}\ndescending={}\ncolumns={}\nsong_columns={}\nmaximized={}\n",
            self.show_extensions,
            self.show_hidden,
            self.zoom,
            self.preview,
            self.tree,
            name(&THEMES, self.theme),
            self.updates,
            self.quick,
            self.max_tabs,
            name(&SORTS, self.sort),
            self.descending,
            list(plain),
            list(songs),
            self.maximized,
        );
        if let Some((key, down)) = self.song_sort {
            out += &format!("song_sort={} {}\n", name(&SORTS, key), if down { "down" } else { "up" });
        }
        if let Some([x, y, w, h]) = self.window {
            out += &format!("window={x},{y},{w},{h}\n");
        }
        for pin in &self.pins {
            out += &format!("pin={}\n", escape(pin.as_os_str()));
        }
        for pin in &self.pin_files {
            out += &format!("pin_file={}\n", escape(pin.as_os_str()));
        }
        for path in &self.grids {
            out += &format!("grid_folder={}\n", escape(path.as_os_str()));
        }
        for (path, by) in &self.groups {
            out += &format!("group={} {}\n", name(&GROUPS, *by), escape(path.as_os_str()));
        }
        for (path, keys) in &self.shown {
            let keys: Vec<_> = keys.iter().map(|k| name(&SORTS, *k)).collect();
            let keys = if keys.is_empty() { "name".into() } else { keys.join(",") };
            out += &format!("show_columns={keys} {}\n", escape(path.as_os_str()));
        }
        out
    }

    fn parse(text: &str) -> Self {
        let mut s = Settings::default();
        for line in text.trim_start_matches('\u{FEFF}').lines() {
            let Some((key, raw)) = line.split_once('=') else { continue };
            let value = raw.trim();
            match key.trim() {
                "show_extensions" => set_flag(&mut s.show_extensions, value),
                "show_hidden" => set_flag(&mut s.show_hidden, value),
                "preview" => set_flag(&mut s.preview, value),
                "quick" => set_flag(&mut s.quick, value),
                "max_tabs" => {
                    if let Ok(v) = value.parse::<usize>() {
                        s.max_tabs = v.min(1000);
                    }
                }
                "updates" => set_flag(&mut s.updates, value),
                "tree" => set_flag(&mut s.tree, value),
                "descending" => set_flag(&mut s.descending, value),
                "maximized" => set_flag(&mut s.maximized, value),
                "zoom" => {
                    if let Ok(v) = value.parse::<u32>() {
                        s.zoom = v.clamp(64, 200);
                    }
                }
                "theme" => {
                    if let Some((_, v)) = THEMES.iter().find(|(n, _)| *n == value) {
                        s.theme = *v;
                    }
                }
                "sort" => {
                    if let Some((_, v)) = SORTS.iter().find(|(n, v)| *n == value && !v.of_songs()) {
                        s.sort = *v;
                    }
                }
                "columns" => set_widths(&mut s.columns[5..], value),
                "song_columns" => set_widths(&mut s.columns[..5], value),
                "song_sort" => {
                    let (key, way) = value.split_once(' ').unwrap_or((value, ""));
                    let key = SORTS.iter().find(|(n, _)| *n == key);
                    s.song_sort = key.map(|(_, v)| (*v, way == "down"));
                }
                "show_columns" => {
                    let Some((keys, path)) = raw.split_once(' ') else { continue };
                    let path = PathBuf::from(unescape(path));
                    let wanted: Vec<&str> = keys.split(',').collect();
                    let known = wanted.iter().all(|w| SORTS.iter().any(|(n, _)| n == w));
                    if known && path.is_absolute() && s.shown.len() < MAX_PINS {
                        let on = |c: &SortKey| SORTS.iter().any(|(n, k)| k == c && wanted.contains(n));
                        s.shown.push((path, COLUMNS.into_iter().filter(on).collect()));
                    }
                }
                "window" => {
                    // Windows reports about -32000 for a minimised window.
                    s.window = numbers::<i32, 4>(value).filter(|[x, y, w, h]| {
                        let position = -30_000..=100_000;
                        let size = 100..=100_000;
                        position.contains(x) && position.contains(y)
                            && size.contains(w) && size.contains(h)
                    });
                }
                "group" => {
                    let Some((by, path)) = raw.split_once(' ') else { continue };
                    let path = PathBuf::from(unescape(path));
                    let by = GROUPS.iter().find(|(n, _)| *n == by.trim());
                    if let Some((_, by)) = by.filter(|_| path.is_absolute() && s.groups.len() < MAX_PINS) {
                        s.groups.push((path, *by));
                    }
                }
                "pin" | "pin_file" | "grid_folder" => {
                    // Not trimmed: spaces can be part of a path.
                    let path = PathBuf::from(unescape(raw));
                    let list = match key.trim() {
                        "pin" => &mut s.pins,
                        "pin_file" => &mut s.pin_files,
                        _ => &mut s.grids,
                    };
                    if path.is_absolute() && !list.contains(&path) && list.len() < MAX_PINS {
                        list.push(path);
                    }
                }
                _ => {}
            }
        }
        s
    }
}

/// Writes a new file and swaps it in, so a crash can't leave half a file.
pub fn replace(path: &Path, text: &str) -> io::Result<()> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = path.as_os_str().to_owned();
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    temp.push(format!(".{}-{n}.tmp", std::process::id()));
    let result = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn set_flag(target: &mut bool, value: &str) {
    if let Ok(v) = value.parse() {
        *target = v;
    }
}

fn set_widths(target: &mut [f32], value: &str) {
    let list: Option<Vec<f32>> = value.split(',').map(|v| v.trim().parse().ok().filter(|w: &f32| w.is_finite())).collect();
    if let Some(list) = list.filter(|l| l.len() == target.len()) {
        for (t, w) in target.iter_mut().zip(list) {
            *t = w.clamp(40.0, 400.0);
        }
    }
}

fn numbers<T: std::str::FromStr, const N: usize>(value: &str) -> Option<[T; N]> {
    let list: Vec<T> = value.split(',').map(|v| v.trim().parse().ok()).collect::<Option<_>>()?;
    list.try_into().ok()
}

/// Readable text; `%`, control characters and broken surrogates become %XXXX.
pub fn escape(s: &OsStr) -> String {
    let mut out = String::new();
    for c in char::decode_utf16(model::units(s)) {
        match c {
            Ok(c) if c != '%' && !c.is_control() => out.push(c),
            Ok(c) => out += &format!("%{:04X}", c as u32),
            Err(e) => out += &format!("%{:04X}", e.unpaired_surrogate()),
        }
    }
    out
}

pub fn unescape(s: &str) -> OsString {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        let code = rest
            .strip_prefix('%')
            .and_then(|r| r.get(..4))
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u16::from_str_radix(h, 16).ok())
            .filter(|&u| u != 0);
        if let Some(code) = code {
            out.push(code);
            rest = &rest[5..];
        } else {
            out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            rest = &rest[c.len_utf8()..];
        }
    }
    model::os(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ledge-set-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The same paths, made whole ones on Linux.
    fn rooted(mut s: Settings) -> Settings {
        if cfg!(target_os = "linux") {
            let all = s.grids.iter_mut().chain(&mut s.pins).chain(&mut s.pin_files);
            let all = all.chain(s.groups.iter_mut().map(|g| &mut g.0)).chain(s.shown.iter_mut().map(|g| &mut g.0));
            all.for_each(|p| *p = Path::new("/").join(&p));
        }
        s
    }

    fn sample() -> Settings {
        let broken = model::os(&if cfg!(windows) { [0x43, 0x3A, 0x5C, 0xD83D, 0x78, 0xDE00] } else { [0x2F, 0x3A, 0x5C, 0xDCFF, 0x78, 0xDC80] });
        rooted(Settings {
            show_extensions: true,
            show_hidden: true,
            zoom: 128,
            preview: true,
            tree: false,
            theme: Theme::Light,
            updates: false,
            quick: false,
            max_tabs: 0,
            grids: vec![r"C:\Pictures 1%".into()],
            groups: vec![(r"D:\a b\100%".into(), GroupBy::Date), (r"C:\".into(), GroupBy::None)],
            pin_files: vec![r"D:\notes 100%.txt".into()],
            sort: SortKey::Size,
            descending: true,
            pins: vec![
                r"C:\".into(),
                r"D:\a=b\100% ünï 😀 #;".into(),
                r"C:\%0041\%zz%".into(),
                r"C:\ends with a space ".into(),
                r"\\server\share\x".into(),
                "C:\\odd\u{85}\u{2028}name".into(),
                broken.into(),
            ],
            columns: [40.0, 200.5, 60.0, 61.0, 62.0, 60.0, 123.45, 400.0],
            song_sort: Some((SortKey::Album, true)),
            shown: vec![(r"D:\a b\100%".into(), vec![SortKey::Artist, SortKey::Size]), (r"C:\".into(), vec![])],
            window: Some([-1200, 40, 900, 700]),
            maximized: true,
        })
    }

    /// The only test that touches the environment variable.
    #[test]
    fn round_trips_through_the_override() {
        let d = temp("env");
        let f = d.join("new folder").join("s.txt");
        std::env::set_var("LEDGE_SETTINGS", &f);
        assert_eq!(Settings::load(), Settings::default());
        sample().save_all();
        assert_eq!(Settings::load(), sample());
        // Another window's settings leave the favorites alone.
        Settings::default().save();
        let Settings { pins, pin_files, groups, grids, shown, .. } = sample();
        assert_eq!(Settings::load(), Settings { pins, pin_files, groups, grids, shown, ..Settings::default() });
        Settings::default().save_all(); // replaces the existing file
        assert_eq!(Settings::load(), Settings::default());
        assert_eq!(std::fs::read_dir(f.parent().unwrap()).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tolerates_junk() {
        for text in ["", "\0\0\0", "====", "zoom", "zoom=\nzoom=-5\nzoom=1e9", "theme=pink\nsort=",
            "columns=1,2\ncolumns=NaN,100,100\ncolumns=inf,1,1", "window=1,2,3\nwindow=a,b,c,d",
            "window=-32000,-32000,900,700", "window=0,0,0,0", "pin=\npin=relative\\x\npin=%", "group=\ngroup=date\ngroup=date x\ngroup=pink C:\\a", "tree=yes", "grid=true",
            "sort=artist\nsong_sort=nothing\nsong_sort=\nsong_columns=1,2,3\nshow_columns=pink C:\\a\nshow_columns=size a\nshow_columns=size"]
        {
            assert_eq!(Settings::parse(text), Settings::default(), "{text:?}");
        }
        let s = Settings::parse(
            "\u{FEFF}zoom = 5000 \r\nshow_hidden= true\r\njunk\r\ncolumns=1, 100 ,9999\r\npin=C:\\a\r\npin=C:\\a\r\n"
                .replace("C:", if cfg!(windows) { "C:" } else { "/C:" })
                .as_str(),
        );
        assert_eq!((s.zoom, s.show_hidden, &s.columns[5..]), (200, true, &[40.0, 100.0, 400.0][..]));
        assert_eq!(s.pins, [PathBuf::from(if cfg!(windows) { r"C:\a" } else { r"/C:\a" })]);
        assert_eq!(Settings::parse("zoom=1").zoom, 64);
    }

    #[test]
    fn survives_bad_files() {
        let d = temp("bad");
        let f = d.join("s.txt");
        std::fs::write(&f, b"\xFF\xFE\0\nshow_hidden=true\n\xC3").unwrap();
        assert!(Settings::load_from(&f).show_hidden);
        assert_eq!(Settings::load_from(&d), Settings::default()); // a folder
        assert!(replace(&d, "x").is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
