//! Tests of `shell` and `ops`. Moves between disks go from the folder for
//! temporary files to LEDGE_TEST_OTHER_DISK, or else to /dev/shm.

use super::*;
use std::fs::File;
use std::os::unix::fs::symlink;
use std::time::SystemTime;

pub struct Temp(pub PathBuf);

impl std::ops::Deref for Temp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwX"]).arg(&self.0).output();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_in(place: &Path, name: &str) -> Temp {
    let d = place.join(format!("ledge-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    Temp(d.canonicalize().unwrap())
}
pub fn temp(name: &str) -> Temp {
    temp_in(&std::env::temp_dir(), name)
}
/// A folder on another disk.
pub fn other(name: &str) -> Temp {
    let place = std::env::var_os("LEDGE_TEST_OTHER_DISK").unwrap_or("/dev/shm".into());
    let d = temp_in(Path::new(&place), &format!("{name}-other"));
    assert!(!disks::same_disk(&d, &std::env::temp_dir()), "both on one disk");
    d
}

/// Everything below, with what matters about it.
fn tree(d: &Path) -> Vec<String> {
    fn go(top: &Path, d: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            let m = p.symlink_metadata().unwrap();
            let link = fs::read_link(&p).map(|l| format!("{l:?}")).unwrap_or_default();
            let size = if m.is_file() { m.len() } else { 0 };
            out.push(format!("{:?} {:o} {size} {}.{} {link}", p.strip_prefix(top).unwrap(), m.mode(), m.mtime(), m.mtime_nsec()));
            if m.is_dir() {
                go(top, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    go(d, d, &mut out);
    out.sort();
    out
}
fn names(d: &Path) -> Vec<String> {
    let mut all: Vec<_> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    all.sort();
    all
}
fn go(op: FileOp, from: &[PathBuf], to: Option<&Path>) -> (Result<bool, String>, Vec<PathBuf>) {
    let mut landed = Vec::new();
    let result = run_file_op_mapped(0, op, from, to, 0, &mut landed);
    (result, landed.into_iter().map(|l| l.1).collect())
}
fn good(op: FileOp, from: &[PathBuf], to: &Path) -> Vec<String> {
    let (result, landed) = go(op, from, Some(to));
    assert_eq!(result, Ok(true));
    assert!(landed.iter().all(|p| p.parent() == Some(to)));
    landed.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
}
fn mode(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}
/// The stop button is shared, so tests that press it can't run beside others.
static ALONE: std::sync::RwLock<()> = std::sync::RwLock::new(());
fn together() -> std::sync::RwLockReadGuard<'static, ()> {
    ALONE.read().unwrap_or_else(|e| e.into_inner())
}

/// A folder with everything odd in it.
fn setup(name: &str) -> Temp {
    let d = temp(name);
    let a = d.join("a");
    fs::create_dir_all(a.join("sub/empty")).unwrap();
    fs::create_dir(d.join("to")).unwrap();
    fs::write(a.join("one.txt"), "one").unwrap();
    fs::write(a.join(OsStr::from_bytes(b"bad\xFF\xC3 name")), vec![7u8; 600_000]).unwrap();
    fs::write(a.join("sub/new\nline"), "").unwrap();
    fs::write(a.join("sub/run"), "#!").unwrap();
    mode(&a.join("sub/run"), 0o750);
    fs::write(a.join("fixed"), "f").unwrap();
    mode(&a.join("fixed"), 0o444);
    symlink("one.txt", a.join("link")).unwrap();
    symlink("/nowhere/at all", a.join("sub/broken")).unwrap();
    symlink("..", a.join("sub/loop")).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::new(1_500_000_000, 123_000_000);
    for p in ["one.txt", "sub/empty", "sub"] {
        File::open(a.join(p)).unwrap().set_modified(old).unwrap();
    }
    fs::write(d.join("b.txt"), "b").unwrap();
    d
}

#[test]
fn copies_everything_and_never_replaces() {
    let _guard = together();
    for far in [false, true] {
        let d = setup(&format!("copy{far}"));
        let to = if far { other("copy") } else { temp("copy-to") };
        let all = tree(&d.join("a"));
        assert_eq!(all.len(), 10);
        let from = [d.join("a"), d.join("b.txt")];
        assert_eq!(good(FileOp::Copy, &from, &to), ["a", "b.txt"]);
        assert_eq!(good(FileOp::Copy, &from, &to), ["a (2)", "b (2).txt"]);
        for copy in ["a", "a (2)"] {
            assert_eq!(tree(&to.join(copy)), all, "{copy}");
        }
        assert_eq!(tree(&d.join("a")), all);
        assert_eq!(names(&to), ["a", "a (2)", "b (2).txt", "b.txt"]);
        assert_eq!(fs::read(to.join("a").join(OsStr::from_bytes(b"bad\xFF\xC3 name"))).unwrap(), vec![7u8; 600_000]);
        // Beside itself.
        assert_eq!(good(FileOp::Copy, &from, &d), ["a (2)", "b (2).txt"]);
        // A chosen link is copied as a link.
        assert_eq!(good(FileOp::Copy, &[d.join("a/link")], &to), ["link"]);
        assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("one.txt"));
    }
}

#[test]
fn moves_everything_and_never_replaces() {
    let _guard = together();
    for far in [false, true] {
        let d = setup(&format!("move{far}"));
        let to = if far { other("move") } else { temp("move-to") };
        let all = tree(&d.join("a"));
        fs::write(to.join("b.txt"), "keep").unwrap();
        fs::create_dir(to.join("a")).unwrap();
        assert_eq!(good(FileOp::Move, &[d.join("a"), d.join("b.txt")], &to), ["a (2)", "b (2).txt"]);
        assert_eq!(tree(&to.join("a (2)")), all);
        assert_eq!(fs::read_to_string(to.join("b.txt")).unwrap(), "keep");
        assert_eq!((names(&d), names(&to).len()), (vec!["to".to_string()], 4));
        // Already there: nothing happens.
        assert_eq!(good(FileOp::Move, &[to.join("b.txt")], &to), [] as [&str; 0]);
        assert_eq!(names(&to).len(), 4);
        // Exactly there, or not at all.
        assert!(move_exactly(&to.join("b.txt"), &to.join("b (2).txt")).is_err());
        assert!(move_exactly(&to.join("a (2)"), &to.join("a")).is_err());
        assert_eq!(move_exactly(&to.join("a (2)"), &d.join("back")), Ok(()));
        assert_eq!((tree(&d.join("back")), names(&to).len()), (all, 3));
    }
}

#[test]
fn not_into_itself() {
    let _guard = together();
    let d = setup("inside");
    let all = tree(&d.join("a"));
    symlink(d.join("a/sub"), d.join("way in")).unwrap();
    for to in ["a", "a/sub", "a/sub/empty", "a/sub/../sub", "way in"] {
        for op in [FileOp::Copy, FileOp::Move] {
            assert!(go(op, &[d.join("a")], Some(&d.join(to))).0.unwrap_err().contains("itself"), "{to}");
        }
    }
    assert_eq!(tree(&d.join("a")), all);
    // A similar name is another folder, and the link itself may go in.
    fs::create_dir(d.join("ab")).unwrap();
    assert_eq!(good(FileOp::Copy, &[d.join("a")], &d.join("ab")), ["a"]);
    assert_eq!(good(FileOp::Move, &[d.join("way in")], &d.join("a")), ["way in"]);
}

#[test]
fn same_names_and_things_in_chosen_folders() {
    let _guard = together();
    let d = setup("same");
    fs::write(d.join("a/b.txt"), "other").unwrap();
    assert_eq!(good(FileOp::Copy, &[d.join("a/b.txt"), d.join("b.txt")], &d.join("to")), ["b.txt", "b (2).txt"]);
    // One of them lies in the other, and goes along.
    assert_eq!(good(FileOp::Move, &[d.join("a/one.txt"), d.join("a")], &d.join("to")), ["a"]);
    assert!(d.join("to/a/one.txt").exists());
    assert_eq!(go(FileOp::Delete, &[d.join("to/a/sub/run"), d.join("to/a")], None).0, Ok(true));
    assert!(!d.join("to/a").exists());
}

#[test]
fn problems_keep_items_whole() {
    let _guard = together();
    if unsafe { libc::geteuid() } == 0 {
        return println!("needs a normal user");
    }
    let (d, to) = (setup("trouble"), other("trouble"));
    fs::write(d.join("a/secret"), "s").unwrap();
    mode(&d.join("a/secret"), 0);
    let all = tree(&d.join("a"));
    for op in [FileOp::Copy, FileOp::Move] {
        // The rest goes on; the folder with the unreadable file isn't there in part.
        let (result, landed) = go(op, &[d.join("a"), d.join("b.txt"), d.join("gone")], Some(&to));
        let text = result.unwrap_err();
        assert!((text.contains("secret") && text.contains("permission") || text.contains("gone")) && text.contains("1 more"), "{text}");
        assert_eq!((landed.len(), names(&to)), (1, vec!["b.txt".to_string()]));
        assert_eq!(tree(&d.join("a")), all);
        fs::remove_file(to.join("b.txt")).unwrap();
    }
    fs::write(d.join("b.txt"), "b").unwrap();
    // The folder it lies in can't be changed: no copy is left behind.
    mode(&d.join("a/secret"), 0o600);
    mode(&d.join("a/sub"), 0o555);
    let all = tree(&d.join("a"));
    assert!(go(FileOp::Move, &[d.join("a")], Some(&to)).0.unwrap_err().contains("permission"));
    assert!(go(FileOp::Move, &[d.join("a/sub/run")], Some(&to)).0.unwrap_err().contains("permission"));
    assert_eq!((names(&to).len(), tree(&d.join("a")).len()), (0, all.len()));
    // Copying such a folder works, and the copy is protected as well.
    for to in [&*to, &d.join("to")] {
        assert_eq!(good(FileOp::Copy, &[d.join("a"), d.join("a/sub")], to), ["a", "sub"]);
        assert_eq!((tree(&to.join("a")), to.join("sub").metadata().unwrap().mode() & 0o777), (all.clone(), 0o555));
    }
    // Neither to nor from here.
    mode(&d.join("to"), 0o555);
    let text = go(FileOp::Copy, &[d.join("b.txt")], Some(&d.join("to"))).0.unwrap_err();
    assert!(text.contains("permission"), "{text}");
    let text = go(FileOp::Delete, &[d.join("a/sub"), d.join("b.txt")], None).0.unwrap_err();
    assert!(text.contains("permission") && text.contains("more"), "{text}");
    assert_eq!((d.join("a/sub/run").exists(), d.join("b.txt").exists()), (true, false));
    assert!(go(FileOp::Copy, &[d.join("a")], Some(&d.join("nowhere"))).0.is_err());
    mode(&to.join("a/sub"), 0o755);
    mode(&to.join("sub"), 0o755);
}

#[test]
fn pipes_and_devices() {
    let _guard = together();
    let (d, to) = (setup("pipes"), other("pipes"));
    assert!(std::process::Command::new("mkfifo").arg(d.join("a/pipe")).status().unwrap().success());
    let _socket = std::os::unix::net::UnixListener::bind(d.join("socket")).unwrap();
    let all = tree(&d.join("a"));
    let (result, landed) = go(FileOp::Copy, &[d.join("a"), d.join("socket"), "/dev/null".into()], Some(&to));
    assert!(result.unwrap_err().contains("except for 3"));
    assert_eq!((landed.len(), names(&to)), (1, vec!["a".to_string()]));
    assert_eq!(tree(&to.join("a")).len(), all.len() - 1);
    // A move to another disk would lose them, so nothing moves. On one disk they come along.
    assert!(go(FileOp::Move, &[d.join("a")], Some(&to)).0.unwrap_err().contains("pipe"));
    assert_eq!((names(&to).len(), tree(&d.join("a"))), (1, all.clone()));
    assert_eq!(good(FileOp::Move, &[d.join("a")], &d.join("to")), ["a"]);
    assert_eq!(tree(&d.join("to/a")), all);
    // The system's files say they are empty, but aren't.
    assert_eq!(good(FileOp::Copy, &["/proc/version".into()], &to), ["version"]);
    assert_eq!(fs::read(to.join("version")).unwrap(), fs::read("/proc/version").unwrap());
}

#[test]
fn protected_places() {
    let _guard = together();
    let above = home().parent().unwrap().to_path_buf();
    for path in [home(), "/proc".into(), "/dev".into(), "/tmp/..".into(), "/".into(), above] {
        for op in [FileOp::Move, FileOp::Recycle, FileOp::Delete] {
            let d = temp("protected");
            // Only the checks are tried: a mistake must not cost anything.
            let bad = path.file_name().is_none() || ops::tests_removable(&path).is_err();
            assert!(bad, "{path:?} {op:?}");
            if path.file_name().is_none() {
                assert!(go(op, &[path.clone()], Some(&d)).0.is_err());
            }
        }
    }
    for op in [FileOp::Copy, FileOp::Move, FileOp::Recycle, FileOp::Delete] {
        assert!(go(op, &[], Some(Path::new("/tmp"))).0.is_err());
        assert!(go(op, &["x".into()], Some(Path::new("/tmp"))).0.is_err());
    }
}

#[test]
fn deletes() {
    let _guard = together();
    let d = setup("delete");
    let keep = temp("delete-keep");
    fs::write(keep.join("k"), "k").unwrap();
    symlink(&*keep, d.join("a/out")).unwrap();
    symlink(&*keep, d.join("out")).unwrap();
    assert_eq!(go(FileOp::Delete, &[d.join("a"), d.join("b.txt"), d.join("out")], None), (Ok(true), vec![]));
    assert_eq!((names(&d), names(&keep)), (vec!["to".to_string()], vec!["k".to_string()]));
}

#[test]
fn stopping_leaves_nothing_half() {
    let _guard = ALONE.write().unwrap_or_else(|e| e.into_inner());
    let (d, to) = (temp("stop"), other("stop"));
    fs::create_dir(d.join("big")).unwrap();
    for n in 0..100 {
        fs::write(d.join(format!("big/{n}")), vec![n as u8; 2 << 20]).unwrap();
    }
    let all = tree(&d.join("big"));
    for op in [FileOp::Copy, FileOp::Move] {
        let seen = std::thread::scope(|s| {
            let work = s.spawn(|| go(op, &[d.join("big")], Some(&to)));
            let mut seen = None;
            while !work.is_finished() {
                seen = seen.max(progress());
                if seen > Some(100) {
                    cancel();
                }
                std::thread::yield_now();
            }
            assert_eq!(work.join().unwrap(), (Ok(false), vec![]));
            seen
        });
        assert!(seen.is_some_and(|s| s > 100 && s < 1000), "{seen:?}");
        assert_eq!((names(&to).len(), tree(&d.join("big")), progress()), (0, all.clone(), None));
    }
    // The next one isn't stopped.
    assert_eq!(good(FileOp::Move, &[d.join("big")], &to), ["big"]);
    assert_eq!((tree(&to.join("big")), names(&d).len()), (all, 0));
    finish();
}

#[test]
fn files_with_holes_and_attributes() {
    let _guard = together();
    for to in [other("holes"), temp("holes-to")] {
        let d = temp("holes");
        let f = File::create(d.join("disk.img")).unwrap();
        use std::os::unix::fs::FileExt;
        f.write_all_at(b"start", 0).unwrap();
        f.write_all_at(&[9u8; 100_000], 300 << 20).unwrap();
        f.set_len(900 << 20).unwrap();
        fs::write(d.join("x"), "x").unwrap();
        let set = std::process::Command::new("setfattr").args(["-n", "user.note", "-v", "hello"]).arg(d.join("x")).status();
        let set = set.is_ok_and(|s| s.success());
        assert_eq!(good(FileOp::Copy, &[d.join("disk.img"), d.join("x")], &to), ["disk.img", "x"]);
        let copy = File::open(to.join("disk.img")).unwrap();
        let info = copy.metadata().unwrap();
        assert!(info.len() == 900 << 20 && info.blocks() * 512 < 10 << 20, "{} blocks", info.blocks());
        let mut some = [0u8; 100_004];
        copy.read_exact_at(&mut some, (300 << 20) - 2).unwrap();
        assert!(some[..2] == [0, 0] && some[2..100_002].iter().all(|&b| b == 9) && some[100_002..] == [0, 0]);
        if set {
            let out = std::process::Command::new("getfattr").args(["--only-values", "-n", "user.note"]).arg(to.join("x")).output().unwrap();
            assert_eq!(out.stdout, b"hello");
        } else {
            println!("no attributes here");
        }
    }
}

#[test]
fn rename_never_overwrites() {
    let d = temp("rename");
    fs::write(d.join("a"), "a").unwrap();
    fs::write(d.join("b"), "b").unwrap();
    fs::create_dir(d.join("empty")).unwrap();
    fs::hard_link(d.join("a"), d.join("A")).unwrap();
    for to in ["b", "empty", "A", "a"] {
        assert!(rename(&d.join("a"), &d.join(to)).is_err(), "{to}");
    }
    assert!(rename(&d.join("empty"), &d.join("b")).is_err() && rename(Path::new("a"), &d.join("x")).is_err());
    assert_eq!((fs::read_to_string(d.join("b")).unwrap(), names(&d).len()), ("b".into(), 4));
    rename(&d.join("a"), &d.join("c")).unwrap();
    rename(&d.join("empty"), &d.join("full")).unwrap();
    assert_eq!(names(&d), ["A", "b", "c", "full"]);
}

#[test]
fn the_slow_way_never_overwrites() {
    let d = setup("slow");
    let all = tree(&d.join("a"));
    fs::create_dir(d.join("taken")).unwrap();
    for (from, to) in [("a", "taken"), ("a", "b.txt"), ("b.txt", "a"), ("b.txt", "taken"), ("a/link", "b.txt")] {
        assert_eq!(ops::tests_put_slowly(&d.join(from), &d.join(to)).unwrap_err().kind(), io::ErrorKind::AlreadyExists, "{from} {to}");
    }
    assert!(ops::tests_put_slowly(&d.join("a"), &d.join("a/sub/a")).is_err());
    assert!(ops::tests_put_slowly(&d.join("b.txt"), &d.join("no/b")).is_err());
    assert_eq!(tree(&d.join("a")).len(), all.len());
    ops::tests_put_slowly(&d.join("a"), &d.join("c")).unwrap();
    ops::tests_put_slowly(&d.join("b.txt"), &d.join("d")).unwrap();
    ops::tests_put_slowly(&d.join("c/link"), &d.join("e")).unwrap();
    assert_eq!((names(&d), fs::read(d.join("d")).unwrap()), (["c", "d", "e", "taken", "to"].map(String::from).to_vec(), b"b".to_vec()));
}

#[test]
fn numbers_names() {
    let n = |name: &str, dir, n| ops::numbered(OsStr::new(name), dir, n, 255).into_string().unwrap();
    assert_eq!((n("a.txt", false, 1), n("a.txt", false, 2)), ("a.txt".into(), "a (2).txt".into()));
    assert_eq!((n("My.Folder", true, 2), n(".bashrc", false, 3)), ("My.Folder (2)".into(), ".bashrc (3)".into()));
    assert_eq!((n("a.tar.gz", false, 2), n(".tar.gz", false, 2), n("none", false, 2)), ("a (2).tar.gz".into(), ".tar (2).gz".into(), "none (2)".into()));
    let long = n(&("é".repeat(126) + ".md"), false, 2);
    assert!(long.len() <= 255 && long.ends_with("é (2).md"));
    let _guard = together();
    let d = temp("long");
    let name = "é".repeat(127) + "x";
    fs::write(d.join(&name), "1").unwrap();
    assert_eq!(good(FileOp::Copy, &[d.join(&name)], &d).len(), 1);
    assert_eq!(names(&d).len(), 2);
}

#[test]
fn many_files() {
    let _guard = together();
    let (d, to) = (temp("many"), other("many"));
    for n in 0..10_000 {
        fs::write(d.join(format!("{n}.txt")), n.to_string()).unwrap();
    }
    let all: Vec<PathBuf> = (0..10_000).map(|n| d.join(format!("{n}.txt"))).collect();
    let time = |what: &str, op, from: &[PathBuf], to: Option<&Path>| {
        let start = Instant::now();
        let (result, landed) = go(op, from, to);
        println!("{what}: {:?}", start.elapsed());
        assert_eq!(result, Ok(true));
        landed
    };
    fs::create_dir(d.join("near")).unwrap();
    assert_eq!(time("copy near", FileOp::Copy, &all, Some(&d.join("near"))).len(), 10_000);
    assert_eq!(time("copy far", FileOp::Copy, &all, Some(&to)).len(), 10_000);
    assert_eq!(fs::read_to_string(to.join("9999.txt")).unwrap(), "9999");
    let start = Instant::now();
    assert_eq!(crate::model::read_folder(&to).unwrap().len(), 10_000);
    println!("list: {:?}", start.elapsed());
    time("delete", FileOp::Delete, &[d.join("near")], None);
    let start = Instant::now();
    let info = details(&to);
    println!("details in {:?}: {info:?}", start.elapsed());
    fs::remove_dir_all(&*to).unwrap();
    fs::create_dir(&*to).unwrap();
    // As a folder, since each one by itself has to be stored before the next.
    time("move far", FileOp::Move, &[d.to_path_buf()], Some(&to));
    assert!(!d.exists());
}

/// Needs a small disk of its own: LEDGE_TEST_SMALL_DISK, with less than 200 MB free.
#[test]
#[ignore]
fn full_disks_get_no_half_files() {
    let _guard = together();
    let to = PathBuf::from(std::env::var_os("LEDGE_TEST_SMALL_DISK").expect("LEDGE_TEST_SMALL_DISK"));
    let free = free_space(&to).unwrap();
    assert!(free < 200 << 20);
    let d = temp("full");
    fs::write(d.join("small"), "s").unwrap();
    fs::write(d.join("large"), vec![1u8; free as usize + (1 << 20)]).unwrap();
    let before = names(&to);
    for op in [FileOp::Copy, FileOp::Move] {
        assert!(go(op, &[d.join("large")], Some(&to)).0.unwrap_err().contains("free space"));
        assert_eq!((names(&to), names(&d).len()), (before.clone(), 2));
    }
    // Found out only on the way: the folder fits by its numbers, but not with all that goes with files.
    fs::create_dir(d.join("tiny")).unwrap();
    let count = (free / 4096) as usize * 3 / 2;
    for n in 0..count {
        fs::write(d.join(format!("tiny/{n}")), [n as u8; 4096]).unwrap();
    }
    ops::tests_skip_space_check(true);
    for (op, from) in [(FileOp::Copy, "large"), (FileOp::Move, "large"), (FileOp::Copy, "tiny"), (FileOp::Move, "tiny")] {
        let text = go(op, &[d.join(from)], Some(&to)).0.unwrap_err();
        assert!(text.contains("free space"), "{text}");
        assert_eq!((names(&to), names(&d).len()), (before.clone(), 3));
    }
    ops::tests_skip_space_check(false);
    assert_eq!(names(&d.join("tiny")).len(), count);
    assert!(free_space(&to).unwrap() + (1 << 20) > free);
}

#[test]
fn addresses() {
    let odd = PathBuf::from(OsStr::from_bytes(b"/a b/100%/#?;\xC3\xA9\xFF\n"));
    assert_eq!(uri(&odd), "file:///a%20b/100%25/%23%3F%3B%C3%A9%FF%0A");
    assert_eq!(from_uri(&uri(&odd)), Some(odd.clone()));
    assert_eq!(from_uri_list(&uri_list(&[odd.clone(), "/x".into()])), [odd, "/x".into()]);
    assert_eq!(from_uri_list(b"# note\r\nhttps://x/y\r\nfile://localhost/a\r\nfile:/b\r\nfile://elsewhere/c\r\nfile:///d%00\r\nfile:///100%\n"), [
        PathBuf::from("/a"), "/b".into(), "/100%".into(),
    ]);
    for bad in ["file", "file:", "file://", "file:x", "é", "/a", "fil\u{e9}://x"] {
        assert_eq!(from_uri(bad), None, "{bad}");
    }
}

#[test]
fn environment_and_settings() {
    let home = home().to_str().unwrap().to_string();
    let e = expand_environment;
    assert_eq!((e("~"), e("~/a"), e("~a"), e("/~")), (home.clone(), format!("{home}/a"), "~a".into(), "/~".into()));
    assert_eq!(e("$HOME/x ${HOME}y $NO_SUCH_THING $ ${ ${} 5$"), format!("{home}/x {home}y $NO_SUCH_THING $ ${{ ${{}} 5$"));
    let text = "[A]\nx=1\n[B][$i]\n# x=2\nx[$e] = 3 \ny[de]=4\n[C]\nz=a=b\n";
    assert_eq!((ini(text, "A", "x"), ini(text, "B", "x"), ini(text, "C", "z")), (Some("1"), Some("3"), Some("a=b")));
    assert_eq!((ini(text, "B", "y"), ini(text, "A", "z"), ini(text, "", "x")), (None, None, None));
    let dirs = "# c\nXDG_MUSIC_DIR=\"$HOME/My Music\"\nXDG_VIDEOS_DIR=\"/data/v\"\nXDG_DESKTOP_DIR=\"$HOME/\"\nXDG_PICTURES_DIR=\"rel\"\n";
    let d = |k| user_dir(dirs, k, Path::new("/h"));
    assert_eq!((d("MUSIC"), d("VIDEOS"), d("PICTURES"), d("X")), (Some("/h/My Music".into()), Some("/data/v".into()), None, None));
    assert_eq!(d("DESKTOP").unwrap(), Path::new("/h"));
}

#[test]
fn makes_new_files() {
    let d = temp("new");
    fs::create_dir(d.join("New text file (2).txt")).unwrap();
    assert_eq!(new_file(&d).unwrap(), d.join("New text file.txt"));
    assert_eq!(new_file(&d).unwrap(), d.join("New text file (3).txt"));
    assert!(new_file(&d.join("missing")).is_err());
}

#[test]
fn describes_kinds_and_places() {
    let folder = kind("", true);
    assert!(folder.label == "Folder" && !folder.known);
    assert!(kind("txt", false).known && !kind("", false).known);
    let places = places();
    assert!(places[0].label == "Home" && places[0].path == home() && places[0].mood == Mood::Home);
    assert_eq!((letters(0o100755), letters(0o104644), letters(0o41777)), ("rwxr-xr-x".into(), "rwSr--r--".into(), "rwxrwxrwt".into()));
    let d = setup("details");
    for p in [d.join("a"), d.join("a/one.txt"), d.join("a/link"), d.join("a/sub/broken"), d.join("gone")] {
        println!("{:?}", details(&p));
    }
    let all = details(&d.join("a"));
    let get = |k: &str| all.iter().find(|d| d.0 == k).map(|d| d.1.as_str());
    assert_eq!((get("Contains"), get("Location")), (Some("8 files, 2 folders"), d.to_str()));
}
