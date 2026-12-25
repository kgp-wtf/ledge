//! What a window tells the app, and what it asks. The same on every system;
//! `window` turns the system's own messages into these.

use std::any::Any;

/// Places and sizes are in logical units, from the window's top left corner.
#[allow(dead_code)] // not every system sends all of them
pub enum Input {
    Size { w: f32, h: f32, maximized: bool },
    /// Device pixels per logical unit.
    Scale(f32),
    Focus(bool),
    Move(f32, f32),
    Leave,
    Down(f32, f32),
    Double(f32, f32),
    Up(f32, f32),
    CaptureLost,
    /// A press on the empty part of the title bar, or on the frame.
    FrameDown,
    RightDown(f32, f32),
    RightUp(f32, f32),
    MiddleUp(f32, f32),
    Back,
    Forward,
    /// One notch is 1; up is positive.
    Wheel { turns: f32, ctrl: bool },
    Key { key: u16, repeat: bool },
    /// One UTF-16 unit of typed text.
    Char(u16),
    /// Typing through an input method is starting.
    Ime,
    Timer(usize),
    Paint,
    /// Dark or light, animations or accent colours may have changed.
    ThemeChanged,
    FolderChanged(usize),
    /// Pictures are ready.
    Images,
    Event(Box<dyn Any + Send>),
    Drives,
    /// The person wants to close the window.
    Close,
    /// The session is ending.
    End,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cursor {
    Arrow,
    Text,
    SizeWe,
}

/// What a place in the window means to the window manager.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Frame {
    Client,
    Caption,
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy)]
pub struct Hooks {
    /// True if the input was used.
    pub input: fn(Input) -> bool,
    pub frame: fn(f32, f32) -> Frame,
    pub cursor: fn() -> Cursor,
    /// Advances animations. False once nothing is moving.
    pub step: fn() -> bool,
}

pub struct Start {
    pub title: &'static str,
    /// The last place and size, as `placement` gave them.
    pub size: Option<[i32; 4]>,
    pub maximized: bool,
    pub min: (f32, f32),
    pub default: (f32, f32),
}

/// Keys by their Windows numbers.
pub mod keys {
    pub const VK_BACK: u16 = 0x08;
    pub const VK_TAB: u16 = 0x09;
    pub const VK_RETURN: u16 = 0x0D;
    pub const VK_SHIFT: u16 = 0x10;
    pub const VK_CONTROL: u16 = 0x11;
    pub const VK_MENU: u16 = 0x12;
    pub const VK_ESCAPE: u16 = 0x1B;
    pub const VK_SPACE: u16 = 0x20;
    pub const VK_PRIOR: u16 = 0x21;
    pub const VK_NEXT: u16 = 0x22;
    pub const VK_END: u16 = 0x23;
    pub const VK_HOME: u16 = 0x24;
    pub const VK_LEFT: u16 = 0x25;
    pub const VK_UP: u16 = 0x26;
    pub const VK_RIGHT: u16 = 0x27;
    pub const VK_DOWN: u16 = 0x28;
    pub const VK_DELETE: u16 = 0x2E;
    pub const VK_1: u16 = 0x31;
    pub const VK_2: u16 = 0x32;
    pub const VK_A: u16 = 0x41;
    pub const VK_C: u16 = 0x43;
    pub const VK_D: u16 = 0x44;
    pub const VK_E: u16 = 0x45;
    pub const VK_F: u16 = 0x46;
    pub const VK_H: u16 = 0x48;
    pub const VK_L: u16 = 0x4C;
    pub const VK_N: u16 = 0x4E;
    pub const VK_P: u16 = 0x50;
    pub const VK_R: u16 = 0x52;
    pub const VK_T: u16 = 0x54;
    pub const VK_V: u16 = 0x56;
    pub const VK_W: u16 = 0x57;
    pub const VK_X: u16 = 0x58;
    pub const VK_Z: u16 = 0x5A;
    pub const VK_APPS: u16 = 0x5D;
    pub const VK_F2: u16 = 0x71;
    pub const VK_F3: u16 = 0x72;
    pub const VK_F4: u16 = 0x73;
    pub const VK_F5: u16 = 0x74;
    pub const VK_F10: u16 = 0x79;
}
