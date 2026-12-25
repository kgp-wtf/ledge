//! File icons: what kind of file it is comes from the shared MIME database,
//! the picture from the icon theme. Both are read once and kept as small tables.
//! Without them, simple sheets of our own are drawn.

use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use super::{decode, extension, home_dir, open, read_svg, read_text, svg, Picture};

/// How often to look whether another theme was chosen or apps were installed.
const CHECK: Duration = Duration::from_secs(5);

/// The icon of a file or folder. `None` only if nothing is known about it.
pub fn icon(path: &Path, px: u32) -> Option<Picture> {
    let about = fs::metadata(path).ok();
    let known = Known::get();
    if about.as_ref().is_some_and(|a| a.is_dir()) {
        return known.folder(path, px);
    }
    if extension(path) == "desktop" {
        if let Some(found) = known.app(&entry(path, "Icon").unwrap_or_default(), px) {
            return Some(found);
        }
    }
    let mime = match known.mimes.by_name(path) {
        Some(mime) => mime.to_string(),
        None => sniff(path, about?.permissions().mode())?.to_string(),
    };
    let names = known.mimes.icons(&mime);
    let found = known.find(&names, Group::Files, px);
    // Better our own sheet than one that says "unknown".
    found.or_else(|| svg(&sheet(&mime), px))
}

/// A value from the main part of a .desktop file or the like.
fn entry(path: &Path, key: &str) -> Option<String> {
    ini(&read_text(path, 64 << 10)?, "Desktop Entry", key)
}

fn ini(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[') {
            inside = name.strip_suffix(']') == Some(section);
        } else if inside {
            if let Some((name, value)) = line.split_once('=') {
                if name.trim_end() == key {
                    return Some(value.trim().to_string()).filter(|v| !v.is_empty());
                }
            }
        }
    }
    None
}

/// Where data for all apps is, the person's own first.
fn data_dirs() -> Vec<PathBuf> {
    let set = std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty());
    let all = set.unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home_dir("XDG_DATA_HOME", ".local/share")
        .into_iter()
        .chain(std::env::split_paths(&all).filter(|p| p.is_absolute()))
        .collect()
}

// ------------------------------------------------------------ what is known

struct Known {
    themes: Vec<Theme>,
    pixmaps: Vec<PathBuf>,
    mimes: Mimes,
    /// Files and folders that change when this must be read again.
    sources: Vec<(PathBuf, Option<SystemTime>)>,
}

fn changed(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

impl Known {
    fn get() -> Arc<Known> {
        static KNOWN: Mutex<Option<(Arc<Known>, Instant)>> = Mutex::new(None);
        let mut slot = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((known, checked)) = &mut *slot {
            if checked.elapsed() < CHECK || known.sources.iter().all(|(path, time)| changed(path) == *time) {
                if checked.elapsed() >= CHECK {
                    *checked = Instant::now();
                }
                return known.clone();
            }
        }
        let known = Arc::new(Known::read());
        *slot = Some((known.clone(), Instant::now()));
        known
    }

    fn read() -> Known {
        let data = data_dirs();
        let mut bases: Vec<PathBuf> = std::env::var_os("HOME").map(|h| Path::new(&h).join(".icons")).into_iter().collect();
        bases.extend(data.iter().map(|d| d.join("icons")));

        let (chosen, mut watched) = chosen_theme();
        // Any one of these is better than nothing, the closest first.
        let usual = if on_gnome() { ["Adwaita", "breeze"] } else { ["breeze", "Adwaita"] };
        let mut themes = Vec::new();
        let mut seen = vec!["hicolor".to_string()];
        for name in chosen.iter().map(String::as_str).chain(usual) {
            Theme::add(name, &bases, &mut themes, &mut seen);
        }
        // The place where apps put their own icons is always the last.
        seen.clear();
        Theme::add("hicolor", &bases, &mut themes, &mut seen);

        watched.extend(themes.iter().flat_map(|t| t.homes.iter().cloned()));
        watched.extend(bases);
        watched.extend(data.iter().map(|d| d.join("mime/globs2")));
        let sources = watched.into_iter().map(|path| (changed(&path), path)).map(|(time, path)| (path, time)).collect();
        let pixmaps = data.iter().map(|d| d.join("pixmaps")).filter(|p| p.is_dir()).collect();
        Known { themes, pixmaps, mimes: Mimes::read(&data), sources }
    }

    /// The first of the names that is there, looking for all of them in the
    /// chosen theme before going on to the next.
    fn find(&self, names: &[String], group: Group, px: u32) -> Option<Picture> {
        let all = self.themes.iter().flat_map(|theme| names.iter().map(move |name| (theme, name)));
        // Below 32 many themes only have thin grey outlines, hard to see on dark glass.
        let size = if matches!(group, Group::Files) { px.max(32) } else { px };
        all.filter_map(|(theme, name)| theme.find(name, group, size)).find_map(|file| draw(&file, px))
    }

    /// An icon as .desktop files name it.
    fn app(&self, name: &str, px: u32) -> Option<Picture> {
        if name.starts_with('/') {
            return draw(Path::new(name), px);
        }
        // Some add an ending, which they shouldn't.
        let short = [".png", ".svg", ".xpm"].iter().find_map(|end| name.strip_suffix(end)).unwrap_or(name);
        if short.is_empty() || short.contains('/') {
            return None;
        }
        let names = [short.to_string()];
        let found = self.find(&names, Group::Rest, px).or_else(|| self.find(&names, Group::Files, px));
        found.or_else(|| {
            let files = self.pixmaps.iter().flat_map(|dir| ["svg", "png"].map(|end| dir.join(format!("{short}.{end}"))));
            files.filter(|f| f.is_file()).find_map(|f| draw(&f, px))
        })
    }

    fn folder(&self, path: &Path, px: u32) -> Option<Picture> {
        let own = entry(&path.join(".directory"), "Icon").and_then(|name| self.app(&name, px));
        let names = [special(path).unwrap_or("folder"), "folder", "inode-directory"].map(String::from);
        own.or_else(|| self.find(&names, Group::Files, px)).or_else(|| svg(FOLDER, px))
    }
}

/// The name of the icon for the person's own folders.
fn special(path: &Path) -> Option<&'static str> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if path == home {
        return Some("user-home");
    }
    if path == Path::new("/") {
        return Some("drive-harddisk");
    }
    if Some(path) == home_dir("XDG_DATA_HOME", ".local/share").map(|d| d.join("Trash/files")).as_deref() {
        return Some("user-trash");
    }
    let list = read_text(&home_dir("XDG_CONFIG_HOME", ".config")?.join("user-dirs.dirs"), 64 << 10)?;
    let key = list.lines().filter_map(|l| l.trim().split_once('=')).find_map(|(key, value)| {
        let value = value.trim_matches('"');
        let place = match value.strip_prefix("$HOME/") {
            Some(rest) => home.join(rest.trim_end_matches('/')),
            None => PathBuf::from(value),
        };
        (place == path).then_some(key)
    })?;
    Some(match key {
        "XDG_DESKTOP_DIR" => "user-desktop",
        "XDG_DOWNLOAD_DIR" => "folder-download",
        "XDG_DOCUMENTS_DIR" => "folder-documents",
        "XDG_MUSIC_DIR" => "folder-music",
        "XDG_PICTURES_DIR" => "folder-pictures",
        "XDG_VIDEOS_DIR" => "folder-videos",
        "XDG_TEMPLATES_DIR" => "folder-templates",
        "XDG_PUBLICSHARE_DIR" => "folder-publicshare",
        _ => return None,
    })
}

fn on_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|d| d == "GNOME"))
}

/// The theme the person chose, and the files that say so.
fn chosen_theme() -> (Option<String>, Vec<PathBuf>) {
    let mut files = Vec::new();
    let mut found = None;
    let own = home_dir("XDG_CONFIG_HOME", ".config");
    if on_gnome() {
        // Kept in a database there, which only its own tool can read.
        let set = Command::new("gsettings").args(["get", "org.gnome.desktop.interface", "icon-theme"]).output();
        found = set.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('\'').to_string());
        found = found.filter(|name| !name.is_empty());
        files.extend(own.iter().map(|own| own.join("dconf/user")));
    }
    let mut look = |file: PathBuf, section, key| {
        if found.is_none() {
            found = read_text(&file, 1 << 20).and_then(|text| ini(&text, section, key));
        }
        files.push(file);
    };
    if let Some(own) = &own {
        look(own.join("kdeglobals"), "Icons", "Theme");
        look(own.join("kdedefaults/kdeglobals"), "Icons", "Theme");
    }
    let shared = std::env::var_os("XDG_CONFIG_DIRS").filter(|v| !v.is_empty()).unwrap_or_else(|| "/etc/xdg".into());
    for dir in std::env::split_paths(&shared) {
        look(dir.join("kdeglobals"), "Icons", "Theme");
    }
    for dir in own.into_iter().chain([PathBuf::from("/etc")]) {
        for version in ["gtk-4.0", "gtk-3.0"] {
            look(dir.join(version).join("settings.ini"), "Settings", "gtk-icon-theme-name");
        }
    }
    let found = found.map(|name| name.trim_matches('"').to_string());
    (found.filter(|name| !name.contains('/') && !name.starts_with('.')), files)
}

// ------------------------------------------------------------------ themes

#[derive(Clone, Copy, PartialEq)]
enum Group {
    /// Kinds of files, places and drives.
    Files,
    /// Apps and everything else, only read when an app is shown.
    Rest,
}

struct Theme {
    homes: Vec<PathBuf>,
    folders: Vec<Folder>,
    /// For each group: the folders each icon is in, as places in `folders`,
    /// doubled, plus one for PNG.
    icons: [OnceLock<HashMap<Box<str>, Vec<u16>>>; 2],
}

/// One folder with icons of one size.
struct Folder {
    /// Which of `homes`, and the place in it.
    home: u16,
    inner: Box<str>,
    group: Group,
    /// In pixels.
    size: u32,
    least: u32,
    most: u32,
    scale: u32,
}

impl Theme {
    /// Adds the theme, then the ones it builds on.
    fn add(name: &str, bases: &[PathBuf], themes: &mut Vec<Theme>, seen: &mut Vec<String>) {
        if seen.iter().any(|s| s == name) || seen.len() > 30 {
            return;
        }
        seen.push(name.to_string());
        let homes: Vec<PathBuf> = bases.iter().map(|b| b.join(name)).filter(|p| p.is_dir()).collect();
        let Some(index) = homes.iter().find_map(|h| read_text(&h.join("index.theme"), 1 << 20)) else { return };
        let folders = Theme::folders(&index, &homes);
        themes.push(Theme { homes, folders, icons: Default::default() });
        for parent in ini(&index, "Icon Theme", "Inherits").unwrap_or_default().split(',') {
            Theme::add(parent.trim(), bases, themes, seen);
        }
    }

    fn folders(index: &str, homes: &[PathBuf]) -> Vec<Folder> {
        let mut folders = Vec::new();
        for part in index.split("\n[").skip(1) {
            let Some((inner, values)) = part.split_once(']') else { continue };
            let get = |key: &str| {
                let mut all = values.lines().filter_map(|l| l.split_once('='));
                all.find(|(k, _)| k.trim() == key).map(|(_, v)| v.trim())
            };
            let number = |key: &str| get(key).and_then(|v| v.parse::<u32>().ok()).filter(|&n| n <= 4096);
            let Some(size) = number("Size").filter(|_| !inner.starts_with('/') && !inner.contains("..")) else { continue };
            let (least, most) = match get("Type") {
                Some("Fixed") => (size, size),
                Some("Scalable") => (number("MinSize").unwrap_or(size), number("MaxSize").unwrap_or(size)),
                _ => {
                    let more = number("Threshold").unwrap_or(2);
                    (size.saturating_sub(more), size + more)
                }
            };
            let group = match get("Context") {
                Some("MimeTypes" | "Places" | "Devices" | "FileSystems") => Group::Files,
                Some("Actions" | "Animations" | "Emotes" | "Status" | "International") => continue,
                _ => Group::Rest,
            };
            let scale = number("Scale").unwrap_or(1).clamp(1, 8);
            for home in 0..homes.len().min(100) {
                if folders.len() < 32_000 {
                    let (size, least, most) = (size * scale, least * scale, most * scale);
                    folders.push(Folder { home: home as u16, inner: inner.into(), group, size, least, most, scale });
                }
            }
        }
        folders
    }

    fn list(&self, group: Group) -> HashMap<Box<str>, Vec<u16>> {
        let mut icons: HashMap<Box<str>, Vec<u16>> = HashMap::new();
        for (i, folder) in self.folders.iter().enumerate().filter(|(_, f)| f.group == group) {
            let Ok(files) = fs::read_dir(self.homes[folder.home as usize].join(&*folder.inner)) else { continue };
            for file in files.flatten() {
                let name = file.file_name();
                let Some((name, end)) = name.to_str().and_then(|n| n.rsplit_once('.')) else { continue };
                let png = match end {
                    "svg" => 0,
                    "png" => 1,
                    _ => continue,
                };
                let place = i as u16 * 2 + png;
                match icons.get_mut(name) {
                    Some(places) => places.push(place),
                    None => {
                        icons.insert(name.into(), vec![place]);
                    }
                }
            }
        }
        icons.values_mut().for_each(|places| places.shrink_to_fit());
        icons.shrink_to_fit();
        icons
    }

    /// The file that fits a size best.
    fn find(&self, name: &str, group: Group, px: u32) -> Option<PathBuf> {
        let icons = self.icons[group as usize].get_or_init(|| self.list(group));
        let best = icons.get(name)?.iter().min_by_key(|&&place| {
            let f = &self.folders[place as usize / 2];
            // One that is a little too big looks better than one too small.
            let off = if px < f.least {
                f.least - px
            } else if px > f.most {
                100_000 + px - f.most
            } else {
                0
            };
            (off, f.scale, f.size.abs_diff(px), place)
        })?;
        let folder = &self.folders[*best as usize / 2];
        let end = if best % 2 == 1 { "png" } else { "svg" };
        Some(self.homes[folder.home as usize].join(&*folder.inner).join(format!("{name}.{end}")))
    }
}

fn draw(file: &Path, px: u32) -> Option<Picture> {
    match &*extension(file) {
        "svg" | "svgz" => svg(&read_svg(file)?, px),
        _ => decode(&mut BufReader::new(open(file)?), px),
    }
}

// -------------------------------------------------------------- MIME types

/// Which names belong to which type, and which icon a type has.
struct Mimes {
    types: Vec<Box<str>>,
    /// By ending, in lower case: the weight and the types.
    ends: HashMap<Box<str>, (u8, Vec<u16>)>,
    /// Whole names in lower case, and endings where the case matters.
    names: HashMap<Box<str>, u16>,
    exact: HashMap<Box<str>, u16>,
    patterns: Vec<(Box<str>, u16)>,
    /// Another name for the icon, the group's icon, and the more general type.
    icons: HashMap<Box<str>, Box<str>>,
    generic: HashMap<Box<str>, Box<str>>,
    parents: HashMap<Box<str>, Box<str>>,
}

/// For systems without the shared database.
const BASICS: &str = "\
text/plain:txt log ini conf cfg|text/markdown:md|text/csv:csv|text/html:html htm|text/css:css|\
application/xml:xml|application/json:json toml yaml yml|application/javascript:js ts mjs jsx tsx|\
text/x-python:py|text/rust:rs|text/x-csrc:c h cpp hpp cc go java cs kt swift lua rb php|\
application/x-shellscript:sh bash zsh fish|application/pdf:pdf|\
image/png:png|image/jpeg:jpg jpeg|image/gif:gif|image/webp:webp|image/svg+xml:svg|image/bmp:bmp tif tiff ico heic avif|\
audio/mpeg:mp3 flac ogg oga opus m4a wav wma aac aiff|video/mp4:mp4 mkv webm avi mov wmv m4v mpg mpeg|\
application/zip:zip 7z rar tar gz xz zst bz2 tgz iso deb rpm|application/x-executable:exe msi appimage|\
application/vnd.oasis.opendocument.text:odt doc docx rtf ods xls xlsx odp ppt pptx epub|\
font/ttf:ttf otf woff woff2|application/x-desktop:desktop|application/octet-stream:bin so o a dll";

impl Mimes {
    fn read(data: &[PathBuf]) -> Mimes {
        let mut m = Mimes {
            types: Vec::new(),
            ends: HashMap::new(),
            names: HashMap::new(),
            exact: HashMap::new(),
            patterns: Vec::new(),
            icons: HashMap::new(),
            generic: HashMap::new(),
            parents: HashMap::new(),
        };
        let mut known = HashMap::new();
        for dir in data.iter().map(|d| d.join("mime")) {
            for line in read_text(&dir.join("globs2"), 8 << 20).unwrap_or_default().lines() {
                let mut parts = line.splitn(4, ':');
                let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let Ok(weight) = weight.parse() else { continue };
                m.add(&mut known, weight, mime, glob, parts.next().is_some_and(|flags| flags.split(',').any(|f| f == "cs")));
            }
            let pairs = |file: &str, sign: char, into: &mut HashMap<Box<str>, Box<str>>| {
                for line in read_text(&dir.join(file), 4 << 20).unwrap_or_default().lines() {
                    if let Some((mime, value)) = line.split_once(sign) {
                        into.entry(mime.into()).or_insert_with(|| value.into());
                    }
                }
            };
            pairs("icons", ':', &mut m.icons);
            pairs("generic-icons", ':', &mut m.generic);
            pairs("subclasses", ' ', &mut m.parents);
        }
        if m.types.is_empty() {
            for (mime, ends) in BASICS.split('|').filter_map(|part| part.split_once(':')) {
                ends.split(' ').for_each(|end| m.add(&mut known, 50, mime, &format!("*.{end}"), false));
            }
        }
        m
    }

    fn add(&mut self, known: &mut HashMap<String, u16>, weight: u8, mime: &str, glob: &str, case: bool) {
        let id = match known.get(mime) {
            Some(id) => *id,
            None if self.types.len() < u16::MAX as usize => {
                self.types.push(mime.into());
                known.insert(mime.to_string(), self.types.len() as u16 - 1);
                self.types.len() as u16 - 1
            }
            None => return,
        };
        let wild = |text: &str| text.contains(['*', '?', '[']);
        match glob.strip_prefix("*.") {
            Some(end) if !wild(end) && case => {
                self.exact.entry(end.into()).or_insert(id);
            }
            Some(end) if !wild(end) => {
                let (best, types) = self.ends.entry(end.to_lowercase().into()).or_insert((weight, Vec::new()));
                if weight > *best {
                    (*best, *types) = (weight, Vec::new());
                }
                if weight == *best && !types.contains(&id) {
                    types.push(id);
                }
            }
            _ if !wild(glob) => {
                self.names.entry(glob.to_lowercase().into()).or_insert(id);
            }
            _ if glob != "__NOGLOBS__" => self.patterns.push((glob.into(), id)),
            _ => {}
        }
    }

    /// The type by the name alone, except where a name can mean two things.
    fn by_name(&self, path: &Path) -> Option<&str> {
        let name = path.file_name()?.to_string_lossy();
        let small = name.to_lowercase();
        let of = |id: &u16| &*self.types[*id as usize];
        if let Some(id) = self.names.get(&*small) {
            return Some(of(id));
        }
        // The longest ending first: "tar.gz" before "gz".
        for (at, _) in name.match_indices('.') {
            if let Some(id) = self.exact.get(&name[at + 1..]) {
                return Some(of(id));
            }
        }
        for (at, _) in small.match_indices('.') {
            let Some((_, ids)) = self.ends.get(&small[at + 1..]) else { continue };
            let [first, _, ..] = &ids[..] else { return ids.first().map(of) };
            // Such as .ts, a video or a program.
            let start = open(path).and_then(start_of).filter(|start| is_text(start));
            let text = start.is_some();
            // The database only has the translation files of that name.
            if small.ends_with(".ts") && start.is_some_and(|start| !start.trim_ascii_start().starts_with(b"<")) {
                return Some("application/javascript");
            }
            return Some(ids.iter().map(of).find(|mime| self.is_text(mime) == text).unwrap_or(of(first)));
        }
        self.patterns.iter().find(|(glob, _)| matches(glob.as_bytes(), name.as_bytes())).map(|(_, id)| of(id))
    }

    fn is_text(&self, mime: &str) -> bool {
        let mut mime = mime;
        for _ in 0..5 {
            if mime.starts_with("text/") {
                return true;
            }
            let Some(parent) = self.parents.get(mime) else { return false };
            mime = parent;
        }
        false
    }

    /// Names of icons for a type, the best first.
    fn icons(&self, mime: &str) -> Vec<String> {
        let mut names = Vec::new();
        let mut add = |name: String| {
            if !names.contains(&name) {
                names.push(name);
            }
        };
        let mut next = Some(mime);
        for _ in 0..5 {
            let Some(mime) = next.filter(|m| *m != "application/octet-stream") else { break };
            if let Some(icon) = self.icons.get(mime) {
                add(icon.to_string());
            }
            add(mime.replace('/', "-"));
            if let Some(icon) = self.generic.get(mime) {
                add(icon.to_string());
            }
            if let Some((media, _)) = mime.split_once('/').filter(|(media, _)| *media != "application") {
                add(format!("{media}-x-generic"));
            }
            next = self.parents.get(mime).map(|p| &**p);
        }
        names
    }
}

/// Shell patterns with *, ? and [a-z].
fn matches(glob: &[u8], name: &[u8]) -> bool {
    match glob {
        [] => name.is_empty(),
        [b'*'] => true,
        [b'*', rest @ ..] => (0..=name.len()).any(|i| matches(rest, &name[i..])),
        [b'?', rest @ ..] => !name.is_empty() && matches(rest, &name[1..]),
        [b'[', rest @ ..] => {
            let (Some(end), Some(c)) = (rest.iter().position(|&b| b == b']'), name.first()) else { return false };
            let set = &rest[..end];
            let range = set.windows(3).any(|w| w[1] == b'-' && (w[0]..=w[2]).contains(c));
            (range || set.contains(c)) && matches(&rest[end + 1..], &name[1..])
        }
        [c, rest @ ..] => name.first() == Some(c) && matches(rest, &name[1..]),
    }
}

fn start_of(file: fs::File) -> Option<Vec<u8>> {
    let mut start = Vec::new();
    file.take(512).read_to_end(&mut start).ok()?;
    Some(start)
}

fn is_text(start: &[u8]) -> bool {
    let plain = !start.iter().any(|&b| b < 32 && !matches!(b, b'\t' | b'\n' | 12 | b'\r' | 27));
    // The last letter may be cut in two.
    plain && std::str::from_utf8(start).map_or_else(|e| e.error_len().is_none(), |_| true)
}

/// The type of a file whose name says nothing, by its first bytes.
fn sniff(path: &Path, mode: u32) -> Option<&'static str> {
    let Some(file) = open(path) else { return Some("application/octet-stream") };
    let start = start_of(file)?;
    let has = |text: &[u8]| start.starts_with(text);
    Some(if has(b"\x7fELF") {
        "application/x-executable"
    } else if has(b"#!") {
        let line = start.split(|&b| b == b'\n').next().unwrap_or_default();
        let runs = |name: &str| line.windows(name.len()).any(|w| w == name.as_bytes());
        if runs("python") {
            "text/x-python"
        } else if runs("perl") {
            "application/x-perl"
        } else {
            "application/x-shellscript"
        }
    } else if has(b"%PDF") {
        "application/pdf"
    } else if has(b"\x89PNG") {
        "image/png"
    } else if has(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if has(b"PK\x03\x04") {
        "application/zip"
    } else if has(b"\x1f\x8b") {
        "application/gzip"
    } else if has(b"<?xml") {
        "application/xml"
    } else if is_text(&start) {
        "text/plain"
    } else if mode & 0o111 != 0 {
        "application/x-executable"
    } else {
        "application/octet-stream"
    })
}

// ------------------------------------------------------------- our own icons

const FOLDER: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
<path d="M6 16a5 5 0 0 1 5-5h12a5 5 0 0 1 4 2l3 4h23a5 5 0 0 1 5 5v26a5 5 0 0 1-5 5H11a5 5 0 0 1-5-5z" fill="#3f7fd0"/>
<path d="M6 25a4 4 0 0 1 4-4h44a4 4 0 0 1 4 4v23a5 5 0 0 1-5 5H11a5 5 0 0 1-5-5z" fill="#6aa5ee"/></svg>"##;

/// A sheet of paper with a sign for the kind of file.
fn sheet(mime: &str) -> String {
    let has = |words: &[&str]| words.iter().any(|w| mime.contains(w));
    let line = |color: &str, path: &str| {
        format!(r#"<path d="{path}" fill="none" stroke="{color}" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"/>"#)
    };
    let solid = |color: &str, path: &str| format!(r#"<path d="{path}" fill="{color}"/>"#);
    let sign = if mime.starts_with("image/") {
        solid("#2f9e75", "M20 47l8-12 5 6 4-5 7 11z") + &solid("#e8a33a", "M38 27a3.500 3.500 0 1 1 0 7 3.500 3.500 0 0 1 0-7z")
    } else if mime.starts_with("audio/") {
        line("#c2559d", "M28 44V29l13-3v15") + &solid("#c2559d", "M24.500 40a4 4 0 1 1 0 8 4 4 0 0 1 0-8zM37.500 37a4 4 0 1 1 0 8 4 4 0 0 1 0-8z")
    } else if mime.starts_with("video/") {
        solid("#7a63d2", "M26 28.500v17a1.500 1.500 0 0 0 2.300 1.300l13-8.500a1.500 1.500 0 0 0 0-2.600l-13-8.500a1.500 1.500 0 0 0-2.300 1.300z")
    } else if mime.starts_with("font/") {
        line("#5b6675", "M24 47l8-20 8 20M27 40h10")
    } else if has(&["zip", "compress", "tar", "7z", "rar", "archive", "package", "gzip", "zstd", "-xz", "cd-image"]) {
        line("#c98a2b", "M32 13v2M32 20v2M32 27v2") + &solid("#c98a2b", "M27 34h10v9a5 5 0 0 1-10 0z")
    } else if has(&["pdf"]) {
        solid("#d64a45", "M20 27h24v8H20z") + &line("#b9c0ca", "M21.500 41h21M21.500 47h14")
    } else if has(&["executable", "sharedlib", "x-desktop", "appimage"]) {
        line("#4d78c9", "M24 31l6 6-6 6M34 44h7")
    } else if has(&["script", "json", "xml", "html", "x-c", "python", "rust", "java", "perl", "ruby", "toml", "yaml", "css"]) {
        line("#3b8ea5", "M27 30l-6 7 6 7M37 30l6 7-6 7")
    } else if has(&["document", "word", "excel", "powerpoint", "rtf", "epub", "sheet", "presentation"]) {
        solid("#4d78c9", "M20 27h11v9H20z") + &line("#b9c0ca", "M36 28.500h6.500M36 34.500h6.500M21.500 41h21M21.500 47h14")
    } else if mime == "application/octet-stream" {
        String::new()
    } else {
        line("#b9c0ca", "M21.500 29h21M21.500 35h21M21.500 41h21M21.500 47h13")
    };
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
<path d="M17 5h21l14 14v36a4 4 0 0 1-4 4H16a4 4 0 0 1-4-4V9a4 4 0 0 1 4-4z" fill="#fbfcfd" stroke="#aeb6c1" stroke-width="1.500"/>
<path d="M38 5l14 14H41a3 3 0 0 1-3-3z" fill="#d9dee5" stroke="#aeb6c1" stroke-width="1.500" stroke-linejoin="round"/>{sign}</svg>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let is = |glob: &str, name: &str| matches(glob.as_bytes(), name.as_bytes());
        assert!(is("README*", "README.old") && is("*.anim[1-9j]", "a.anim7") && is("*.anim[1-9j]", "a.animj"));
        assert!(!is("*.anim[1-9j]", "a.anim0") && !is("a?", "a") && is("*,v", "x,v") && !is("[", "["));
    }

    #[test]
    fn types_by_name() {
        let mimes = Mimes::read(&[]);
        let of = |name: &str| mimes.by_name(Path::new(name)).unwrap_or("-").to_string();
        assert_eq!([of("/a/B.TXT"), of("/x.mp4"), of("/x"), of("/x.nope")], ["text/plain", "video/mp4", "-", "-"]);
        assert_eq!(mimes.icons("image/png"), ["image-png", "image-x-generic"]);
    }

    #[test]
    fn values() {
        let text = "[A]\nIcon=no\n[Desktop Entry]\nIcon[de]=nein\nIcon = yes \n[B]\nIcon=no";
        assert_eq!(ini(text, "Desktop Entry", "Icon").as_deref(), Some("yes"));
        assert_eq!(ini(text, "C", "Icon"), None);
    }

    #[test]
    fn our_own_icons_can_be_drawn() {
        for mime in ["image/x", "audio/x", "video/x", "font/x", "application/zip", "application/pdf", "text/plain",
            "application/x-executable", "application/json", "application/msword", "application/octet-stream"] {
            assert_eq!(svg(&sheet(mime), 32).unwrap().w, 32, "{mime}");
        }
        assert!(svg(FOLDER, 32).is_some());
    }
}
