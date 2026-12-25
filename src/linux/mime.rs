//! Kinds of files, from the list all Linux desktops share (shared-mime-info).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use super::data_dirs;

pub const FOLDER: &str = "inode/directory";

#[derive(Default)]
struct Table {
    /// Whole names such as "makefile", with how much each counts.
    names: HashMap<String, (u32, String)>,
    /// Endings such as "txt" and "tar.gz".
    endings: HashMap<String, (u32, String)>,
    /// Another name for a type, and its real one.
    aliases: HashMap<String, String>,
    /// What a type also is: a script is text as well.
    parents: HashMap<String, Vec<String>>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = Table::default();
        // The most important folder is read last and wins among equals.
        for dir in data_dirs().iter().rev() {
            let read = |name: &str| fs::read_to_string(dir.join("mime").join(name)).unwrap_or_default();
            table.add(&read("globs2"), &read("aliases"), &read("subclasses"));
        }
        if table.endings.is_empty() {
            // Not installed: enough to open the most common files.
            for line in BASIC.lines() {
                let mut words = line.split_whitespace();
                let kind = words.next().unwrap_or_default();
                table.endings.extend(words.map(|e| (e.to_string(), (50, kind.to_string()))));
            }
        }
        table
    })
}

const BASIC: &str = "text/plain txt log md ini conf cfg\ntext/html html htm\ntext/x-csrc c h\ntext/x-python py\n\
    application/json json\napplication/xml xml\napplication/pdf pdf\napplication/zip zip\napplication/x-tar tar\n\
    application/gzip gz\nimage/png png\nimage/jpeg jpg jpeg\nimage/gif gif\nimage/webp webp\nimage/bmp bmp\nimage/svg+xml svg\n\
    audio/mpeg mp3\naudio/flac flac\naudio/ogg ogg oga\naudio/mp4 m4a\naudio/x-wav wav\nvideo/mp4 mp4 m4v\nvideo/x-matroska mkv\n\
    video/webm webm\nvideo/quicktime mov\nvideo/x-msvideo avi";

impl Table {
    fn add(&mut self, globs: &str, aliases: &str, parents: &str) {
        for line in globs.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.split(':');
            let (Some(weight), Some(kind), Some(glob), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
                continue; // the few that mind upper case
            };
            let weight = weight.parse().unwrap_or(50);
            let (list, text) = match glob.strip_prefix("*.") {
                Some(ending) => (&mut self.endings, ending),
                None => (&mut self.names, glob),
            };
            if text.contains(['*', '?', '[']) {
                continue;
            }
            let entry = list.entry(text.to_lowercase()).or_default();
            if weight >= entry.0 {
                // The first of equals stays, as each list has the better one first.
                if weight > entry.0 || entry.1.is_empty() {
                    *entry = (weight, kind.into());
                }
            }
        }
        let pairs = |text: &str| -> Vec<(String, String)> {
            text.lines().filter_map(|l| l.split_once(' ')).map(|(a, b)| (a.into(), b.trim().into())).collect()
        };
        self.aliases.extend(pairs(aliases));
        for (kind, parent) in pairs(parents) {
            self.parents.entry(kind).or_default().push(parent);
        }
    }

    fn by_name(&self, name: &str) -> Option<&str> {
        let name = name.to_lowercase();
        if let Some((_, kind)) = self.names.get(&name) {
            return Some(kind);
        }
        // The longest ending counts.
        name.match_indices('.').find_map(|(dot, _)| self.endings.get(&name[dot + 1..])).map(|(_, kind)| kind.as_str())
    }
}

pub fn canonical(kind: &str) -> &str {
    table().aliases.get(kind).map_or(kind, String::as_str)
}

/// The type of a file, by its name or else by how it begins.
pub fn of(path: &Path) -> String {
    let Ok(info) = path.metadata() else { return "application/octet-stream".into() };
    if info.is_dir() {
        return FOLDER.into();
    }
    if !info.is_file() {
        return "inode/special".into();
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some(kind) = table().by_name(&name) {
        return kind.into();
    }
    let mut start = [0u8; 1024];
    let n = File::open(path).and_then(|mut f| f.read(&mut start)).unwrap_or(0);
    by_content(&start[..n]).into()
}

fn by_content(start: &[u8]) -> &'static str {
    const SIGNS: [(&[u8], &str); 12] = [
        (b"\x7fELF", "application/x-executable"), (b"%PDF-", "application/pdf"), (b"\x89PNG\r\n", "image/png"),
        (b"\xFF\xD8\xFF", "image/jpeg"), (b"GIF8", "image/gif"), (b"PK\x03\x04", "application/zip"), (b"\x1F\x8B", "application/gzip"),
        (b"#!", "application/x-shellscript"), (b"<?xml", "application/xml"), (b"OggS", "audio/ogg"), (b"fLaC", "audio/flac"),
        (b"ID3", "audio/mpeg"),
    ];
    if let Some((_, kind)) = SIGNS.iter().find(|(sign, _)| start.starts_with(sign)) {
        return kind;
    }
    // A letter may be cut in two at the end.
    let text = match std::str::from_utf8(start) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    };
    if text && !start.contains(&0) { "text/plain" } else { "application/octet-stream" }
}

/// A type and all that it also is, the closest first.
pub fn family(kind: &str) -> Vec<String> {
    let mut all = vec![canonical(kind).to_string()];
    let mut i = 0;
    while i < all.len() {
        let mut more = table().parents.get(&all[i]).cloned().unwrap_or_default();
        if all[i].starts_with("text/") {
            more.push("text/plain".into());
        }
        for kind in more {
            if !all.contains(&kind) && all.len() < 20 {
                all.push(kind);
            }
        }
        i += 1;
    }
    all
}

/// What a type is called, such as "PNG image".
fn comment(kind: &str) -> Option<String> {
    if kind.split('/').count() != 2 || kind.contains("..") {
        return None;
    }
    data_dirs().iter().find_map(|dir| {
        let text = fs::read_to_string(dir.join("mime").join(format!("{kind}.xml"))).ok()?;
        let (_, rest) = text.split_once("<comment>")?;
        let text = rest.split_once("</comment>")?.0.trim();
        let text = text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&");
        let mut letters = text.chars();
        letters.next().map(|first| first.to_uppercase().chain(letters).collect())
    })
}

/// What files with this extension are called, and whether it is a known one.
pub fn describe(ext: &str) -> (String, bool) {
    let known = table().endings.get(&ext.to_lowercase());
    let label = known.and_then(|(_, kind)| comment(kind)).unwrap_or_else(|| match ext {
        "" => "File".into(),
        _ => format!("{} file", ext.to_uppercase()),
    });
    (label, known.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_by_name_and_content() {
        let mut t = Table::default();
        t.add("80:text/a:*.x\n50:text/b:*.x\n50:text/c:*.x\n50:gz/tar:*.tar.gz\n50:gz/gz:*.gz\n50:make/file:makefile\n50:text/C:*.C:cs\n50:no/no:*.so.[0-9]*", "old/a text/a\n", "text/a app/b\n");
        assert_eq!(t.by_name("n.X"), Some("text/a"));
        assert_eq!((t.by_name("a.b.tar.gz"), t.by_name("a.gz"), t.by_name("Makefile")), (Some("gz/tar"), Some("gz/gz"), Some("make/file")));
        assert_eq!((t.by_name("a.C"), t.by_name("gz"), t.by_name("")), (None, None, None));
        assert_eq!(by_content(b"hello \xC3"), "text/plain");
        assert_eq!(by_content(b""), "text/plain");
        assert_eq!(by_content(b"a\0b"), "application/octet-stream");
        assert_eq!(by_content(b"\x7fELF\x02"), "application/x-executable");
    }

    #[test]
    fn types_here() {
        for ext in ["txt", "png", "jpg", "pdf", "zip", "gz", "mp3", "rs", "exe", "docx", "", "zz-not-a-type"] {
            println!("{ext}: {:?}", describe(ext));
        }
        assert!(describe("TXT").1 && !describe("zz-not-a-type").1 && describe("zz-x").0 == "ZZ-X file");
        assert_eq!(of(Path::new("/")), FOLDER);
        assert_eq!(of(Path::new("/dev/null")), "inode/special");
        assert!(family("application/x-shellscript").contains(&"text/plain".into()), "{:?}", family("application/x-shellscript"));
        assert!(comment("../../etc").is_none());
    }
}
