use super::*;
use crate::shell::tests::{other, temp};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};

fn text(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}
fn why(result: Result<PathBuf>) -> String {
    match result.unwrap_err() {
        Failure::Problem(text) => text,
        other => panic!("{other:?}"),
    }
}

#[test]
fn own_trash() {
    let d = temp("bin");
    let bins = Bins::at(d.join("data/Trash"));
    let meter = &mut Meter::new();
    let mut lies = Vec::new();
    let odd = d.join(OsStr::from_bytes(b"100% \xC3\xA9\xFF.txt"));
    for n in 0..3 {
        fs::write(&odd, n.to_string()).unwrap();
        lies.push(bins.put(&odd, meter).unwrap());
    }
    assert!(!odd.exists());
    assert_eq!(lies[1], d.join("data/Trash/files").join(OsStr::from_bytes(b"100% \xC3\xA9\xFF (2).txt")));
    let note = text(&info_of(&lies[2]).unwrap());
    let lines: Vec<_> = note.lines().collect();
    assert_eq!(lines[..2], ["[Trash Info]".to_string(), format!("Path={}", encode(&odd))]);
    assert!(lines[1].ends_with("/100%25%20%C3%A9%FF.txt"));
    let date = lines[2].strip_prefix("DeletionDate=").unwrap();
    assert!(date.len() == 19 && date.as_bytes()[10] == b'T', "{date}");
    for folder in ["data/Trash", "data/Trash/files", "data/Trash/info"] {
        assert_eq!(d.join(folder).metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }

    // A name that is taken by something without a note, and very long names.
    fs::write(d.join("data/Trash/files/x"), "lost").unwrap();
    fs::write(d.join("x"), "x").unwrap();
    assert_eq!(bins.put(&d.join("x"), meter).unwrap().file_name().unwrap(), "x (2)");
    let long = d.join("é".repeat(127));
    fs::create_dir(&long).unwrap();
    let data = bins.put(&long, meter).unwrap();
    assert!(info_of(&data).unwrap().exists() && text(&info_of(&data).unwrap()).contains(&encode(&long)));

    // The Trash itself, what is in it and what holds it stay.
    for path in [d.join("data/Trash/files/x"), d.join("data/Trash"), d.join("data"), d.join("gone")] {
        assert!(bins.put(&path, meter).is_err(), "{path:?}");
    }
    // Links go themselves.
    symlink(d.join("data"), d.join("link")).unwrap();
    let data = bins.put(&d.join("link"), meter).unwrap();
    assert!(data.symlink_metadata().unwrap().is_symlink() && d.join("data/Trash/files/x").exists());
}

#[test]
fn trash_of_other_disks() {
    let (home, disk) = (temp("bin-home"), other("bin"));
    let mut bins = Bins::at(home.join("Trash"));
    let mut one = disks::mount_of(&bins.mounts, &disk).unwrap().clone();
    // Pretends the folder is the top of a disk.
    one.point = disk.to_path_buf();
    bins.mounts.push(one);
    let meter = &mut Meter::new();
    fs::create_dir(disk.join("sub")).unwrap();
    let put = |bins: &Bins, meter: &mut Meter| {
        fs::write(disk.join("sub/a b"), "x").unwrap();
        bins.put(&disk.join("sub/a b"), meter)
    };
    let own = format!(".Trash-{}", bins.me);
    let data = put(&bins, meter).unwrap();
    assert_eq!(data, disk.join(&own).join("files/a b"));
    assert!(text(&info_of(&data).unwrap()).contains("\nPath=sub/a%20b\n"));
    assert!(why(bins.put(&data, meter)).contains("already"));
    // One for everybody counts only when it is safe.
    let shared = disk.join(".Trash");
    fs::create_dir(&shared).unwrap();
    assert!(put(&bins, meter).unwrap().starts_with(disk.join(&own)));
    fs::set_permissions(&shared, PermissionsExt::from_mode(0o1777)).unwrap();
    assert!(put(&bins, meter).unwrap().starts_with(shared.join(bins.me.to_string())));
    fs::remove_dir_all(&shared).unwrap();
    symlink(&*home, &shared).unwrap();
    assert!(put(&bins, meter).unwrap().starts_with(disk.join(&own)));
    // A link in place of our own: nothing is used, nothing is deleted.
    fs::remove_dir_all(disk.join(&own)).unwrap();
    symlink(&*home, disk.join(&own)).unwrap();
    let text = why(put(&bins, meter));
    assert!(text.contains("still where it was"), "{text}");
    assert!(disk.join("sub/a b").exists() && !home.join("files").exists());
}

/// Needs a btrfs disk with two parts of it, "one" and "two": LEDGE_TEST_BTRFS.
#[test]
#[ignore]
fn parts_of_one_disk() {
    let top = PathBuf::from(std::env::var_os("LEDGE_TEST_BTRFS").expect("LEDGE_TEST_BTRFS"));
    let bins = Bins::at(top.join("one/Trash"));
    fs::create_dir_all(top.join("two/dir")).unwrap();
    fs::write(top.join("two/dir/big"), vec![5u8; 30 << 20]).unwrap();
    assert!(std::process::Command::new("sync").arg("-f").arg(&top).status().unwrap().success());
    let free = disks::free_space(&top).unwrap();
    let data = bins.put(&top.join("two/dir"), &mut Meter::new()).unwrap();
    assert_eq!(data, top.join("one/Trash/files/dir"));
    assert!(!top.join("two/dir").exists() && data.join("big").metadata().unwrap().len() == 30 << 20);
    assert!(disks::free_space(&top).unwrap() + (20 << 20) > free, "the data was shared");
    assert!(text(&info_of(&data).unwrap()).contains(&format!("Path={}\n", encode(&top.join("two/dir")))));
    ops::move_exactly(&data, &top.join("two/dir")).unwrap();
    assert!(top.join("two/dir/big").exists() && !data.exists());
    fs::remove_dir_all(top.join("two/dir")).unwrap();
}
