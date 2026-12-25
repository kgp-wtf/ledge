use super::*;
use crate::shell::tests::{other, temp};
use std::fs;
use std::sync::Once;

/// Keeps test files out of the real Trash.
fn own_trash() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("XDG_DATA_HOME", std::env::temp_dir().join("ledge-test-data")));
}
fn act(op: FileOp, from: &[PathBuf], to: Option<&Path>) -> Undo {
    own_trash();
    let (result, undo) = perform(0, op, from, to, 0);
    assert_eq!(result, Ok(true));
    undo.unwrap()
}
fn text(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}
fn count(p: &Path) -> usize {
    fs::read_dir(p).unwrap().count()
}

#[test]
fn undoes_moves() {
    for far in [false, true] {
        let d = temp(&format!("undo-move{far}"));
        let to = if far { other("undo-move") } else { temp("undo-move-to") };
        fs::create_dir_all(d.join("dir/in")).unwrap();
        fs::write(d.join("dir/in/x"), "x").unwrap();
        fs::write(d.join("a"), "a").unwrap();
        fs::write(d.join("b"), "new").unwrap();
        fs::write(to.join("b"), "old").unwrap();
        let undo = act(FileOp::Move, &[d.join("a"), d.join("dir"), d.join("b")], Some(&to));
        assert_eq!((undo.steps.len(), undo.missed), (3, 0));
        assert_eq!((text(&to.join("b")), text(&to.join("b (2)"))), ("old".into(), "new".into()));
        // Something new in the old place must survive.
        fs::write(d.join("a"), "newer").unwrap();
        let (result, left) = run(0, undo, 0);
        assert!(result.unwrap_err().contains("\u{201C}a\u{201D}"));
        assert_eq!((text(&d.join("a")), text(&to.join("a"))), ("newer".into(), "a".into()));
        assert_eq!((text(&d.join("dir/in/x")), text(&d.join("b")), text(&to.join("b"))), ("x".into(), "new".into(), "old".into()));
        // And the rest can be undone later.
        fs::remove_file(d.join("a")).unwrap();
        let (result, left) = run(0, left.unwrap(), 0);
        assert!(result.is_ok() && left.is_none());
        assert_eq!((text(&d.join("a")), count(&to)), ("a".into(), 1));
    }
}

#[test]
fn undoes_copies() {
    let d = temp("undo-copy");
    let to = d.join("to");
    fs::create_dir(&to).unwrap();
    fs::write(d.join("a.txt"), "a").unwrap();
    fs::write(to.join("a.txt"), "old").unwrap();
    let undo = act(FileOp::Copy, &[d.join("a.txt"), d.join("a.txt")], Some(&to));
    assert_eq!(undo.steps, [Step::Remove(to.join("a (2).txt")), Step::Remove(to.join("a (3).txt"))]);
    assert!(run(0, undo, 0).0.is_ok());
    assert_eq!((count(&to), text(&to.join("a.txt")), text(&d.join("a.txt"))), (1, "old".into(), "a".into()));
}

#[test]
fn brings_back_deleted_files() {
    for far in [false, true] {
        let d = if far { other("undo-bin") } else { temp("undo-bin") };
        fs::create_dir_all(d.join("dir/in")).unwrap();
        fs::write(d.join("dir/in/é.txt"), "deep").unwrap();
        fs::write(d.join("a.txt"), "first").unwrap();
        let first = act(FileOp::Recycle, &[d.join("a.txt"), d.join("dir")], None);
        fs::write(d.join("a.txt"), "second").unwrap();
        let second = act(FileOp::Recycle, &[d.join("a.txt")], None);
        assert!(first.complete() && second.complete() && count(&d) == 0);
        // Same name deleted twice: each undo brings back its own.
        assert!(run(0, second, 0).0.is_ok());
        assert_eq!(text(&d.join("a.txt")), "second");
        let (result, left) = run(0, first, 0);
        assert!(result.is_err(), "must not replace");
        assert_eq!((text(&d.join("a.txt")), text(&d.join("dir/in/é.txt"))), ("second".into(), "deep".into()));
        fs::remove_dir_all(&*d).unwrap();
        // The folder it was in is made again.
        let left = left.unwrap();
        let Step::Restore { info, .. } = &left.steps[0] else { panic!() };
        let info = info.clone();
        assert!(info.exists());
        assert!(run(0, left, 0).0.is_ok());
        assert!(text(&d.join("a.txt")) == "first" && !info.exists());
    }
}

#[test]
fn undoes_rename_and_new() {
    let d = temp("undo-name");
    own_trash();
    fs::create_dir(d.join("New folder")).unwrap();
    let made = Undo::created("new folder", d.join("New folder"));
    shell::rename(&d.join("New folder"), &d.join("new FOLDER")).unwrap();
    let named = Undo::rename(d.join("New folder"), d.join("new FOLDER"));
    assert!(run(0, named, 0).0.is_ok());
    assert!(run(0, made, 0).0.is_ok());
    assert_eq!(count(&d), 0);
}

#[test]
fn deleting_for_good_says_so() {
    let d = temp("undo-delete");
    fs::write(d.join("a"), "a").unwrap();
    let undo = act(FileOp::Delete, &[d.join("a")], None);
    assert!(!undo.possible() && undo.missed == 1);
    assert!(run(0, undo, 0).0.unwrap_err().contains("Permanently"));
}
