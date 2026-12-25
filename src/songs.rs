//! What Windows knows about songs: title, artist, album, track and length.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::System::Com::StructuredStorage::{PropVariantToStringAlloc, PropVariantToUInt64WithDefault};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreFromParsingName, GPS_BESTEFFORT, PROPERTYKEY};

use crate::com::shell_path;
use crate::model::{sort_key, Entry};

#[derive(Default, PartialEq, Debug)]
pub struct Song {
    /// 0 if unknown, like the length.
    pub track: u32,
    pub seconds: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Puts title, artist and album in the order of the user's language.
    pub keys: [Box<[u8]>; 3],
}

impl Song {
    pub fn new(track: u32, seconds: u32, title: String, artist: String, album: String) -> Self {
        let keys = [&title, &artist, &album].map(|s| sort_key(&s.encode_utf16().collect::<Vec<_>>()));
        Song { track, seconds, title, artist, album, keys }
    }

    /// Nothing to tell, or the file was busy or gone.
    pub fn is_blank(&self) -> bool {
        *self == Song::default()
    }

    /// 3:07 or 1:02:09.
    pub fn length(&self) -> String {
        let (h, m, s) = (self.seconds / 3600, self.seconds / 60 % 60, self.seconds % 60);
        match (h, self.seconds) {
            (_, 0) => String::new(),
            (0, _) => format!("{m}:{s:02}"),
            _ => format!("{h}:{m:02}:{s:02}"),
        }
    }
}

const KINDS: [&str; 14] = [
    "mp3", "m4a", "flac", "wav", "wma", "aac", "ogg", "oga", "opus", "aif", "aiff", "ape", "alac", "mka",
];

/// Whether this is a sound file, judged by its name.
pub fn is_song(e: &Entry) -> bool {
    if e.is_dir() {
        return false;
    }
    let name = e.last();
    let Some(dot) = name.iter().rposition(|&c| c == b'.' as u16).filter(|&d| d > 0) else { return false };
    let ext = &name[dot + 1..];
    let same = |kind: &str| {
        kind.len() == ext.len() && kind.bytes().zip(ext).all(|(a, &b)| b < 128 && a == (b as u8).to_ascii_lowercase())
    };
    KINDS.iter().any(|k| same(k))
}

/// Whether most of the files that can be seen here are songs.
pub fn mostly(entries: &[Entry]) -> bool {
    let (mut songs, mut files) = (0, 0);
    for e in entries.iter().filter(|e| !e.is_dir() && !e.is_hidden()) {
        files += 1;
        songs += is_song(e) as usize;
    }
    songs * 2 > files
}

/// A file with its time and size, which tell whether it has changed since.
pub type Stamp = (PathBuf, u64, u64);
pub type Found = (Stamp, Arc<Song>);

/// Reads many files, a few at a time, and hands them over in batches.
pub fn read_all(files: Vec<Stamp>, stop: &AtomicBool, batch: &(dyn Fn(Vec<Found>) + Sync)) {
    let next = AtomicUsize::new(0);
    // One list for all, so that the window isn't woken more often than needed.
    let ready = Mutex::new((Vec::new(), Instant::now()));
    std::thread::scope(|s| {
        for _ in 0..files.len().min(3) {
            s.spawn(|| unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                while let Some(file) = files.get(next.fetch_add(1, Relaxed)).filter(|_| !stop.load(Relaxed)) {
                    // Unreadable files count as known, so they aren't tried again and again.
                    let song = Arc::new(read(&file.0).unwrap_or_default());
                    let Ok(mut ready) = ready.lock() else { break };
                    ready.0.push((file.clone(), song));
                    if ready.1.elapsed() > Duration::from_millis(150) {
                        batch(std::mem::take(&mut ready.0));
                        ready.1 = Instant::now();
                    }
                }
                if com {
                    CoUninitialize();
                }
            });
        }
    });
    if let Ok((rest, _)) = ready.into_inner() {
        if !rest.is_empty() {
            batch(rest);
        }
    }
}

const MUSIC: GUID = GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6);
const TITLE: PROPERTYKEY = key(GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), 2);
const ARTIST: PROPERTYKEY = key(MUSIC, 2);
const ALBUM: PROPERTYKEY = key(MUSIC, 4);
const TRACK: PROPERTYKEY = key(MUSIC, 7);
const LENGTH: PROPERTYKEY = key(GUID::from_u128(0x64440490_4c8b_11d1_8b70_080036b11a03), 3);

const fn key(fmtid: GUID, pid: u32) -> PROPERTYKEY {
    PROPERTYKEY { fmtid, pid }
}

/// COM must be ready on this thread.
fn read(path: &Path) -> Option<Song> {
    if !path.is_absolute() {
        return None;
    }
    let wide = shell_path(path);
    unsafe {
        let store: IPropertyStore =
            SHGetPropertyStoreFromParsingName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>, GPS_BESTEFFORT).ok()?;
        let text = |key: &PROPERTYKEY| {
            let Ok(value) = store.GetValue(key) else { return String::new() };
            if value.is_empty() {
                return String::new();
            }
            let Ok(text) = PropVariantToStringAlloc(&value) else { return String::new() };
            let all = String::from_utf16_lossy(text.as_wide());
            CoTaskMemFree(Some(text.0 as _));
            // Files can hold anything; one line is enough here.
            let all: String = all.chars().take(300).map(|c| if c.is_control() { ' ' } else { c }).collect();
            all.trim().to_string()
        };
        let number = |key: &PROPERTYKEY| store.GetValue(key).map_or(0, |v| PropVariantToUInt64WithDefault(&v, 0));
        let seconds = number(&LENGTH) / 10_000_000; // from 100 ns, without the rest like Explorer
        Some(Song::new(
            number(&TRACK).min(99_999) as u32,
            seconds.min(u32::MAX as u64) as u32,
            text(&TITLE),
            text(&ARTIST),
            text(&ALBUM),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// About ten seconds of silence with the usual tags.
    fn mp3(tags: &[(&str, &str)]) -> Vec<u8> {
        let mut frames = Vec::new();
        for (id, text) in tags {
            let mut body = vec![1, 0xff, 0xfe];
            body.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            frames.extend(id.as_bytes());
            frames.extend((body.len() as u32).to_be_bytes());
            frames.extend([0, 0]);
            frames.extend(body);
        }
        let n = frames.len();
        let mut out = b"ID3\x03\x00\x00".to_vec();
        out.extend([21, 14, 7, 0].map(|s| (n >> s & 127) as u8));
        out.extend(frames);
        for _ in 0..383 {
            let mut frame = vec![0xff, 0xfb, 0x90, 0x64]; // 128 kbit/s, 44.1 kHz
            frame.resize(417, 0);
            out.extend(frame);
        }
        out
    }

    #[test]
    fn reads_what_windows_knows() {
        let dir = std::env::temp_dir().join(format!("ledge-songs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, data: &[u8]| {
            std::fs::write(dir.join(name), data).unwrap();
            (dir.join(name), 1, 2)
        };
        let tags = [("TIT2", "Schöne Grüße"), ("TPE1", "Ann 日本"), ("TALB", "First\nAlbum"), ("TRCK", "7/12")];
        let files = vec![file("a.mp3", &mp3(&tags)), file("plain.mp3", &mp3(&[])), file("broken.mp3", b"nope"), (dir.join("gone.mp3"), 0, 0)];
        let found = Mutex::new(Vec::new());
        read_all(files.clone(), &AtomicBool::new(false), &|b| found.lock().unwrap().extend(b));
        let found = found.into_inner().unwrap();
        assert_eq!(found.len(), 4);
        let song = |i: usize| &found.iter().find(|(f, _)| *f == files[i]).unwrap().1;
        let a = song(0);
        assert_eq!((a.track, &*a.title, &*a.artist, &*a.album), (7, "Schöne Grüße", "Ann 日本", "First Album"));
        assert!((9..=11).contains(&a.seconds), "{}", a.seconds);
        assert_eq!((song(1).track, &*song(1).title, &*song(1).artist), (0, "", ""));
        assert_eq!(**song(3), Song::default());
        // The files are free again.
        std::fs::remove_dir_all(&dir).unwrap();
        // Asked to stop: nothing is read.
        read_all(files, &AtomicBool::new(true), &|_| panic!());
    }

    #[test]
    fn knows_songs_by_name() {
        let e = |name: &str, attributes| Entry::new(OsStr::new(name), 1, 0, attributes);
        assert!(is_song(&e("a.MP3", 0)) && is_song(&e(r"sub.x\b.Flac", 0)));
        assert!(!is_song(&e("mp3", 0)) && !is_song(&e(".mp3", 0)) && !is_song(&e("a.mp33", 0)) && !is_song(&e("a.mp3", 16)));
        let list = |names: &[&str]| names.iter().map(|n| e(n, 0)).collect::<Vec<_>>();
        assert!(mostly(&list(&["a.mp3", "b.mp3", "cover.jpg"])));
        assert!(!mostly(&list(&["a.mp3", "cover.jpg"])) && !mostly(&[]) && !mostly(&[e("folder", 16)]));
        assert!(mostly(&[e("a.mp3", 0), e("desktop.ini", 2), e("folder", 16)]));
    }

    #[test]
    fn blank_or_not() {
        assert!(Song::default().is_blank() && Song::new(0, 0, String::new(), String::new(), String::new()).is_blank());
        assert!(!Song { seconds: 1, ..Song::default() }.is_blank());
    }

    #[test]
    fn lengths() {
        let at = |seconds| Song { seconds, ..Song::default() }.length();
        assert_eq!([at(0), at(7), at(187), at(3729)], ["", "0:07", "3:07", "1:02:09"]);
    }
}
