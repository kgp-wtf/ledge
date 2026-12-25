//! Ledge: a small, glass-styled file explorer.
//!
//! - `app`: state, input and commands      - `view`: draws each frame
//! - `gfx`, `glass`, `theme`, `anim`: drawing, colours and motion
//! - `model`, `settings`, `quick`, `group`, `input`: plain data and logic
//! - `shell`, `com`, `images`, `undo`, `archive`, `folders`, `songs`, `update`: everything that talks to Windows

#![windows_subsystem = "windows"]

mod anim;
mod app;
mod archive;
mod com;
mod folders;
mod gfx;
mod glass;
mod group;
mod images;
mod input;
mod model;
mod quick;
mod settings;
mod shell;
mod songs;
mod theme;
mod undo;
mod update;
mod view;

fn main() {
    // The uninstaller asks for this.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--release-folders") {
        return folders::release();
    }
    app::run();
    update::finish();
}
