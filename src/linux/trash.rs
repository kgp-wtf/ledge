//! The Trash, as freedesktop.org describes it: one in the person's own data
//! folder and one on each other disk. An item lies in "files", and a note in
//! "info" says where it was.
//!
//! What can't go to a Trash stays where it is.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::model::{clock, plain};
use crate::shell::disks::{self, Mount};
use crate::shell::ops::{self, name_of, problem, Failure, Meter, Result};
use crate::shell::{data_home, encode};

/// Where things can go. Made once for each action.
pub struct Bins {
    home: PathBuf,
    pub mounts: Vec<Mount>,
    me: u32,
}

impl Bins {
    pub fn find() -> Bins {
        Bins::at(data_home().join("Trash"))
    }

    fn at(home: PathBuf) -> Bins {
        Bins { home, mounts: disks::mounts(), me: unsafe { libc::geteuid() } }
    }

    /// Puts something in the Trash and returns where it lies now.
    pub fn put(&self, source: &Path, meter: &mut Meter) -> Result<PathBuf> {
        let cant = |e: &io::Error| ops::cant_move(source, e);
        let path = ops::real(source).map_err(|e| cant(&e))?;
        let info = path.symlink_metadata().map_err(|e| cant(&e))?;
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.home);
        let home = self.home.canonicalize().map_err(|e| no_trash(source, &plain(&e)))?;
        if path.starts_with(&home) || self.is_bin(&path) {
            return Err(problem(format!("\u{201C}{}\u{201D} is in the Trash already.", name_of(source))));
        }
        if home.starts_with(&path) {
            return Err(problem(format!("\u{201C}{}\u{201D} has the Trash itself in it.", name_of(source))));
        }
        let away = |e: &io::Error| e.raw_os_error() == Some(libc::EXDEV);
        if home.metadata().is_ok_and(|h| h.dev() == info.dev()) {
            match place(&home, &path, &path) {
                Err(e) if away(&e) => {}
                other => return other.map_err(|e| cant(&e)),
            }
        }
        // The Trash of its own disk.
        let disk = disks::mount_of(&self.mounts, &path);
        let mut why = "there is no Trash on this disk".to_string();
        if let Some(disk) = disk {
            let below = path.strip_prefix(&disk.point).unwrap_or(&path);
            match self.on_disk(&disk.point).and_then(|bin| place(&bin, &path, below)) {
                Ok(data) => return Ok(data),
                Err(e) if away(&e) => {}
                Err(e) => why = plain(&e),
            }
            // Parts of one btrfs disk look like several, but copies there share their data.
            if disks::mount_of(&self.mounts, &home).is_some_and(|h| h.device == disk.device) && disks::may_share(&path, &home) {
                return ops::carry_to(&path, &home, &|now| place(&home, now, &path), meter);
            }
        }
        Err(no_trash(source, &why))
    }

    /// Whether a path is in the Trash of a disk.
    fn is_bin(&self, path: &Path) -> bool {
        let own = format!(".Trash-{}", self.me);
        let Some(disk) = disks::mount_of(&self.mounts, path) else { return false };
        let first = path.strip_prefix(&disk.point).ok().and_then(|p| p.components().next());
        first.is_some_and(|c| c.as_os_str() == ".Trash" || c.as_os_str() == OsStr::new(&own))
    }

    /// The Trash of a disk; it is made if there is none.
    fn on_disk(&self, top: &Path) -> io::Result<PathBuf> {
        // One for everybody, made by an administrator. It must be a real folder
        // in which nobody can touch the files of others.
        let shared = top.join(".Trash");
        if shared.symlink_metadata().is_ok_and(|m| m.is_dir() && m.mode() & 0o1000 != 0) {
            if let Ok(bin) = self.own(shared.join(self.me.to_string())) {
                return Ok(bin);
            }
        }
        self.own(top.join(format!(".Trash-{}", self.me)))
    }

    /// Makes a folder unless it is there. One that belongs to someone else, or
    /// a link, could hand the files to others.
    fn own(&self, path: PathBuf) -> io::Result<PathBuf> {
        make(&path)?;
        if path.symlink_metadata()?.uid() != self.me {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(path)
    }
}

fn no_trash(source: &Path, why: &str) -> Failure {
    problem(format!("\u{201C}{}\u{201D} can't go to the Trash: {why}. It is still where it was.", name_of(source)))
}

/// A real folder that only its owner may enter.
fn make(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(_) if path.symlink_metadata().is_ok_and(|m| m.is_dir()) => Ok(()),
        other => other,
    }
}

/// Moves `now` into a Trash, with a note that it was at `was`.
fn place(bin: &Path, now: &Path, was: &Path) -> io::Result<PathBuf> {
    let (files, notes) = (bin.join("files"), bin.join("info"));
    make(&files)?;
    make(&notes)?;
    let dir = now.symlink_metadata()?.is_dir();
    let date = clock::now();
    let note = format!(
        "[Trash Info]\nPath={}\nDeletionDate={:04}-{:02}-{:02}T{:02}:{:02}:{:02}\n",
        encode(was), date.wYear, date.wMonth, date.wDay, date.wHour, date.wMinute, date.wSecond
    );
    let name = was.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    for n in 1..1_000_000 {
        // Leaves room for the ending of the note.
        let name = ops::numbered(name, dir, n, 245);
        let (data, info) = (files.join(&name), note_of(&notes, &name));
        if ops::exists(&data) {
            continue;
        }
        // The note claims the name.
        let mut file = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        match file.write_all(note.as_bytes()).and_then(|()| ops::put(now, &data)) {
            Ok(()) => return Ok(data),
            Err(e) => {
                let _ = fs::remove_file(&info);
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

fn note_of(notes: &Path, name: &OsStr) -> PathBuf {
    let mut name = name.to_owned();
    name.push(".trashinfo");
    notes.join(name)
}

/// The note that belongs to something in the Trash.
pub fn info_of(data: &Path) -> Option<PathBuf> {
    Some(note_of(&data.parent()?.parent()?.join("info"), data.file_name()?))
}

#[cfg(test)]
#[path = "trash_tests.rs"]
mod tests;
