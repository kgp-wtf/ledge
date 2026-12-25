//! Runs file actions and remembers how to take them back.
//!
//! Undo only touches what an action is known to have made or moved. It never
//! replaces a file, and anything it removes goes to the Recycle Bin (the Trash
//! on Linux).

#[cfg(windows)]
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::time::{Duration, SystemTime};

#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{GetVolumePathNameW, MoveFileExW};

#[cfg(windows)]
use crate::model::{from_wide, to_wide};
use crate::shell::{self, FileOp};
use crate::window::Handle;

const BIN: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };

#[derive(Debug, PartialEq)]
enum Step {
    /// Was moved or renamed: goes from `now` back to `before`.
    Back { now: PathBuf, before: PathBuf },
    /// Was made by us: goes to the Recycle Bin.
    Remove(PathBuf),
    /// Is in the Recycle Bin as `data`, described by `info`.
    Restore { data: PathBuf, info: PathBuf, before: PathBuf },
}

#[derive(Debug)]
pub struct Undo {
    /// What was done, as in "Undo move".
    pub label: &'static str,
    steps: Vec<Step>,
    /// How many items were replaced, merged or erased and can't come back.
    missed: usize,
}

impl Undo {
    pub fn rename(from: PathBuf, to: PathBuf) -> Undo {
        Undo { label: "rename", steps: vec![Step::Back { now: to, before: from }], missed: 0 }
    }

    pub fn created(label: &'static str, path: PathBuf) -> Undo {
        Undo { label, steps: vec![Step::Remove(path)], missed: 0 }
    }

    pub fn possible(&self) -> bool {
        !self.steps.is_empty()
    }

    pub fn complete(&self) -> bool {
        self.missed == 0
    }
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

#[cfg(windows)]
fn is_gone(path: &Path) -> bool {
    path.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

#[cfg(windows)]
fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Runs a file action. The second value is how to undo what really happened,
/// which can be something even when the action failed or was cancelled.
#[cfg(target_os = "linux")]
pub fn perform(
    owner: Handle,
    op: FileOp,
    sources: &[PathBuf],
    dest: Option<&Path>,
    flags: u32,
) -> (Result<bool, String>, Option<Undo>) {
    let before = if op == FileOp::Delete { sources.iter().filter(|p| exists(p)).count() } else { 0 };
    // Tells exactly where everything went, as nothing is ever replaced.
    let mut landed = Vec::new();
    let result = shell::run_file_op_mapped(owner, op, sources, dest, flags, &mut landed);
    let mut missed = 0;
    if op == FileOp::Delete {
        missed = before - sources.iter().filter(|p| exists(p)).count().min(before);
    }
    let steps: Vec<_> = landed
        .into_iter()
        .filter_map(|(from, now)| match op {
            FileOp::Copy => Some(Step::Remove(now)),
            FileOp::Move => Some(Step::Back { now, before: from }),
            FileOp::Recycle => Some(Step::Restore { info: crate::trash::info_of(&now)?, data: now, before: from }),
            FileOp::Delete => None,
        })
        .collect();
    let label = match op {
        FileOp::Copy => "copy",
        FileOp::Move => "move",
        FileOp::Recycle | FileOp::Delete => "delete",
    };
    let undo = (!steps.is_empty() || missed > 0).then_some(Undo { label, steps, missed });
    (result, undo)
}

/// Runs a file action. The second value is how to undo what really happened,
/// which can be something even when the action failed or was cancelled.
#[cfg(windows)]
pub fn perform(
    owner: Handle,
    op: FileOp,
    sources: &[PathBuf],
    dest: Option<&Path>,
    flags: u32,
) -> (Result<bool, String>, Option<Undo>) {
    let started = SystemTime::now();
    // Where each item will land, unless something is already there.
    let mut uses: HashMap<String, usize> = HashMap::new();
    let plans: Vec<_> = sources
        .iter()
        .map(|from| {
            let to = dest.and_then(|d| Some(d.join(from.file_name()?)));
            let free = to.as_ref().is_some_and(|t| is_gone(t));
            if let Some(to) = &to {
                *uses.entry(key(to)).or_default() += 1;
            }
            (from, to, free)
        })
        .collect();

    let mut renamed = Vec::new();
    let result = shell::run_file_op_mapped(owner, op, sources, dest, flags, &mut renamed);

    let (mut steps, mut missed) = (Vec::new(), 0);
    let label = match op {
        FileOp::Copy | FileOp::Move => {
            for (from, to, free) in plans {
                let Some(to) = to else { continue };
                let alone = uses[&key(&to)] == 1;
                // Windows picks another name when both files are kept.
                let other = renamed.iter().find(|(old, _)| key(old) == key(&to)).map(|(_, new)| new.clone());
                let landed = match other {
                    Some(new) if alone => Some(new),
                    None if alone && free => Some(to),
                    _ => None,
                }
                .filter(|p| exists(p));
                let moved = op == FileOp::Move;
                if moved && !is_gone(from) {
                    continue; // skipped, or only partly moved
                }
                match landed {
                    Some(now) if moved => steps.push(Step::Back { now, before: from.clone() }),
                    Some(now) => steps.push(Step::Remove(now)),
                    None if moved || result == Ok(true) => missed += 1,
                    None => {}
                }
            }
            if op == FileOp::Move { "move" } else { "copy" }
        }
        FileOp::Recycle => {
            let gone: Vec<_> = sources.iter().filter(|p| is_gone(p)).collect();
            let mut bins = HashMap::new();
            for before in gone {
                let volume = volume_of(before);
                let bin = bins.entry(volume.clone()).or_insert_with(|| recycled(&volume, started));
                match bin.remove(&key(before)) {
                    Some((data, info)) => steps.push(Step::Restore { data, info, before: before.clone() }),
                    None => missed += 1,
                }
            }
            "delete"
        }
        FileOp::Delete => {
            missed = sources.iter().filter(|p| is_gone(p)).count();
            "delete"
        }
    };
    let undo = (!steps.is_empty() || missed > 0).then_some(Undo { label, steps, missed });
    (result, undo)
}

#[cfg(windows)]
fn volume_of(path: &Path) -> PathBuf {
    let wide = to_wide(path);
    let mut root = vec![0u16; wide.len().max(260) + 1];
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return PathBuf::new();
    }
    from_wide(&root).into()
}

#[cfg(windows)]
/// What has gone into a drive's Recycle Bin since `start`: original path (as a
/// key) to the kept file and the small file describing it.
fn recycled(volume: &Path, start: SystemTime) -> HashMap<String, (PathBuf, PathBuf)> {
    let mut found: HashMap<String, (PathBuf, PathBuf)> = HashMap::new();
    if volume.as_os_str().is_empty() {
        return found;
    }
    let since = start - Duration::from_secs(3); // some drives keep coarse times
    // One folder per person; those of others can't be read.
    let Ok(people) = std::fs::read_dir(volume.join("$Recycle.Bin")) else { return found };
    let mut newest: HashMap<String, u64> = HashMap::new();
    for entry in people.flatten().filter_map(|p| std::fs::read_dir(p.path()).ok()).flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("$I") else { continue };
        if !entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t >= since) {
            continue;
        }
        let info = entry.path();
        let Some((when, original)) = std::fs::read(&info).ok().and_then(|b| parse_info(&b)) else { continue };
        let data = info.with_file_name(format!("$R{rest}"));
        let k = key(&original);
        if exists(&data) && newest.get(&k).is_none_or(|&t| when > t) {
            newest.insert(k.clone(), when);
            found.insert(k, (data, info));
        }
    }
    found
}

#[cfg(windows)]
/// Reads a Recycle Bin description: when it was deleted and from where.
fn parse_info(b: &[u8]) -> Option<(u64, PathBuf)> {
    let number = |at: usize| Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?));
    let name = match number(0)? {
        1 => b.get(24..)?,
        2 => b.get(28..)?, // after a length
        _ => return None,
    };
    let wide: Vec<u16> = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    (!wide.is_empty()).then(|| Some((number(16)?, from_wide(&wide).into())))?
}

/// Moves within a drive; fails rather than replacing anything.
#[cfg(target_os = "linux")]
pub fn put_back(now: &Path, before: &Path) -> io::Result<()> {
    shell::ops::put(now, before)
}

/// Moves within a drive; fails rather than replacing anything.
#[cfg(windows)]
pub fn put_back(now: &Path, before: &Path) -> io::Result<()> {
    let (a, b) = (to_wide(now), to_wide(before));
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
const NOT_SAME_DEVICE: i32 = 17;
#[cfg(target_os = "linux")]
const NOT_SAME_DEVICE: i32 = libc::EXDEV;

/// Takes an action back. What couldn't be undone is returned for another try.
pub fn run(owner: Handle, undo: Undo, flags: u32) -> (Result<String, String>, Option<Undo>) {
    let Undo { label, steps, missed } = undo;
    if steps.is_empty() {
        let why = match label {
            "delete" => "Permanently deleted files can't be brought back.".into(),
            _ => format!("The last {label} can't be undone because it replaced or merged files."),
        };
        return (Err(why), None);
    }
    let mut left = Vec::new();
    let mut problem: Option<String> = None;
    let mut remove = Vec::new();
    // Last first, in case one item was inside another.
    for step in steps.into_iter().rev() {
        let result = match &step {
            Step::Remove(path) => {
                if exists(path) {
                    remove.push(path.clone());
                }
                continue;
            }
            Step::Back { now, before } => move_back(owner, now, before, flags),
            Step::Restore { data, info, before } => restore(data, info, before),
        };
        if let Err(why) = result {
            problem.get_or_insert(why);
            left.push(step);
        }
    }
    if !remove.is_empty() {
        match shell::run_file_op(owner, FileOp::Recycle, &remove, None, flags) {
            Ok(true) => {}
            Ok(false) => drop(problem.get_or_insert("Undo was cancelled.".into())),
            Err(why) => drop(problem.get_or_insert(why)),
        }
        left.extend(remove.into_iter().filter(|p| exists(p)).map(Step::Remove));
    }
    left.reverse();
    let left = (!left.is_empty()).then_some(Undo { label, steps: left, missed });
    let result = match problem {
        Some(why) => Err(why),
        None if missed > 0 => Ok(format!("Undid the {label}, except for {missed} replaced, merged or erased")),
        None => Ok(format!("Undid the {label}")),
    };
    (result, left)
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn explain(error: io::Error, before: &Path) -> String {
    let name = name_of(before);
    match error.kind() {
        io::ErrorKind::AlreadyExists => format!("Can't undo: another \u{201C}{name}\u{201D} is there now."),
        io::ErrorKind::NotFound => format!("Can't undo: \u{201C}{name}\u{201D} or its folder is no longer there."),
        io::ErrorKind::PermissionDenied => format!("Can't undo: \u{201C}{name}\u{201D} is in use or protected."),
        _ => format!("Can't undo for \u{201C}{name}\u{201D}: {}", crate::model::plain(&error)),
    }
}

#[cfg(target_os = "linux")]
fn move_back(_: Handle, now: &Path, before: &Path, _: u32) -> Result<(), String> {
    match put_back(now, before) {
        // To another disk, which copies first.
        Err(e) if e.raw_os_error() == Some(NOT_SAME_DEVICE) => shell::move_exactly(now, before),
        other => other.map_err(|e| explain(e, before)),
    }
}

#[cfg(windows)]
fn move_back(owner: Handle, now: &Path, before: &Path, flags: u32) -> Result<(), String> {
    match put_back(now, before) {
        Err(e) if e.raw_os_error() == Some(NOT_SAME_DEVICE) => {}
        other => return other.map_err(|e| explain(e, before)),
    }
    // To another drive: Windows copies, showing progress.
    let folder = before.parent().ok_or("Can't undo that.")?;
    let landing = folder.join(now.file_name().ok_or("Can't undo that.")?);
    if exists(before) || exists(&landing) {
        return Err(explain(io::ErrorKind::AlreadyExists.into(), before));
    }
    match shell::run_file_op(owner, FileOp::Move, &[now.to_path_buf()], Some(folder), flags)? {
        true if landing != before => put_back(&landing, before).map_err(|e| explain(e, before)),
        true => Ok(()),
        false => Err("Undo was cancelled.".into()),
    }
}

fn restore(data: &Path, info: &Path, before: &Path) -> Result<(), String> {
    if !exists(data) {
        return Err(format!("\u{201C}{}\u{201D} is no longer in the {BIN}.", name_of(before)));
    }
    if let Some(folder) = before.parent() {
        std::fs::create_dir_all(folder).map_err(|e| explain(e, before))?;
    }
    #[cfg(target_os = "linux")]
    move_back(0, data, before, 0)?;
    #[cfg(windows)]
    put_back(data, before).map_err(|e| explain(e, before))?;
    let _ = std::fs::remove_file(info);
    #[cfg(windows)]
    shell::folder_changed(info.parent().unwrap_or(info));
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[path = "linux/undo_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::Shell::*;

    const QUIET: u32 = FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ledge-undo-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        // No short 8.3 names, which the Recycle Bin would expand.
        PathBuf::from(d.canonicalize().unwrap().to_string_lossy().trim_start_matches(r"\\?\"))
    }
    fn act(op: FileOp, from: &[PathBuf], to: Option<&Path>) -> Undo {
        let (result, undo) = perform(null_mut(), op, from, to, QUIET);
        assert_eq!(result, Ok(true));
        undo.unwrap()
    }
    fn text(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }
    /// Erases our own test files from the Recycle Bin.
    fn purge(under: &Path, start: SystemTime) {
        for (k, (data, info)) in recycled(&volume_of(under), start) {
            if k.starts_with(&key(under)) {
                let _ = fs::remove_file(&data).or_else(|_| fs::remove_dir_all(&data));
                let _ = fs::remove_file(info);
            }
        }
    }

    #[test]
    fn undoes_a_move() {
        let d = temp("move");
        let to = d.join("to");
        fs::create_dir_all(d.join("dir/in")).unwrap();
        fs::create_dir(&to).unwrap();
        fs::write(d.join("dir/in/x"), "x").unwrap();
        fs::write(d.join("a"), "a").unwrap();
        fs::write(d.join("b"), "new").unwrap();
        fs::write(to.join("b"), "old").unwrap();
        let undo = act(FileOp::Move, &[d.join("a"), d.join("dir"), d.join("b")], Some(&to));
        assert_eq!((undo.steps.len(), undo.missed), (2, 1));
        // Something new in the old place must survive.
        fs::write(d.join("a"), "newer").unwrap();
        let (result, left) = run(null_mut(), undo, QUIET);
        assert!(result.is_err());
        assert_eq!((text(&d.join("a")), text(&to.join("a"))), ("newer".into(), "a".into()));
        assert_eq!(text(&d.join("dir/in/x")), "x");
        // And the rest can be undone later.
        fs::remove_file(d.join("a")).unwrap();
        let (result, left) = run(null_mut(), left.unwrap(), QUIET);
        assert!(result.is_ok() && left.is_none());
        assert_eq!(text(&d.join("a")), "a");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn undoes_a_copy_and_keeps_what_was_there() {
        let start = SystemTime::now();
        let d = temp("copy");
        let to = d.join("to");
        fs::create_dir(&to).unwrap();
        fs::write(d.join("a.txt"), "a").unwrap();
        fs::write(d.join("b.txt"), "b").unwrap();
        fs::write(to.join("b.txt"), "old").unwrap();
        let undo = act(FileOp::Copy, &[d.join("a.txt"), d.join("b.txt")], Some(&to));
        assert_eq!(undo.steps, [Step::Remove(to.join("a.txt"))]);
        assert!(run(null_mut(), undo, QUIET).0.is_ok());
        assert!(!to.join("a.txt").exists() && to.join("b.txt").exists() && d.join("a.txt").exists());

        // Pasting beside the original makes a copy with a new name.
        let undo = act(FileOp::Copy, &[d.join("a.txt")], Some(&d));
        assert_eq!(fs::read_dir(&d).unwrap().count(), 4);
        assert!(run(null_mut(), undo, QUIET).0.is_ok());
        assert_eq!(fs::read_dir(&d).unwrap().count(), 3);
        assert_eq!(text(&d.join("a.txt")), "a");
        fs::remove_dir_all(&d).unwrap();
        purge(&d, start);
    }

    #[test]
    fn brings_back_deleted_files() {
        let start = SystemTime::now();
        let d = temp("bin");
        fs::create_dir_all(d.join("dir/in")).unwrap();
        fs::write(d.join("dir/in/é.txt"), "deep").unwrap();
        fs::write(d.join("a.txt"), "first").unwrap();
        let first = act(FileOp::Recycle, &[d.join("a.txt"), d.join("dir")], None);
        fs::write(d.join("a.txt"), "second").unwrap();
        let second = act(FileOp::Recycle, &[d.join("a.txt")], None);
        assert!(first.complete() && second.complete());
        // Same name deleted twice: each undo brings back its own.
        assert!(run(null_mut(), second, QUIET).0.is_ok());
        assert_eq!(text(&d.join("a.txt")), "second");
        let (result, left) = run(null_mut(), first, QUIET);
        assert!(result.is_err(), "must not replace");
        assert_eq!(text(&d.join("a.txt")), "second");
        assert_eq!(text(&d.join("dir/in/é.txt")), "deep");
        fs::remove_dir_all(&d).unwrap();
        // The folder it was in is made again.
        assert!(run(null_mut(), left.unwrap(), QUIET).0.is_ok());
        assert_eq!(text(&d.join("a.txt")), "first");
        fs::remove_dir_all(&d).unwrap();
        purge(&d, start);
    }

    #[test]
    fn same_names_and_permanent_deletes_are_not_undoable() {
        let d = temp("same");
        for n in ["x", "y", "to"] {
            fs::create_dir(d.join(n)).unwrap();
        }
        fs::write(d.join("x/a"), "1").unwrap();
        fs::write(d.join("y/a"), "2").unwrap();
        let undo = act(FileOp::Move, &[d.join("x/a"), d.join("y/a")], Some(&d.join("to")));
        assert!(!undo.possible());
        assert!(run(null_mut(), undo, QUIET).0.is_err());
        let undo = Undo { label: "delete", steps: Vec::new(), missed: 1 };
        assert!(run(null_mut(), undo, QUIET).0.unwrap_err().contains("Permanently"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn undoes_rename_and_new() {
        let start = SystemTime::now();
        let d = temp("name");
        fs::create_dir(d.join("New folder")).unwrap();
        let made = Undo::created("new folder", d.join("New folder"));
        shell::rename(&d.join("New folder"), &d.join("new FOLDER")).unwrap();
        let named = Undo::rename(d.join("New folder"), d.join("new FOLDER"));
        assert!(run(null_mut(), named, QUIET).0.is_ok());
        assert_eq!(fs::read_dir(&d).unwrap().next().unwrap().unwrap().file_name(), "New folder");
        assert!(run(null_mut(), made, QUIET).0.is_ok());
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        fs::remove_dir_all(&d).unwrap();
        purge(&d, start);
    }

    /// Needs a folder on another drive: set LEDGE_TEST_OTHER_DRIVE, for example
    /// to D:\\, and run with --ignored.
    #[test]
    #[ignore]
    fn undoes_moves_between_drives() {
        let other = std::env::var_os("LEDGE_TEST_OTHER_DRIVE").expect("LEDGE_TEST_OTHER_DRIVE");
        let to = PathBuf::from(other).join(format!("ledge-undo-test-{}", std::process::id()));
        fs::create_dir(&to).unwrap();
        let d = temp("drives");
        fs::create_dir_all(d.join("dir/in")).unwrap();
        fs::write(d.join("dir/in/x"), "x").unwrap();
        fs::write(d.join("a"), "a").unwrap();
        let undo = act(FileOp::Move, &[d.join("a"), d.join("dir")], Some(&to));
        assert!(!d.join("a").exists() && to.join("dir/in/x").exists());
        fs::write(d.join("a"), "newer").unwrap();
        let (result, left) = run(null_mut(), undo, QUIET);
        assert!(result.is_err(), "must not replace");
        assert_eq!((text(&d.join("a")), text(&to.join("a"))), ("newer".into(), "a".into()));
        assert_eq!(text(&d.join("dir/in/x")), "x");
        fs::remove_file(d.join("a")).unwrap();
        assert!(run(null_mut(), left.unwrap(), QUIET).0.is_ok());
        assert_eq!(text(&d.join("a")), "a");
        assert_eq!(fs::read_dir(&to).unwrap().count(), 0);
        fs::remove_dir(&to).unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn bad_descriptions_are_ignored() {
        assert_eq!(parse_info(&[]), None);
        assert_eq!(parse_info(&[2, 0, 0, 0, 0, 0, 0, 0, 1]), None);
        assert_eq!(parse_info(&[9; 60]), None);
    }
}
