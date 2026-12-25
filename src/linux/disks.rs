//! Disks: which are there, how full they are and what lies on which.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(test)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::ops::c_path;
use crate::model::{Drive, Entry};

#[derive(Clone, Debug)]
pub struct Mount {
    pub point: PathBuf,
    /// Its file system, such as "ext4".
    pub kind: String,
    /// What is mounted, such as "/dev/sda2".
    pub source: PathBuf,
    /// The same for all places that show one disk.
    pub device: String,
    /// Not only a part of it.
    whole: bool,
}

/// Everything that is mounted, in the order it was done.
pub fn mounts() -> Vec<Mount> {
    fs::read("/proc/self/mountinfo").map_or_else(|_| Vec::new(), |text| parse(&text))
}

fn parse(text: &[u8]) -> Vec<Mount> {
    let mut found: Vec<Mount> = Vec::new();
    for line in text.split(|&c| c == b'\n') {
        let parts: Vec<&[u8]> = line.split(|&c| c == b' ').collect();
        // A dash ends a list of optional parts.
        let Some(dash) = parts.iter().skip(6).position(|p| *p == b"-").map(|i| i + 6) else { continue };
        let (Some(kind), Some(source)) = (parts.get(dash + 1), parts.get(dash + 2)) else { continue };
        let mount = Mount {
            point: unescape(parts[4]).into(),
            kind: String::from_utf8_lossy(kind).into_owned(),
            source: unescape(source).into(),
            device: String::from_utf8_lossy(parts[2]).into_owned(),
            whole: parts[3] == b"/",
        };
        // A later one hides the one before.
        found.retain(|m| m.point != mount.point);
        found.push(mount);
    }
    found
}

/// Spaces and such are written as "\040".
fn unescape(text: &[u8]) -> OsString {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let code = text.get(i + 1..i + 4).filter(|_| text[i] == b'\\').and_then(|c| std::str::from_utf8(c).ok());
        match code.and_then(|c| u8::from_str_radix(c, 8).ok()) {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(text[i]);
                i += 1;
            }
        }
    }
    OsString::from_vec(out)
}

/// The mount a full path is on.
pub fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts.iter().filter(|m| path.starts_with(&m.point)).max_by_key(|m| m.point.as_os_str().len())
}

const NETWORK: [&str; 9] = ["nfs", "nfs4", "cifs", "smb3", "9p", "ceph", "fuse.sshfs", "fuse.rclone", "davfs"];

/// Holds no files of its own, only what the system makes up.
fn is_unreal(m: &Mount) -> bool {
    const KINDS: [&str; 21] = [
        "proc", "sysfs", "devtmpfs", "devpts", "cgroup", "cgroup2", "securityfs", "pstore", "efivarfs", "bpf", "debugfs",
        "tracefs", "configfs", "fusectl", "mqueue", "hugetlbfs", "autofs", "binfmt_misc", "nsfs", "fuse.portal", "fuse.gvfsd-fuse",
    ];
    KINDS.contains(&m.kind.as_str())
}

/// Folders that a search leaves out.
pub fn unreal_places() -> HashSet<PathBuf> {
    mounts().into_iter().filter(is_unreal).map(|m| m.point).collect()
}

/// The disks a person thinks of: one entry each, the system first.
fn real_disks(mounts: Vec<Mount>) -> Vec<Mount> {
    const SYSTEM: [&str; 11] = ["/boot", "/efi", "/proc", "/sys", "/dev", "/snap", "/var/lib", "/nix", "/gnu", "/usr", "/etc"];
    let mut found: Vec<Mount> = Vec::new();
    let removable = |p: &Path| p.starts_with("/run/media");
    for m in mounts {
        let system = m.point == Path::new("/");
        let device = m.source.starts_with("/dev") && !["squashfs", "erofs", "devtmpfs"].contains(&m.kind.as_str());
        let hidden = SYSTEM.iter().any(|s| m.point.starts_with(s)) || (m.point.starts_with("/run") && !removable(&m.point));
        let wanted = system || (!hidden && !is_unreal(&m) && (device || m.kind == "zfs" || NETWORK.contains(&m.kind.as_str())));
        if !wanted {
            continue;
        }
        // The same disk in several places: other parts of it, or a second view.
        let pool = |m: &Mount| m.source.iter().next().map(|p| p.to_owned()).filter(|_| m.kind == "zfs");
        let same = |o: &Mount| o.device == m.device || (pool(o).is_some() && pool(o) == pool(&m));
        let rank = |m: &Mount| (m.point != Path::new("/"), !m.whole, m.point.as_os_str().len());
        match found.iter_mut().find(|o| same(o)) {
            Some(other) if rank(&m) < rank(other) => *other = m,
            Some(_) => {}
            None => found.push(m),
        }
    }
    found.sort_by_key(|m| m.point != Path::new("/"));
    found
}

/// The name someone gave a disk.
fn label(source: &Path) -> Option<String> {
    let device = source.canonicalize().ok()?;
    fs::read_dir("/dev/disk/by-label").ok()?.flatten().find(|e| e.path().canonicalize().is_ok_and(|p| p == device)).map(|e| {
        // Written as "My\x20Disk".
        let name = e.file_name();
        let text = name.as_bytes();
        let (mut out, mut i) = (Vec::new(), 0);
        while i < text.len() {
            let code = text.get(i + 2..i + 4).filter(|_| text[i..].starts_with(b"\\x")).and_then(|c| std::str::from_utf8(c).ok());
            let code = code.and_then(|c| u8::from_str_radix(c, 16).ok());
            out.push(code.unwrap_or(text[i]));
            i += if code.is_some() { 4 } else { 1 };
        }
        String::from_utf8_lossy(&out).into_owned()
    })
}

fn label_of(m: &Mount) -> String {
    if m.point == Path::new("/") {
        return "System".into();
    }
    if m.point == Path::new("/home") {
        return "Home disk".into();
    }
    label(&m.source).unwrap_or_else(|| fallback_label(m))
}

fn fallback_label(m: &Mount) -> String {
    m.point.file_name().map_or("System".into(), |n| n.to_string_lossy().into_owned())
}

/// Total and free bytes. Waits for a network disk that doesn't answer.
fn space(path: &Path) -> Option<(u64, u64)> {
    let path = c_path(path).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(path.as_ptr(), &mut s) } == 0).then_some((s.f_blocks * s.f_frsize, s.f_bavail * s.f_frsize))
}

/// All disks, named by the folder that shows them. Can take a few seconds when
/// a network disk is unreachable; that disk is then listed without its details.
pub fn drives() -> Vec<Entry> {
    // Ask all at once, so one slow disk doesn't hold up the others.
    let asked: Vec<_> = real_disks(mounts())
        .into_iter()
        .map(|m| {
            let (send, answer) = mpsc::channel();
            let one = m.clone();
            let _ = std::thread::Builder::new().spawn(move || {
                let (total, free) = space(&one.point).unwrap_or_default();
                let _ = send.send(Drive { label: label_of(&one), total, free });
            });
            (m, answer)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    asked
        .into_iter()
        .map(|(m, answer)| {
            let left = deadline.saturating_duration_since(Instant::now());
            let drive = answer.recv_timeout(left).unwrap_or_else(|_| Drive { label: fallback_label(&m), total: 0, free: 0 });
            const DIRECTORY: u32 = 0x10;
            let mut entry = Entry::new(m.point.as_os_str(), 0, 0, DIRECTORY);
            entry.drive = Some(Box::new(drive));
            entry
        })
        .collect()
}

pub fn free_space(path: &Path) -> Option<u64> {
    space(path).map(|s| s.1)
}

/// True for paths on a built-in or removable disk that is there now.
pub fn is_local(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mounts = mounts();
    let Some(m) = mount_of(&mounts, path) else { return false };
    // Where removable disks appear, a path without one means it was taken out.
    if ["/run/media", "/media", "/mnt"].iter().any(|place| path.starts_with(place) && !m.point.starts_with(place)) {
        return false;
    }
    !NETWORK.contains(&m.kind.as_str()) && (!m.kind.starts_with("fuse") || m.source.starts_with("/dev"))
}

/// Whether moving from one to the other is only a new name.
#[cfg(test)]
pub fn same_disk(a: &Path, b: &Path) -> bool {
    match (a.symlink_metadata(), b.metadata()) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

pub const ZFS: i64 = 0x2fc1_2fc1;

pub fn kind_of_disk(file: &File) -> i64 {
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) } == 0 { s.f_type as i64 } else { 0 }
}

/// Whether copies from one to the other may share their data. A guess: these
/// file systems can do it within one disk.
pub fn may_share(from: &Path, to: &Path) -> bool {
    const SHARING: [i64; 4] = [0x9123_683e, 0x5846_5342, 0xca45_1a4e, ZFS]; // btrfs, xfs, bcachefs
    let kind = |p: &Path| {
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        let path = c_path(p).ok()?;
        (unsafe { libc::statfs(path.as_ptr(), &mut s) } == 0).then_some(s.f_type as i64)
    };
    kind(from).is_some_and(|k| SHARING.contains(&k) && kind(to) == Some(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_disks() {
        let text = b"42 1 0:36 / / rw shared:1 - btrfs /dev/sda2 rw\n\
            43 42 0:36 /@home /home rw - btrfs /dev/sda2 rw\n\
            44 42 0:9 / /dev rw shared:2 - devtmpfs devtmpfs rw\n\
            51 42 0:26 / /proc rw - proc proc rw\n\
            52 42 0:30 / /run rw - tmpfs tmpfs rw\n\
            39 42 8:1 / /boot rw - vfat /dev/sda1 rw\n\
            60 52 8:17 / /run/media/me/My\\040Disk rw shared:9 master:2 - ext4 /dev/sdb1 rw\n\
            61 42 8:17 /sub /mnt/bind rw - ext4 /dev/sdb1 rw\n\
            62 42 7:0 / /snap/x/1 ro - squashfs /dev/loop0 ro\n\
            63 42 0:77 / /mnt/nas rw - nfs4 server:/x rw\n\
            64 52 0:78 / /run/user/1000/doc rw - fuse.portal portal rw\n\
            broken line\n";
        let all = parse(text);
        assert_eq!(all.len(), 11);
        let disks: Vec<_> = real_disks(all.clone()).into_iter().map(|m| m.point).collect();
        assert_eq!(disks, [Path::new("/"), Path::new("/run/media/me/My Disk"), Path::new("/mnt/nas")]);
        assert_eq!(mount_of(&all, Path::new("/run/media/me/My Disk/x")).unwrap().device, "8:17");
        assert_eq!(mount_of(&all, Path::new("/homely")).unwrap().point, Path::new("/"));
        assert!(all.iter().filter(|m| is_unreal(m)).count() == 3);
    }

    #[test]
    fn disks_here() {
        let all = drives();
        for d in &all {
            let i = d.drive.as_ref().unwrap();
            println!("{:?} {:?} {} of {}", d.name(), i.label, i.free, i.total);
        }
        let root = &all[0];
        assert_eq!(root.name(), "/");
        assert!(root.drive.as_ref().is_some_and(|i| i.label == "System" && i.free > 0 && i.total > i.free));
        assert!(is_local(Path::new("/etc")) && !is_local(Path::new("/run/media/nobody/gone")) && !is_local(Path::new("x")));
        assert!(same_disk(Path::new("/etc"), Path::new("/usr")) && !same_disk(Path::new("/etc"), Path::new("/proc")));
        assert!(!same_disk(Path::new("/gone"), Path::new("/")));
        assert!(unreal_places().contains(Path::new("/proc")));
    }
}
