//! Ledge: a small, glass-styled file explorer.
//!
//! - `app`: state, input and commands      - `view`: draws each frame
//! - `gfx`, `glass`, `theme`, `anim`: drawing, colours and motion
//! - `model`, `settings`, `quick`, `group`, `input`: plain data and logic
//! - `window`, `events`: the window itself
//! - `shell`, `com`, `images`, `undo`, `archive`, `folders`, `songs`, `update`: everything that talks to the system
//!
//! Files in `linux` stand in for the ones with the same name.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod anim;
mod app;
mod archive;
#[cfg_attr(target_os = "linux", path = "linux/com.rs")]
mod com;
mod events;
#[cfg(target_os = "linux")]
#[path = "linux/extras.rs"]
mod extras;
#[cfg_attr(target_os = "linux", path = "linux/folders.rs")]
mod folders;
#[cfg_attr(target_os = "linux", path = "linux/gfx.rs")]
mod gfx;
mod glass;
mod group;
mod images;
mod input;
mod model;
#[cfg(target_os = "linux")]
#[path = "linux/pictures.rs"]
mod pictures;
mod quick;
mod settings;
#[cfg_attr(target_os = "linux", path = "linux/shell.rs")]
mod shell;
mod songs;
mod theme;
#[cfg(target_os = "linux")]
#[path = "linux/trash.rs"]
mod trash;
mod undo;
#[cfg_attr(target_os = "linux", path = "linux/update.rs", allow(dead_code))]
mod update;
mod view;
#[cfg_attr(target_os = "linux", path = "linux/window.rs", allow(dead_code))]
mod window;

fn main() {
    // The uninstaller asks for this.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--release-folders") {
        return folders::release();
    }
    app::run();
    update::finish();
}
