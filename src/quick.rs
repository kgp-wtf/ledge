//! Quick access: the folders used most, lately more than long ago.
//!
//! Kept in a small file next to the settings and never sent anywhere.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::settings::{self, escape, unescape};

const KEEP: usize = 40;
/// After this long, a visit counts half.
const HALF: f64 = 7.0 * 24.0 * 3600.0;

struct Visit {
    path: PathBuf,
    /// What the visits so far were worth at the time of the last one.
    score: f64,
    last: u64,
}

impl Visit {
    fn worth(&self, now: u64) -> f64 {
        self.score * 0.5f64.powf(now.saturating_sub(self.last) as f64 / HALF)
    }
}

static BUSY: Mutex<()> = Mutex::new(());

/// Counts a visit. Reads and writes the disk, as do all of these.
pub fn visit(path: &Path) -> Vec<PathBuf> {
    change(|list, now| add(list, path, now))
}

pub fn forget(path: &Path) -> Vec<PathBuf> {
    change(|list, _| list.retain(|v| v.path != path))
}

pub fn clear() {
    let _busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(f) = file() {
        let _ = std::fs::remove_file(f);
    }
}

/// Best first, without folders that are gone.
pub fn list() -> Vec<PathBuf> {
    ranked(load(), now())
}

fn change(f: impl FnOnce(&mut Vec<Visit>, u64)) -> Vec<PathBuf> {
    let _busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut list, now) = (load(), now());
    f(&mut list, now);
    if let Some(f) = file() {
        let _ = settings::replace(&f, &to_text(&list));
    }
    ranked(list, now)
}

fn add(list: &mut Vec<Visit>, path: &Path, now: u64) {
    match list.iter_mut().find(|v| v.path == path) {
        Some(v) => (v.score, v.last) = (v.worth(now) + 1.0, now),
        None => list.push(Visit { path: path.into(), score: 1.0, last: now }),
    }
    sort(list, now);
    if list.len() > KEEP {
        // The newest one stays, or it could never earn its place.
        let at = list.iter().rposition(|v| v.path != path).unwrap_or(0);
        list.remove(at);
    }
}

fn sort(list: &mut [Visit], now: u64) {
    list.sort_by(|a, b| b.worth(now).total_cmp(&a.worth(now)).then(b.last.cmp(&a.last)));
}

fn ranked(mut list: Vec<Visit>, now: u64) -> Vec<PathBuf> {
    sort(&mut list, now);
    let gone = |p: &Path| crate::shell::is_local(p) && !p.is_dir();
    list.into_iter().map(|v| v.path).filter(|p| !gone(p)).collect()
}

fn file() -> Option<PathBuf> {
    Some(settings::file()?.with_file_name("quick-access.txt"))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn load() -> Vec<Visit> {
    let text = file().and_then(|f| std::fs::read(f).ok()).unwrap_or_default();
    parse(&String::from_utf8_lossy(&text))
}

fn to_text(list: &[Visit]) -> String {
    list.iter().map(|v| format!("{} {:.4} {}\n", v.last, v.score, escape(v.path.as_os_str()))).collect()
}

fn parse(text: &str) -> Vec<Visit> {
    let line = |l: &str| {
        let mut parts = l.splitn(3, ' ');
        let (last, score) = (parts.next()?.parse().ok()?, parts.next()?.parse::<f64>().ok()?);
        let path = PathBuf::from(unescape(parts.next()?));
        (path.is_absolute() && score.is_finite() && score > 0.0).then_some(Visit { path, score, last })
    };
    text.lines().filter_map(line).take(KEEP).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[Visit]) -> Vec<&str> {
        list.iter().map(|v| v.path.to_str().unwrap()).collect()
    }

    #[test]
    fn often_and_lately_come_first() {
        let mut list = Vec::new();
        let day = 24 * 3600;
        for t in 0..4 {
            add(&mut list, Path::new(r"C:\old"), t);
        }
        add(&mut list, Path::new(r"C:\once"), day);
        assert_eq!(names(&list), [r"C:\old", r"C:\once"]);
        // Four visits a month ago are worth less than two now.
        add(&mut list, Path::new(r"C:\new"), 30 * day);
        add(&mut list, Path::new(r"C:\new"), 30 * day);
        assert_eq!(names(&list)[0], r"C:\new");
        for n in 0..100 {
            add(&mut list, &PathBuf::from(format!(r"C:\{n}")), 31 * day);
        }
        assert_eq!(list.len(), KEEP);
        assert!(names(&list).contains(&r"C:\99") && names(&list).contains(&r"C:\new"));
    }

    #[test]
    fn survives_a_round_trip_and_junk() {
        let mut list = Vec::new();
        add(&mut list, Path::new(if cfg!(windows) { "C:\\a b\\100% ü " } else { "/a b/100% ü " }), 5);
        let back = parse(&to_text(&list));
        assert_eq!((back[0].path.clone(), back[0].last, back[0].score), (list[0].path.clone(), 5, 1.0));
        assert!(parse("\n1\n1 2\nx 1 C:\\a\n1 NaN C:\\a\n1 -1 C:\\a\n1 1 relative\n").is_empty());
    }
}
