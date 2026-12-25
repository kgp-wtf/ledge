//! Sorting files into groups with a heading: by date, type, size or name.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

#[cfg(target_os = "linux")]
use crate::model::clock::{self, ticks, SYSTEMTIME};
#[cfg(all(test, target_os = "linux"))]
use crate::model::clock::from_ticks;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
#[cfg(windows)]
use windows_sys::Win32::Globalization::GetLocaleInfoEx;
#[cfg(windows)]
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
#[cfg(windows)]
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum GroupBy {
    None,
    Date,
    Type,
    Size,
    Name,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Group {
    pub label: String,
    /// Its rows on screen; empty while it is collapsed.
    pub rows: Range<usize>,
    pub total: usize,
}

/// Decides the order of groups, then their label.
pub type Key = (u32, String);

/// Puts `shown` in the order of its groups. The order inside each stays the
/// same, and files of `closed` groups are left out.
pub fn arrange(
    shown: Vec<usize>,
    mut key: impl FnMut(usize) -> Key,
    closed: &HashSet<String>,
) -> (Vec<usize>, Vec<Group>) {
    let mut found: BTreeMap<(u32, String, String), Vec<usize>> = BTreeMap::new();
    for i in shown {
        let (rank, label) = key(i);
        found.entry((rank, label.to_lowercase(), label)).or_default().push(i);
    }
    let (mut rows, mut groups) = (Vec::new(), Vec::new());
    for ((_, _, label), files) in found {
        let (first, total) = (rows.len(), files.len());
        if !closed.contains(&label) {
            rows.extend(files);
        }
        groups.push(Group { label, rows: first..rows.len(), total });
    }
    (rows, groups)
}

const DATES: [&str; 8] = [
    "Today", "Yesterday", "Earlier this week", "Last week",
    "Earlier this month", "Last month", "Earlier this year", "Older",
];

/// When each of `DATES` but the last begins, as FILETIME values.
pub struct Dates([u64; 7]);

impl Dates {
    #[cfg(target_os = "linux")]
    pub fn now() -> Self {
        // `ticks` takes local time as it is, and `from_local` finds the moment it stands for.
        let day = |t: u64| clock::from_local(&clock::from_ticks(t)).unwrap_or(t);
        Dates(starts(&clock::now(), clock::first_day()).map(day))
    }

    #[cfg(windows)]
    pub fn now() -> Self {
        unsafe {
            let mut today: SYSTEMTIME = std::mem::zeroed();
            GetLocalTime(&mut today);
            // LOCALE_IFIRSTDAYOFWEEK as a number: 0 is Monday.
            let mut first = 0u32;
            GetLocaleInfoEx(std::ptr::null(), 0x2000_100C, &mut first as *mut u32 as _, 2);
            Dates(starts(&today, first).map(|day| {
                let (local, mut utc) = (from_ticks(day), std::mem::zeroed());
                TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc);
                ticks(&utc)
            }))
        }
    }

    pub fn key(&self, modified: u64) -> Key {
        let at = self.0.iter().position(|&start| modified >= start).unwrap_or(7);
        (at as u32, DATES[at].into())
    }
}

/// Midnights in local time, newest first. `first` is the first day of the week, 0 for Monday.
fn starts(today: &SYSTEMTIME, first: u32) -> [u64; 7] {
    const DAY: u64 = 24 * 60 * 60 * 10_000_000;
    let day = |y: u16, m: u16, d: u16| {
        let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
        (t.wYear, t.wMonth, t.wDay) = (y, m, d);
        ticks(&t)
    };
    let (y, m) = (today.wYear, today.wMonth);
    let now = day(y, m, today.wDay);
    // SYSTEMTIME counts from Sunday.
    let week = now - ((today.wDayOfWeek as u32 + 13 - first.min(6)) % 7) as u64 * DAY;
    let last_month = if m == 1 { day(y - 1, 12, 1) } else { day(y, m - 1, 1) };
    [now, now - DAY, week, week - 7 * DAY, day(y, m, 1), last_month, day(y, 1, 1)]
}

#[cfg(windows)]
fn ticks(t: &SYSTEMTIME) -> u64 {
    let mut f = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    unsafe { SystemTimeToFileTime(t, &mut f) };
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

#[cfg(windows)]
fn from_ticks(t: u64) -> SYSTEMTIME {
    let f = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    unsafe {
        let mut out = std::mem::zeroed();
        FileTimeToSystemTime(&f, &mut out);
        out
    }
}

pub fn size_key(is_dir: bool, size: u64) -> Key {
    match size {
        _ if is_dir => (0, "Folders".into()),
        0x640_0000.. => (1, "Large (over 100 MB)".into()),
        0x10_0000.. => (2, "Medium (1 to 100 MB)".into()),
        _ => (3, "Small (under 1 MB)".into()),
    }
}

pub fn name_key(name: &str) -> Key {
    match name.chars().next() {
        Some(c) if c.is_alphabetic() => (2, c.to_uppercase().collect()),
        Some(c) if c.is_ascii_digit() => (1, "0 to 9".into()),
        _ => (0, "Symbols".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: u16, m: u16, d: u16) -> SYSTEMTIME {
        let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
        (t.wYear, t.wMonth, t.wDay) = (y, m, d);
        from_ticks(ticks(&t)) // fills in the day of the week
    }

    fn label(today: SYSTEMTIME, first: u32, file: SYSTEMTIME) -> String {
        Dates(starts(&today, first)).key(ticks(&file)).1
    }

    #[test]
    fn dates() {
        let thursday = date(2026, 12, 24);
        for (d, want) in [
            (date(2026, 12, 25), "Today"), // a wrong clock somewhere
            (date(2026, 12, 24), "Today"),
            (date(2026, 12, 23), "Yesterday"),
            (date(2026, 12, 21), "Earlier this week"),
            (date(2026, 12, 20), "Last week"),
            (date(2026, 12, 14), "Last week"),
            (date(2026, 12, 13), "Earlier this month"),
            (date(2026, 12, 1), "Earlier this month"),
            (date(2026, 11, 30), "Last month"),
            (date(2026, 10, 31), "Earlier this year"),
            (date(2025, 12, 31), "Older"),
            (date(1601, 1, 2), "Older"),
        ] {
            assert_eq!(label(thursday, 0, d), want, "{}-{}-{}", d.wYear, d.wMonth, d.wDay);
        }
        // Weeks that start on Sunday, and a new year.
        assert_eq!(label(thursday, 6, date(2026, 12, 20)), "Earlier this week");
        assert_eq!(label(date(2027, 1, 1), 0, date(2026, 12, 31)), "Yesterday");
        assert_eq!(label(date(2027, 1, 20), 0, date(2026, 12, 31)), "Last month");
        assert_eq!(label(date(2027, 1, 20), 0, date(2026, 11, 30)), "Older");
        // Sunday and Monday, the edges of a week.
        assert_eq!(label(date(2026, 12, 27), 0, date(2026, 12, 21)), "Earlier this week");
        assert_eq!(label(date(2026, 12, 21), 0, date(2026, 12, 19)), "Last week");
        let now = Dates::now().0;
        assert!(now[0] > now[1] && now[2] > now[3] && now[4] > now[5], "{now:?}");
    }

    #[test]
    fn sizes_and_names() {
        assert_eq!(size_key(true, 0).1, "Folders");
        assert_eq!((size_key(false, 1 << 20).0, size_key(false, (1 << 20) - 1).0, size_key(false, 100 << 20).0), (2, 3, 1));
        assert_eq!(name_key("éa").1, "É");
        assert_eq!((name_key("7z").0, name_key("_x").0, name_key("").0), (1, 0, 0));
    }

    #[test]
    fn arranges() {
        let names = ["b1", "a1", "B2", "c", "a2"];
        let key = |i: usize| name_key(names[i]);
        let (rows, groups) = arrange((0..5).collect(), key, &HashSet::new());
        assert_eq!(rows, [1, 4, 0, 2, 3]);
        assert_eq!(groups.iter().map(|g| g.rows.clone()).collect::<Vec<_>>(), [0..2, 2..4, 4..5]);
        let (rows, groups) = arrange((0..5).collect(), key, &HashSet::from(["B".to_string()]));
        assert_eq!(rows, [1, 4, 3]);
        assert_eq!((groups[1].rows.clone(), groups[1].total, groups[2].rows.clone()), (2..2, 2, 2..3));
        assert!(arrange(Vec::new(), key, &HashSet::new()).1.is_empty());
    }
}
