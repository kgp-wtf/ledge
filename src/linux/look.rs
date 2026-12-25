//! What the person has chosen for the whole desktop: dark or light, and motion.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{config_dirs, config_home, data_dirs, ini, text};

pub fn system_dark() -> bool {
    looks().dark
}

pub fn animations_on() -> bool {
    !looks().still
}

#[derive(Clone, Copy)]
struct Looks {
    dark: bool,
    still: bool,
}

/// Remembered for a moment, as everything is asked at the same time.
fn looks() -> Looks {
    static LAST: Mutex<Option<(Instant, Looks)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, looks)) = last.filter(|(t, _)| t.elapsed() < Duration::from_millis(500)) {
        return looks;
    }
    let is_kde = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|d| d == "KDE"));
    // KDE keeps it in a file, which is quicker to read.
    let kde = kde_dark();
    let still = kde_still();
    let (mut dark, mut slow) = (None, None);
    if !is_kde || kde.is_none() {
        (dark, slow) = portal();
    }
    let looks = Looks {
        dark: dark.or(kde).or_else(gtk_dark).unwrap_or(false),
        still: slow == Some(true) || still || gtk("gtk-enable-animations").is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false")),
    };
    *last = Some((Instant::now(), looks));
    looks
}

// ---- KDE and GTK files -----------------------------------------------------

/// A setting that all KDE apps share.
pub fn kde(group: &str, key: &str) -> Option<String> {
    let home = config_home();
    let files = [home.join("kdeglobals"), home.join("kdedefaults/kdeglobals")];
    let others = config_dirs().into_iter().skip(1).map(|d| d.join("kdeglobals"));
    files.into_iter().chain(others).find_map(|f| ini(&text(&f)?, group, key).map(String::from)).filter(|v| !v.is_empty())
}

fn kde_dark() -> Option<bool> {
    let dark = |color: &str| {
        let c: Vec<f32> = color.split(',').filter_map(|c| c.trim().parse().ok()).collect();
        (c.len() >= 3).then(|| c[0] * 0.299 + c[1] * 0.587 + c[2] * 0.114 < 128.0)
    };
    let (group, key) = ("Colors:Window", "BackgroundNormal");
    if let Some(color) = kde(group, key) {
        return dark(&color);
    }
    let scheme = kde("General", "ColorScheme").filter(|s| !s.contains('/'))?;
    let file = data_dirs().iter().find_map(|d| text(&d.join(format!("color-schemes/{scheme}.colors"))));
    match file.as_deref().and_then(|f| ini(f, group, key)) {
        Some(color) => dark(color),
        None => Some(scheme.to_lowercase().contains("dark")),
    }
}

fn kde_still() -> bool {
    kde("KDE", "AnimationDurationFactor").and_then(|v| v.trim().parse::<f32>().ok()).is_some_and(|v| v <= 0.0)
}

fn gtk(key: &str) -> Option<String> {
    ["gtk-4.0", "gtk-3.0"].iter().find_map(|v| ini(&text(&config_home().join(v).join("settings.ini"))?, "Settings", key).map(String::from))
}

fn gtk_dark() -> Option<bool> {
    let prefers = gtk("gtk-application-prefer-dark-theme").map(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let theme = std::env::var("GTK_THEME").ok().or_else(|| gtk("gtk-theme-name")).map(|t| t.to_lowercase().contains("dark"));
    match (prefers, theme) {
        (None, None) => None,
        (a, b) => Some(a == Some(true) || b == Some(true)),
    }
}

// ---- the desktop portal ----------------------------------------------------

/// Asks the desktop itself: dark or not, and whether motion should be less.
/// Gives up after a moment.
fn portal() -> (Option<bool>, Option<bool>) {
    let mut found = (None, None);
    let _ = ask(&mut found);
    found
}

fn ask(found: &mut (Option<bool>, Option<bool>)) -> Option<()> {
    let end = Instant::now() + Duration::from_millis(300);
    let mut bus = UnixStream::connect(bus_path()?).ok()?;
    bus.set_write_timeout(Some(Duration::from_millis(100))).ok()?;
    // Says who we are: the user number, each digit as hexadecimal.
    let me: String = unsafe { libc::geteuid() }.to_string().bytes().map(|b| format!("{b:02x}")).collect();
    bus.write_all(format!("\0AUTH EXTERNAL {me}\r\n").as_bytes()).ok()?;
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        read(&mut bus, &mut byte, end)?;
        line.push(byte[0]);
        if line.len() > 512 {
            return None;
        }
    }
    if !line.starts_with(b"OK") {
        return None;
    }
    bus.write_all(b"BEGIN\r\n").ok()?;
    let name = "org.freedesktop.DBus";
    bus.write_all(&call(1, name, "/org/freedesktop/DBus", name, "Hello", &[])).ok()?;
    let desktop = "org.freedesktop.portal.Desktop";
    for (serial, key) in [(2, "color-scheme"), (3, "reduced-motion")] {
        let args = ["org.freedesktop.appearance", key];
        let path = "/org/freedesktop/portal/desktop";
        bus.write_all(&call(serial, desktop, path, "org.freedesktop.portal.Settings", "Read", &args)).ok()?;
    }
    let mut left = 2;
    while left > 0 {
        let (serial, value) = answer(&mut bus, end)?;
        match (serial, value) {
            (2, v) => found.0 = v.filter(|&v| v == 1 || v == 2).map(|v| v == 1),
            (3, v) => found.1 = v.map(|v| v == 1),
            _ => continue,
        }
        left -= 1;
    }
    Some(())
}

fn bus_path() -> Option<PathBuf> {
    match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        Ok(all) => {
            let path = all.split(';').find_map(|a| a.strip_prefix("unix:")?.split(',').find_map(|p| p.strip_prefix("path=")))?;
            Some(super::decode(path).into())
        }
        Err(_) => Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("bus")),
    }
}

fn read(bus: &mut UnixStream, mut into: &mut [u8], end: Instant) -> Option<()> {
    while !into.is_empty() {
        let left = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        bus.set_read_timeout(Some(left)).ok()?;
        let n = bus.read(into).ok().filter(|&n| n > 0)?;
        into = &mut into[n..];
    }
    Some(())
}

fn pad(out: &mut Vec<u8>, to: usize) {
    out.resize(out.len().next_multiple_of(to), 0);
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    pad(out, 4);
    out.extend((text.len() as u32).to_le_bytes());
    out.extend(text.as_bytes());
    out.push(0);
}

/// A D-Bus message that calls something with texts.
fn call(serial: u32, to: &str, path: &str, interface: &str, member: &str, args: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    args.iter().for_each(|a| put_text(&mut body, a));
    let mut out = vec![b'l', 1, 0, 1];
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(serial.to_le_bytes());
    out.extend([0; 4]); // the length of the fields, below
    for (code, kind, text) in [(1, b'o', path), (2, b's', interface), (3, b's', member), (6, b's', to)] {
        pad(&mut out, 8);
        out.extend([code, 1, kind, 0]);
        put_text(&mut out, text);
    }
    if !args.is_empty() {
        pad(&mut out, 8);
        out.extend([8, 1, b'g', 0, args.len() as u8]);
        out.extend(vec![b's'; args.len()]);
        out.push(0);
    }
    let fields = out.len() as u32 - 16;
    out[12..16].copy_from_slice(&fields.to_le_bytes());
    pad(&mut out, 8);
    out.extend(body);
    out
}

/// The next message: which call it answers, and the number it ends with.
fn answer(bus: &mut UnixStream, end: Instant) -> Option<(u32, Option<u32>)> {
    let mut head = [0u8; 16];
    read(bus, &mut head, end)?;
    let number = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]) as usize;
    let (body, fields) = (number(4), number(12));
    if head[0] != b'l' || body > 1 << 20 || fields > 1 << 20 {
        return None;
    }
    let mut rest = vec![0u8; fields.next_multiple_of(8) + body];
    read(bus, &mut rest, end)?;
    // The field that names the call: 5, of the type "u". Fields start at multiples of 8.
    let serial = rest[..fields].chunks(8).find_map(|c| match c {
        [5, 1, b'u', 0, n @ ..] => n.try_into().ok().map(u32::from_le_bytes),
        _ => None,
    });
    let body = &rest[fields.next_multiple_of(8)..];
    // A number in one or two wrappers; it is always the last thing.
    let is_number = head[1] == 2 && body.contains(&b'u');
    let value = body.last_chunk::<4>().filter(|_| is_number).map(|n| u32::from_le_bytes(*n));
    Some((serial.unwrap_or(0), value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_here() {
        let t = Instant::now();
        println!("portal {:?} in {:?}, kde {:?}, gtk {:?}", portal(), t.elapsed(), kde_dark(), gtk_dark());
        assert!(t.elapsed() < Duration::from_millis(700));
        println!("dark {}, animations {}", system_dark(), animations_on());
    }

    /// Hello has an answer on every bus, so this checks the messages themselves.
    #[test]
    fn speaks_to_the_bus() {
        let Some(path) = bus_path().filter(|p| p.exists()) else { return println!("no bus here") };
        let end = Instant::now() + Duration::from_secs(2);
        let mut bus = UnixStream::connect(path).unwrap();
        let me: String = unsafe { libc::geteuid() }.to_string().bytes().map(|b| format!("{b:02x}")).collect();
        bus.write_all(format!("\0AUTH EXTERNAL {me}\r\nBEGIN\r\n").as_bytes()).unwrap();
        let mut line = [0u8; 37];
        read(&mut bus, &mut line, end).unwrap();
        assert!(line.starts_with(b"OK ") && line.ends_with(b"\r\n"), "{line:?}");
        let name = "org.freedesktop.DBus";
        bus.write_all(&call(1, name, "/org/freedesktop/DBus", name, "Hello", &[])).unwrap();
        bus.write_all(&call(7, name, "/org/freedesktop/DBus", name, "GetConnectionUnixUser", &[name])).unwrap();
        let mut got = Vec::new();
        while got.iter().all(|(s, _)| *s != 7) {
            got.push(answer(&mut bus, end).unwrap());
        }
        assert!(got.iter().any(|(s, _)| *s == 1), "{got:?}");
    }
}
