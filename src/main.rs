//! Ledge: a small, glass-styled file explorer.
//!
//! - `app`: state, input and commands      - `view`: draws each frame
//! - `gfx`, `theme`, `anim`: drawing, colours and motion
//! - `model`, `settings`, `input`: plain data and logic
//! - `shell`, `com`, `images`, `undo`: everything that talks to Windows

#![windows_subsystem = "windows"]

mod anim;
mod app;
mod com;
mod gfx;
mod images;
mod input;
mod model;
mod settings;
mod shell;
mod theme;
mod undo;
mod view;

fn main() {
    app::run();
}
