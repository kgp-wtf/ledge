//! Times and the way they are written, without Windows. Ticks are 100 ns since 1601.

use std::ffi::CStr;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const SECOND: i64 = 10_000_000;
/// 1970 in ticks.
const TO_1970: i64 = 116_444_736_000_000_000;

/// A date and time with the same fields as on Windows, so that shared code can use either.
#[allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SYSTEMTIME {
    pub wYear: u16,
    pub wMonth: u16,
    /// Counts from Sunday.
    pub wDayOfWeek: u16,
    pub wDay: u16,
    pub wHour: u16,
    pub wMinute: u16,
    pub wSecond: u16,
}

pub fn from_unix(seconds: i64, nanos: i64) -> u64 {
    seconds.saturating_mul(SECOND).saturating_add(nanos / 100 + TO_1970).max(0) as u64
}

pub fn from_system(time: SystemTime) -> u64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => from_unix(d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => from_unix(-(e.duration().as_secs() as i64), -(e.duration().subsec_nanos() as i64)),
    }
}

fn to_unix(ticks: u64) -> i64 {
    (ticks.min(i64::MAX as u64) as i64 - TO_1970).div_euclid(SECOND)
}

/// Days from 1970 to a date.
fn days(y: i64, m: i64, d: i64) -> i64 {
    // Years start in March here, so that leap days come last.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The ticks of a date and time, taken as it is.
pub fn ticks(t: &SYSTEMTIME) -> u64 {
    let day = days(t.wYear as i64, t.wMonth as i64, t.wDay as i64);
    from_unix(day * 86_400 + t.wHour as i64 * 3600 + t.wMinute as i64 * 60 + t.wSecond as i64, 0)
}

fn split(seconds: i64, how: unsafe extern "C" fn(*const libc::time_t, *mut libc::tm) -> *mut libc::tm) -> Option<SYSTEMTIME> {
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { how(&seconds, &mut t) }.is_null() {
        return None;
    }
    Some(SYSTEMTIME {
        wYear: u16::try_from(t.tm_year + 1900).ok()?,
        wMonth: t.tm_mon as u16 + 1,
        wDayOfWeek: t.tm_wday as u16,
        wDay: t.tm_mday as u16,
        wHour: t.tm_hour as u16,
        wMinute: t.tm_min as u16,
        wSecond: t.tm_sec.min(59) as u16,
    })
}

pub fn from_ticks(ticks: u64) -> SYSTEMTIME {
    split(to_unix(ticks), libc::gmtime_r).unwrap_or_default()
}

/// Ticks as the date and time of clocks here.
pub fn local(ticks: u64) -> Option<SYSTEMTIME> {
    split(to_unix(ticks), libc::localtime_r)
}

/// The other way round.
pub fn from_local(t: &SYSTEMTIME) -> Option<u64> {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (tm.tm_year, tm.tm_mon, tm.tm_mday) = (t.wYear as i32 - 1900, t.wMonth as i32 - 1, t.wDay as i32);
    (tm.tm_hour, tm.tm_min, tm.tm_sec) = (t.wHour as i32, t.wMinute as i32, t.wSecond as i32);
    tm.tm_isdst = -1; // find out whether it is summer time
    match unsafe { libc::mktime(&mut tm) } {
        -1 => None,
        seconds => Some(from_unix(seconds, 0)),
    }
}

pub fn now() -> SYSTEMTIME {
    local(from_system(SystemTime::now())).unwrap_or_default()
}

/// How the person's language writes times, from LC_TIME.
struct Style {
    /// Like "%d.%m.%Y".
    date: String,
    twelve: bool,
    /// The first day of the week, 0 for Monday.
    first: u32,
}

fn style() -> &'static Style {
    static STYLE: OnceLock<Style> = OnceLock::new();
    STYLE.get_or_init(|| unsafe {
        let plain = || Style { date: "%Y-%m-%d".into(), twelve: false, first: 0 };
        let locale = libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut());
        if locale.is_null() {
            return plain();
        }
        let text = |item| {
            let p = libc::nl_langinfo_l(item, locale);
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        let (date, time) = (text(libc::D_FMT), text(libc::T_FMT));
        // glibc's _NL_TIME_WEEK_1STDAY (a date, given as the pointer itself) and
        // _NL_TIME_FIRST_WEEKDAY (one byte, counted from that day).
        let start = libc::nl_langinfo_l(0x2_0066, locale) as usize as u32;
        let first = libc::nl_langinfo_l(0x2_0068, locale);
        let first = if first.is_null() { 1 } else { *first as u32 };
        let base = if start == 19_971_130 { 6 } else { 0 };
        libc::freelocale(locale);
        // The setting for "no language", whose dates would be American.
        if date == "%m/%d/%y" && time == "%H:%M:%S" {
            return plain();
        }
        Style { date: full_date(&date), twelve: time.contains(['p', 'r', 'I']), first: (base + first.clamp(1, 7) - 1) % 7 }
    })
}

/// Four digits for the year, and only parts that `write_date` knows.
fn full_date(format: &str) -> String {
    let format = format.replace("%-", "%").replace("%y", "%Y").replace("%F", "%Y-%m-%d").replace("%e", "%d").replace("%D", "%m/%d/%Y");
    let format = format.trim().replace(['\u{200E}', '\u{200F}'], "");
    let known = format.split('%').skip(1).all(|p| p.starts_with(['d', 'm', 'Y']));
    let whole = ["%d", "%m", "%Y"].iter().all(|p| format.contains(p));
    if known && whole { format } else { "%Y-%m-%d".into() }
}

fn write_date(format: &str, t: &SYSTEMTIME) -> String {
    format
        .replace("%Y", &format!("{:04}", t.wYear))
        .replace("%m", &format!("{:02}", t.wMonth))
        .replace("%d", &format!("{:02}", t.wDay))
}

fn write_time(twelve: bool, t: &SYSTEMTIME) -> String {
    match twelve {
        true => format!("{}:{:02} {}", (t.wHour + 11) % 12 + 1, t.wMinute, if t.wHour < 12 { "AM" } else { "PM" }),
        false => format!("{:02}:{:02}", t.wHour, t.wMinute),
    }
}

/// Date and time in the person's own format.
pub fn format(ticks: u64) -> String {
    let Some(t) = local(ticks) else { return String::new() };
    let style = style();
    format!("{} {}", write_date(&style.date, &t), write_time(style.twelve, &t))
}

/// The first day of the week, 0 for Monday.
pub fn first_day() -> u32 {
    style().first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_there_and_back() {
        for (y, m, d) in [(1601, 1, 1), (1969, 12, 31), (2000, 2, 29), (2026, 12, 25), (2100, 3, 1)] {
            let t = SYSTEMTIME { wYear: y, wMonth: m, wDay: d, wHour: 23, wMinute: 5, wSecond: 9, wDayOfWeek: 0 };
            let back = from_ticks(ticks(&t));
            assert_eq!((back.wYear, back.wMonth, back.wDay, back.wHour, back.wMinute, back.wSecond), (y, m, d, 23, 5, 9));
            let local = local(from_local(&t).unwrap()).unwrap();
            assert_eq!((local.wYear, local.wDay, local.wHour), (y, d, 23));
        }
        assert_eq!(from_ticks(ticks(&SYSTEMTIME { wYear: 2026, wMonth: 12, wDay: 25, ..Default::default() })).wDayOfWeek, 5);
        assert_eq!(from_system(UNIX_EPOCH), TO_1970 as u64);
        assert_eq!(from_ticks(TO_1970 as u64 - 1).wYear, 1969);
        println!("{} first day {}", format(from_system(SystemTime::now())), first_day());
    }

    #[test]
    fn formats() {
        let t = SYSTEMTIME { wYear: 2026, wMonth: 1, wDay: 5, wHour: 0, wMinute: 7, ..Default::default() };
        for (format, want) in [
            ("%m/%d/%Y", "01/05/2026"), ("%d/%m/%y", "05/01/2026"), ("%d.%m.%Y", "05.01.2026"), ("%Y年%m月%d日", "2026年01月05日"),
            ("%-d. %-m. %Y", "05. 01. 2026"), ("%F", "2026-01-05"), ("%OC%Oy", "2026-01-05"), ("%d %b %Y", "2026-01-05"), ("", "2026-01-05"),
        ] {
            assert_eq!(write_date(&full_date(format), &t), want, "{format}");
        }
        assert_eq!((write_time(true, &t), write_time(false, &t)), ("12:07 AM".into(), "00:07".into()));
        assert_eq!(write_time(true, &SYSTEMTIME { wHour: 12, ..t }), "12:07 PM");
    }
}
