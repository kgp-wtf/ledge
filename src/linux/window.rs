//! The window on Linux: a Wayland surface that the app draws itself, title bar
//! included, and the loop that brings it input.
//!
//! Events from the desktop only change `State` and note what to tell the app.
//! The loop then calls the app with nothing borrowed, so the app may call any
//! function here while it handles an input.

use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryHandler, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers, RepeatInfo};
use smithay_client_toolkit::seat::pointer::{
    AxisScroll, CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::window::{Window, WindowConfigure, WindowDecorations, WindowHandler};
use smithay_client_toolkit::shell::xdg::{XdgShell, XdgSurface};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{AxisSource, WlPointer};
use wayland_client::protocol::wl_region::{self, WlRegion};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self as effect_manager, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::{self as effect_surface, ExtBackgroundEffectSurfaceV1},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
    zwp_text_input_v3::{self, ContentHint, ContentPurpose, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{self, XdgActivationV1};
use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::{self, OrgKdeKwinBlur},
    org_kde_kwin_blur_manager::{self, OrgKdeKwinBlurManager},
};

use crate::com::{self, Drag, Got, Transfers};
pub use crate::events::*;

/// There is only one window, so this is always the same number.
pub type Handle = usize;
const WINDOW: Handle = 1;

/// Rounding of the window's corners.
const RADIUS: f32 = 10.0;
/// How far inside the edge the window can be resized, and near a corner in
/// both directions.
const EDGE: f32 = 5.0;
const CORNER: f32 = 16.0;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// A busy folder or disk list tells the app this often at most.
const QUIET: Duration = Duration::from_millis(300);
const BLUR: &str = "org_kde_kwin_blur_manager";

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;
const MIDDLE: u32 = 0x112;

// --------------------------------------------------------------------- state

/// Marks the Wayland objects whose events are handled in this program and not
/// by the toolkit.
pub(crate) struct Mine;
/// A request to be told when the next frame may be drawn.
struct Frames(u32);

/// Things to do with nothing borrowed, in the order they happened.
pub(crate) enum Todo {
    Input(Input),
    Enter(f32, f32),
    Motion(f32, f32),
    Leave,
    Press { button: u32, serial: u32, at: (f32, f32) },
    Release { button: u32, at: (f32, f32) },
    Wheel(f32),
    Mods(Modifiers),
    Key { event: KeyEvent, repeat: bool },
    Drag(Drag),
}

#[derive(Clone, Copy, PartialEq, Default)]
struct Shape {
    maximized: bool,
    /// Edges that can be pulled: left, right, top, bottom.
    free: [bool; 4],
    round: bool,
}

struct Timer {
    id: usize,
    every: Duration,
    next: Instant,
}

/// Coasting after a flick on a touchpad.
#[derive(Default)]
struct Fling {
    recent: VecDeque<(Instant, f32)>,
    /// Turns a second, and when it last moved.
    speed: Option<(f32, Instant)>,
}

pub(crate) struct State {
    pub conn: Connection,
    pub qh: QueueHandle<State>,
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    pub compositor: CompositorState,
    shm: Shm,
    hooks: Hooks,
    pub transfers: Transfers,

    window: Window,
    min: (i32, i32),
    /// Size in logical units, and the one to go back to from maximized.
    size: (i32, i32),
    normal: (i32, i32),
    shape: Shape,
    active: bool,
    suspended: bool,
    configured: bool,
    /// The app has to hear about the size.
    resized: bool,
    scale: f32,
    told_scale: f32,
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    activation: Option<(XdgActivationV1, String)>,

    pool: Option<SlotPool>,
    buffers: Vec<Buffer>,
    buffers_for: (i32, i32),
    icon_pool: Option<(SlotPool, Buffer)>,
    kde_blur: Option<(u32, OrgKdeKwinBlurManager)>,
    effects: Option<(ExtBackgroundEffectManagerV1, bool)>,
    effect: Option<ExtBackgroundEffectSurfaceV1>,
    glass: bool,
    /// The size and rounding that the blur was last set for.
    blurred: Option<((i32, i32), bool)>,

    dirty: bool,
    /// Paint without waiting for the screen: the desktop waits for our size.
    now: bool,
    /// Between a frame and the screen being ready for the next one.
    waiting: bool,
    frame: u32,
    drawn: Instant,
    pace: Duration,
    rest: Option<Instant>,

    seat: Option<WlSeat>,
    pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    /// Of the last key or button press; the desktop wants to see it.
    pub serial: u32,
    press_serial: u32,
    buttons: u32,
    inside: bool,
    mouse: (f32, f32),
    edge: Option<ResizeEdge>,
    cursor: Option<CursorIcon>,
    captured: bool,
    /// A press on the title bar that turns into moving the window.
    grab: Option<(u32, (f32, f32))>,
    menu_press: bool,
    /// The app knows that the left button is down.
    told_down: bool,
    last_click: Option<(Instant, (f32, f32), bool)>,
    zoom: f32,
    fling: Fling,

    mods: Modifiers,
    repeat_every: Option<(Duration, Duration)>,
    repeat: Option<(KeyEvent, Instant)>,
    text_manager: Option<ZwpTextInputManagerV3>,
    text: Option<ZwpTextInputV3>,
    text_focus: bool,
    /// Where text is being typed; None outside of fields.
    text_at: Option<[i32; 3]>,
    committed: String,

    timers: Vec<Timer>,
    quiet: Vec<(Change, Instant, bool)>,
    mounts: Option<std::fs::File>,
    todo: VecDeque<Todo>,
    lost: bool,
    done: bool,
}

struct Running {
    queue: EventQueue<State>,
    state: State,
}

thread_local! {
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

/// Never call the app inside of `f`.
pub(crate) fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let run = |cell: &RefCell<Option<Running>>| Some(f(&mut cell.try_borrow_mut().ok()?.as_mut()?.state));
    RUNNING.try_with(run).ok().flatten()
}

impl State {
    pub fn surface(&self) -> &WlSurface {
        self.window.wl_surface()
    }

    pub fn push(&mut self, todo: Todo) {
        // Only the last of many movements matters.
        match (&todo, self.todo.back_mut()) {
            (Todo::Motion(..), Some(last @ Todo::Motion(..))) => *last = todo,
            (Todo::Drag(Drag::Over), Some(Todo::Drag(Drag::Over))) => {}
            _ => self.todo.push_back(todo),
        }
    }

    /// Ctrl, Shift and Alt.
    pub fn held(&self) -> (bool, bool, bool) {
        (self.mods.ctrl, self.mods.shift, self.mods.alt)
    }

    /// The next press is not the second half of a double click.
    pub fn pressed_became_drag(&mut self) {
        self.last_click = None;
    }

    pub fn pressed_serial(&self) -> Option<u32> {
        (self.buttons > 0).then_some(self.press_serial)
    }

    /// Tells the app about a change now, or a little later if it just heard.
    fn change(&mut self, what: Change) {
        if let Some(q) = self.quiet.iter_mut().find(|q| q.0 == what) {
            q.2 = true;
            return;
        }
        self.quiet.push((what, Instant::now() + QUIET, false));
        self.push(Todo::Input(what.input()));
    }

    fn set_scale(&mut self, scale: f32) {
        if scale > 0.0 && scale != self.scale {
            self.scale = scale;
            self.resized = true;
        }
    }

    fn mouse_edge(&self) -> Option<ResizeEdge> {
        let size = (self.size.0 as f32, self.size.1 as f32);
        edge_at(self.mouse, size, self.shape.free)
    }

    /// The next moment something has to happen without any event.
    fn deadline(&self) -> Option<Instant> {
        let times = [
            self.timers.iter().map(|t| t.next).min(),
            self.quiet.iter().map(|q| q.1).min(),
            self.repeat.as_ref().map(|r| r.1),
            self.fling.speed.map(|f| f.1 + Duration::from_millis(12)),
            self.rest,
            self.transfers.deadline(),
        ];
        times.into_iter().flatten().min()
    }

    /// Everything that is due, apart from the app's timers.
    fn tick(&mut self, now: Instant) {
        let mut again = Vec::new();
        self.quiet.retain_mut(|(what, until, more)| {
            if now < *until {
                return true;
            }
            if *more {
                again.push(what.input());
                (*until, *more) = (now + QUIET, false);
                return true;
            }
            false
        });
        for input in again {
            self.push(Todo::Input(input));
        }
        if let (Some((event, at)), Some((_, gap))) = (&mut self.repeat, self.repeat_every) {
            if now >= *at {
                // One at a time, so a slow frame doesn't leave a tail of them.
                *at = now + gap;
                let event = event.clone();
                self.push(Todo::Key { event, repeat: true });
            }
        }
        if let Some((speed, last)) = self.fling.speed {
            let dt = (now - last).as_secs_f32();
            if dt >= 0.012 {
                self.push(Todo::Wheel(speed * dt));
                let speed = speed * (-4.0 * dt).exp();
                self.fling.speed = (speed.abs() > 0.4).then_some((speed, now));
            }
        }
        if self.rest.is_some_and(|r| now >= r) {
            self.rest = None;
        }
    }

    fn set_cursor(&mut self, icon: CursorIcon) {
        if self.cursor != Some(icon) {
            self.cursor = Some(icon);
            if let Some(pointer) = &self.pointer {
                let _ = pointer.set_cursor(&self.conn, icon);
            }
        }
    }

    fn update_text_input(&self) {
        let Some(text) = self.text.as_ref().filter(|_| self.text_focus) else { return };
        match self.text_at {
            Some([x, y, h]) => {
                text.enable();
                text.set_content_type(ContentHint::None, ContentPurpose::Normal);
                text.set_cursor_rectangle(x, y, 1, h);
            }
            None => text.disable(),
        }
        text.commit();
    }

    /// Sets the blurred area to exactly what the window covers.
    fn update_blur(&mut self) {
        let want = (self.size, self.shape.round);
        if !self.glass || self.blurred == Some(want) {
            return;
        }
        let region = self.compositor.wl_compositor().create_region(&self.qh, Mine);
        for [x, y, w, h] in covered(self.size.0, self.size.1, if self.shape.round { RADIUS } else { 0.0 }) {
            region.add(x, y, w, h);
        }
        let surface = self.window.wl_surface();
        if let Some((manager, true)) = &self.effects {
            let effect = self.effect.get_or_insert_with(|| manager.get_background_effect(surface, &self.qh, Mine));
            effect.set_blur_region(Some(&region));
            self.blurred = Some(want);
        } else if let Some((_, manager)) = &self.kde_blur {
            let blur = manager.create(surface, &self.qh, Mine);
            blur.set_region(Some(&region));
            blur.commit();
            blur.release();
            self.blurred = Some(want);
        }
        region.destroy();
    }

    fn can_blur(&self) -> bool {
        self.kde_blur.is_some() || matches!(self.effects, Some((_, true)))
    }

    fn blur_changed(&mut self) {
        self.blurred = None;
        self.dirty = true;
        if self.configured {
            self.push(Todo::Input(Input::ThemeChanged));
        }
    }

    fn show(&mut self, w: i32, h: i32, pixels: &[u32]) -> Option<()> {
        let count = (w.max(0) as usize) * (h.max(0) as usize);
        if count == 0 || pixels.len() < count || !self.configured {
            return None;
        }
        if self.buffers_for != (w, h) {
            self.buffers.clear();
            self.buffers_for = (w, h);
        }
        // After shrinking a lot, give the memory back.
        if self.pool.as_ref().is_some_and(|p| p.len() > count * 4 * 8 + (4 << 20)) {
            self.buffers.clear();
            self.pool = None;
        }
        if self.pool.is_none() {
            self.pool = SlotPool::new(count * 4 * 2, &self.shm).ok();
        }
        let pool = self.pool.as_mut()?;
        let free = self.buffers.iter().position(|b| b.canvas(pool).is_some());
        let at = match free {
            Some(at) => at,
            None => {
                let new = pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888).ok()?.0;
                self.buffers.push(new);
                self.buffers.len() - 1
            }
        };
        let canvas = &mut self.buffers[at].canvas(pool)?[..count * 4];
        // Safe: any four bytes are a pixel, and there are `count` of them.
        canvas.copy_from_slice(unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast(), count * 4) });
        if self.shape.round {
            round_corners(canvas, w as usize, h as usize, RADIUS * w as f32 / self.size.0 as f32);
        }
        self.update_blur();
        let surface = self.window.wl_surface();
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(self.size.0, self.size.1);
        } else {
            // A size that isn't a multiple of the scale would be an error.
            let scale = self.scale.round() as i32;
            surface.set_buffer_scale(if w % scale == 0 && h % scale == 0 { scale } else { 1 });
        }
        self.window.xdg_surface().set_window_geometry(0, 0, self.size.0, self.size.1);
        self.frame = self.frame.wrapping_add(1);
        surface.frame(&self.qh, Frames(self.frame));
        self.buffers[at].attach_to(surface).ok()?;
        if surface.version() >= 4 {
            surface.damage_buffer(0, 0, w, h);
        } else {
            surface.damage(0, 0, i32::MAX, i32::MAX);
        }
        surface.commit();
        if let Some((activation, token)) = self.activation.take() {
            activation.activate(token, self.window.wl_surface());
            activation.destroy();
        }
        self.waiting = true;
        Some(())
    }

    /// The picture that follows the pointer while files are dragged.
    pub fn draw_drag_icon(&mut self, surface: &WlSurface, files: usize) {
        let scale = self.scale.ceil().max(1.0) as i32;
        let (w, h, pixels) = drag_picture(files, scale);
        let Ok(mut pool) = SlotPool::new(pixels.len(), &self.shm) else { return };
        let Ok((buffer, canvas)) = pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else { return };
        canvas[..pixels.len()].copy_from_slice(&pixels);
        surface.set_buffer_scale(scale);
        if buffer.attach_to(surface).is_ok() {
            surface.damage(0, 0, i32::MAX, i32::MAX);
            surface.commit();
            self.icon_pool = Some((pool, buffer));
        }
    }

    fn use_seat(&mut self, seat: &WlSeat) -> bool {
        if self.seat.is_none() {
            self.seat = Some(seat.clone());
            let manager = self.transfers.manager.as_ref();
            self.transfers.device = manager.map(|m| m.get_data_device(seat, &self.qh, Mine));
            self.text = self.text_manager.as_ref().map(|m| m.get_text_input(seat, &self.qh, Mine));
        }
        self.seat.as_ref() == Some(seat)
    }
}

// ------------------------------------------------------------ small geometry

/// The edge or corner to resize by at a point, if any.
fn edge_at(p: (f32, f32), size: (f32, f32), free: [bool; 4]) -> Option<ResizeEdge> {
    let [left, right, top, bottom] = free;
    if p.0 < 0.0 || p.1 < 0.0 || p.0 > size.0 || p.1 > size.1 {
        return None;
    }
    let within = |d: f32| (left && p.0 < d, right && p.0 >= size.0 - d, top && p.1 < d, bottom && p.1 >= size.1 - d);
    let (l, r, t, b) = within(EDGE);
    if !(l || r || t || b) {
        return None;
    }
    let (cl, cr, ct, cb) = within(CORNER);
    Some(match (cl, cr, ct, cb) {
        (true, _, true, _) => ResizeEdge::TopLeft,
        (true, _, _, true) => ResizeEdge::BottomLeft,
        (_, true, true, _) => ResizeEdge::TopRight,
        (_, true, _, true) => ResizeEdge::BottomRight,
        _ if l => ResizeEdge::Left,
        _ if r => ResizeEdge::Right,
        _ if t => ResizeEdge::Top,
        _ => ResizeEdge::Bottom,
    })
}

fn edge_cursor(edge: ResizeEdge) -> CursorIcon {
    match edge {
        ResizeEdge::Left => CursorIcon::WResize,
        ResizeEdge::Right => CursorIcon::EResize,
        ResizeEdge::Top => CursorIcon::NResize,
        ResizeEdge::Bottom => CursorIcon::SResize,
        ResizeEdge::TopLeft => CursorIcon::NwResize,
        ResizeEdge::TopRight => CursorIcon::NeResize,
        ResizeEdge::BottomLeft => CursorIcon::SwResize,
        _ => CursorIcon::SeResize,
    }
}

/// How far a rounded corner cuts into a row, `y` from the top.
fn inset(y: i32, radius: f32) -> i32 {
    let up = radius - y as f32 - 0.5;
    (radius - (radius * radius - up * up).max(0.0).sqrt()).ceil() as i32
}

/// Rectangles that together cover a window with rounded corners.
fn covered(w: i32, h: i32, radius: f32) -> Vec<[i32; 4]> {
    let rows = (radius.ceil() as i32).min(h / 2);
    let mut out = vec![[0, rows, w, h - 2 * rows]];
    for y in 0..rows {
        let x = inset(y, radius);
        out.push([x, y, w - 2 * x, 1]);
        out.push([x, h - 1 - y, w - 2 * x, 1]);
    }
    out
}

/// Makes the corners of premultiplied pixels transparent, with smooth edges.
fn round_corners(pixels: &mut [u8], w: usize, h: usize, radius: f32) {
    let n = (radius.ceil() as usize).min(w / 2).min(h / 2);
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (radius - x as f32 - 0.5, radius - y as f32 - 0.5);
            let cover = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
            if cover >= 1.0 {
                break; // the rest of the row is inside
            }
            let cover = (cover * 256.0) as u32;
            for (x, y) in [(x, y), (w - 1 - x, y), (x, h - 1 - y), (w - 1 - x, h - 1 - y)] {
                let at = (y * w + x) * 4;
                for c in &mut pixels[at..at + 4] {
                    *c = (*c as u32 * cover / 256) as u8;
                }
            }
        }
    }
}

/// One sheet of paper, or two for several files. Starts a little below and to
/// the right of the pointer, so that the target stays visible.
fn drag_picture(files: usize, scale: i32) -> (i32, i32, Vec<u8>) {
    let (w, h) = (56 * scale, 64 * scale);
    let mut out = vec![0u8; (w * h * 4) as usize];
    let mut sheet = |x: f32, y: f32| {
        let (hw, hh, r) = (14.0, 18.0, 4.0);
        for (i, p) in out.chunks_exact_mut(4).enumerate() {
            let px = ((i as i32 % w) as f32 + 0.5) / scale as f32 - x - hw;
            let py = ((i as i32 / w) as f32 + 0.5) / scale as f32 - y - hh;
            let (qx, qy) = (px.abs() - hw + r, py.abs() - hh + r);
            let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
            let cover = (0.5 - d * scale as f32).clamp(0.0, 1.0) * 0.92;
            // Blue outline, white paper; blue, green, red.
            let line = (d + 1.5).clamp(0.0, 1.0);
            let color = [250.0, 250.0 - 100.0 * line, 250.0 - 190.0 * line, 255.0];
            for (c, to) in p.iter_mut().zip(color) {
                *c = (*c as f32 * (1.0 - cover) + to * cover) as u8;
            }
        }
    };
    if files > 1 {
        sheet(20.0, 18.0);
    }
    sheet(14.0, 12.0);
    (w, h, out)
}

/// Notches turned, up being positive.
fn turns(v: &AxisScroll, source: Option<AxisSource>) -> f32 {
    let turned = if v.value120 != 0 {
        v.value120 as f32 / 120.0
    } else if v.discrete != 0 {
        v.discrete as f32
    } else {
        match source {
            // Moves the list about as far as the fingers.
            Some(AxisSource::Finger | AxisSource::Continuous) => v.absolute as f32 / 100.0,
            _ => v.absolute as f32 / 10.0,
        }
    };
    -turned
}

// ---------------------------------------------------------------------- keys

/// The Windows number of a key, from its symbol; for layouts without Latin
/// letters, from where the key is on a US keyboard.
fn virtual_key(sym: u32, code: u32) -> Option<u16> {
    let found = match sym {
        0x61..=0x7A => sym - 0x20,
        0x41..=0x5A | 0x30..=0x39 | 0x20 => sym,
        0xFFBE..=0xFFD5 => sym - 0xFFBE + 0x70, // F1 to F24
        0xFFB0..=0xFFB9 => sym - 0xFFB0 + 0x60, // number pad
        0xFF08 => 0x08,
        0xFF09 | 0xFE20 | 0xFF89 => 0x09,
        0xFF0D | 0xFF8D => 0x0D,
        0xFF1B => 0x1B,
        0xFF50 | 0xFF95 => 0x24,
        0xFF51 | 0xFF96 => 0x25,
        0xFF52 | 0xFF97 => 0x26,
        0xFF53 | 0xFF98 => 0x27,
        0xFF54 | 0xFF99 => 0x28,
        0xFF55 | 0xFF9A => 0x21,
        0xFF56 | 0xFF9B => 0x22,
        0xFF57 | 0xFF9C => 0x23,
        0xFF63 | 0xFF9E => 0x2D,
        0xFFFF | 0xFF9F => 0x2E,
        0xFF67 => 0x5D,
        0xFFAA => 0x6A,
        0xFFAB => 0x6B,
        0xFFAD => 0x6D,
        0xFFAE | 0xFFAC => 0x6E,
        0xFFAF => 0x6F,
        0xFFE1 | 0xFFE2 => 0x10,
        0xFFE3 | 0xFFE4 => 0x11,
        0xFFE7..=0xFFEA => 0x12,
        0xFFEB | 0xFFEC => 0x5B,
        0xFE00..=0xFFFF if !(0xFE50..=0xFE93).contains(&sym) => return None,
        _ => return by_place(sym, code),
    };
    Some(found as u16)
}

fn by_place(sym: u32, code: u32) -> Option<u16> {
    // The number row, also where it needs Shift for numbers.
    if (2..=11).contains(&code) {
        return Some(if code == 11 { 0x30 } else { 0x2F + code as u16 });
    }
    let mark = |c: u8| {
        Some(match c {
            b';' | b':' => 0xBA,
            b'=' | b'+' => 0xBB,
            b',' | b'<' => 0xBC,
            b'-' | b'_' => 0xBD,
            b'.' | b'>' => 0xBE,
            b'/' | b'?' => 0xBF,
            b'`' | b'~' => 0xC0,
            b'[' | b'{' => 0xDB,
            b'\\' | b'|' => 0xDC,
            b']' | b'}' => 0xDD,
            b'\'' | b'"' => 0xDE,
            _ => return None,
        })
    };
    if let Some(key) = u8::try_from(sym).ok().and_then(mark) {
        return Some(key);
    }
    let rows: [(u32, &[u8]); 4] = [(12, b"-="), (16, b"QWERTYUIOP[]"), (30, b"ASDFGHJKL;'`"), (43, b"\\ZXCVBNM,./")];
    let (first, row) = rows.iter().rev().find(|r| code >= r.0)?;
    let c = *row.get((code - first) as usize)?;
    if c.is_ascii_uppercase() { Some(c as u16) } else { mark(c) }
}

/// Keys that do nothing by themselves don't repeat.
fn repeats(sym: u32) -> bool {
    !matches!(sym, 0xFFE1..=0xFFEE | 0xFE01..=0xFE13 | 0xFF7E | 0xFF7F | 0xFF14 | 0xFF20)
}

/// The text of a key as Windows would send it.
fn typed(event: &KeyEvent, mods: &Modifiers) -> Vec<u16> {
    // Delete gives a character on Linux only.
    if (mods.alt && !mods.ctrl) || mods.logo || matches!(event.keysym.raw(), 0xFFFF | 0xFF9F) {
        return Vec::new();
    }
    event.utf8.as_deref().unwrap_or("").encode_utf16().filter(|u| *u != 0).collect()
}

// ------------------------------------------------------------ opening, closing

pub fn open(start: Start, hooks: Hooks) -> Option<Handle> {
    let result = create(start, hooks);
    if let Err(problem) = &result {
        eprintln!("ledge: cannot open a window: {problem}");
    }
    result.ok()
}

fn create(start: Start, hooks: Hooks) -> Result<Handle, String> {
    let conn = Connection::connect_to_env().map_err(|_| "no Wayland desktop found (is WAYLAND_DISPLAY set?)")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let missing = |what: &str| format!("the desktop does not offer {what}");
    let compositor = CompositorState::bind(&globals, &qh).map_err(|_| missing("wl_compositor"))?;
    let shell = XdgShell::bind(&globals, &qh).map_err(|_| missing("xdg_wm_base"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|_| missing("wl_shm"))?;

    let surface = compositor.create_surface(&qh);
    let viewporter = globals.bind::<WpViewporter, _, _>(&qh, 1..=1, Mine).ok();
    let viewport = viewporter.map(|v| v.get_viewport(&surface, &qh, Mine));
    // Without a viewport a buffer of a fractional size can't be shown.
    let fractional = globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, Mine).ok();
    let fractional = fractional.filter(|_| viewport.is_some());
    let fractional = fractional.map(|f| f.get_fractional_scale(&surface, &qh, Mine));

    let window = shell.create_window(surface, WindowDecorations::RequestClient, &qh);
    let min = (start.min.0.ceil() as i32, start.min.1.ceil() as i32);
    window.set_title(start.title);
    window.set_app_id("ledge");
    window.set_min_size(Some((min.0 as u32, min.1 as u32)));
    let saved = start.size.map(|s| (s[2], s[3])).filter(|s| s.0 >= min.0 && s.1 >= min.1);
    let normal = saved.unwrap_or((start.default.0 as i32, start.default.1 as i32));
    if start.maximized {
        window.set_maximized();
    }
    window.commit();

    // Given by whoever started us, so that the window may come to the front.
    // Programs started from here must not use it again.
    let token = std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|t| !t.is_empty());
    std::env::remove_var("XDG_ACTIVATION_TOKEN");
    let activation = globals.bind::<XdgActivationV1, _, _>(&qh, 1..=1, Mine).ok().zip(token);

    let kde_blur = globals.contents().with_list(|l| l.iter().find(|g| g.interface == BLUR).map(|g| g.name));
    let kde_blur = kde_blur.map(|name| (name, globals.registry().bind(name, 1, &qh, Mine)));
    let effects = globals.bind::<ExtBackgroundEffectManagerV1, _, _>(&qh, 1..=1, Mine).ok();
    let transfers = Transfers::new(globals.bind(&qh, 1..=3, Mine).ok());

    let mut state = State {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        text_manager: globals.bind(&qh, 1..=1, Mine).ok(),
        conn,
        qh,
        compositor,
        shm,
        hooks,
        transfers,
        window,
        min,
        size: normal,
        normal,
        shape: Shape::default(),
        active: false,
        suspended: false,
        configured: false,
        resized: true,
        scale: 1.0,
        told_scale: 1.0,
        fractional,
        viewport,
        activation,
        pool: None,
        buffers: Vec::new(),
        buffers_for: (0, 0),
        icon_pool: None,
        kde_blur,
        effects: effects.map(|e| (e, false)),
        effect: None,
        glass: false,
        blurred: None,
        dirty: true,
        now: true,
        waiting: false,
        frame: 0,
        drawn: Instant::now(),
        pace: Duration::ZERO,
        rest: None,
        seat: None,
        pointer: None,
        keyboard: None,
        serial: 0,
        press_serial: 0,
        buttons: 0,
        inside: false,
        mouse: (-1.0, -1.0),
        edge: None,
        cursor: None,
        captured: false,
        grab: None,
        menu_press: false,
        told_down: false,
        last_click: None,
        zoom: 0.0,
        fling: Fling::default(),
        mods: Modifiers::default(),
        repeat_every: Some((Duration::from_millis(600), Duration::from_millis(40))),
        repeat: None,
        text: None,
        text_focus: false,
        text_at: None,
        committed: String::new(),
        timers: Vec::new(),
        quiet: Vec::new(),
        mounts: std::fs::File::open("/proc/self/mountinfo").ok(),
        todo: VecDeque::new(),
        lost: false,
        done: false,
    };
    // Now the screens are known, and after the first answer also our size.
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    // The toolkit only mentions seats that have a mouse or keyboard by now.
    if let Some(seat) = state.seats.seats().next() {
        state.use_seat(&seat);
    }
    while !state.configured {
        queue.blocking_dispatch(&mut state).map_err(|e| e.to_string())?;
    }
    if state.scale == 1.0 {
        state.scale = state.guess_scale();
    }
    state.told_scale = state.scale;
    RUNNING.with(|cell| *cell.borrow_mut() = Some(Running { queue, state }));
    wake_fd();
    watch_signals();
    watch_theme();
    Ok(WINDOW)
}

impl State {
    /// Some desktops tell the scale only once the window is on a screen. With
    /// one screen there is no doubt, and the first frame is already sharp.
    fn guess_scale(&self) -> f32 {
        let mut screens = self.outputs.outputs();
        let (Some(only), None) = (screens.next(), screens.next()) else { return self.scale };
        let Some(info) = self.outputs.info(&only) else { return self.scale };
        if self.fractional.is_none() {
            return info.scale_factor.max(1) as f32;
        }
        let mode = info.modes.iter().find(|m| m.current).map(|m| m.dimensions.0.max(m.dimensions.1));
        let logical = info.logical_size.map(|s| s.0.max(s.1));
        match (mode, logical) {
            (Some(mode), Some(logical)) if mode > 0 && logical > 0 => {
                // The desktop counts in steps of 1/120.
                ((mode as f32 / logical as f32 * 120.0).round() / 120.0).clamp(0.5, 8.0)
            }
            _ => self.scale,
        }
    }
}

/// Shows the window and serves it until `destroy`.
pub fn run(_: Handle) {
    while !with(|s| s.done || s.lost).unwrap_or(true) {
        turn(false, None);
    }
    if with(|s| s.lost && !s.done).unwrap_or(false) {
        // The desktop is gone; let the app save what it wants to keep.
        send(Input::End);
    }
    // Taken out first: closing may still run code that looks for the window.
    let old = RUNNING.with(|cell| cell.borrow_mut().take());
    drop(old);
}

fn hooks() -> Option<Hooks> {
    with(|s| s.hooks)
}

fn send(input: Input) -> bool {
    hooks().is_some_and(|h| (h.input)(input))
}

/// One round of the loop. While a question is open (`modal`) the window still
/// draws, but doesn't listen.
fn turn(modal: bool, until: Option<Instant>) {
    receive();
    let start = Instant::now();
    with(|s| s.tick(start));
    while let Some(todo) = with(|s| s.todo.pop_front()).flatten() {
        handle(todo, modal);
        if with(|s| s.done).unwrap_or(true) {
            return;
        }
    }
    loop {
        // Looked up one by one, as each may add or remove others.
        let due = with(|s| {
            let timer = s.timers.iter_mut().find(|t| t.next <= start)?;
            timer.next = Instant::now().max(start + Duration::from_millis(1)) + timer.every;
            Some(timer.id)
        });
        let Some(id) = due.flatten() else { break };
        send(Input::Timer(id));
    }
    if with(|s| s.done).unwrap_or(true) {
        return;
    }
    show_size();
    animate();
    point();
    wait(until);
}

/// Tells the app about a new size or scale.
fn show_size() {
    let news = with(|s| {
        if !std::mem::take(&mut s.resized) {
            return None;
        }
        s.now = true;
        s.dirty = true;
        let scale = (s.told_scale != s.scale).then_some(s.scale);
        s.told_scale = s.scale;
        Some((scale, s.size, s.shape.maximized))
    });
    let Some((scale, (w, h), maximized)) = news.flatten() else { return };
    if let Some(scale) = scale {
        send(Input::Scale(scale));
    }
    send(Input::Size { w: w as f32, h: h as f32, maximized });
}

/// Moves the app's animations and draws, once for every refresh of the screen.
fn animate() {
    let Some(hooks) = hooks() else { return };
    let start = Instant::now();
    let ready = with(|s| {
        if !s.waiting && !s.now && s.drawn.elapsed() < s.pace {
            s.rest = Some(s.drawn + s.pace);
        }
        !s.waiting && s.rest.is_none()
    });
    let moving = ready == Some(true) && (hooks.step)();
    let paint = with(|s| {
        let paint = s.now || (ready == Some(true) && (s.dirty || moving));
        if paint {
            (s.now, s.dirty) = (false, false);
        }
        paint.then_some(s.frame)
    });
    let Some(before) = paint.flatten() else { return };
    (hooks.input)(Input::Paint);
    with(|s| {
        // Fast screens skip refreshes: up to about 144 frames a second, and no
        // fewer than 75 when a big window is slow to draw, which leaves the
        // processor time to rest.
        let (least, most) = (Duration::from_micros(6500), Duration::from_micros(12500));
        s.drawn = start;
        s.pace = (start.elapsed() * 4).clamp(least, most);
        if s.frame == before && moving {
            // Nothing was shown, so the screen won't call back.
            s.dirty = true;
            s.rest = Some(start + Duration::from_millis(15));
        }
    });
}

/// Keeps the pointer's shape up to date.
fn point() {
    let shape = with(|s| (s.inside && s.pointer.is_some()).then_some((s.hooks, s.edge)));
    let Some((hooks, edge)) = shape.flatten() else { return };
    let icon = match edge {
        Some(edge) => edge_cursor(edge),
        None => match (hooks.cursor)() {
            Cursor::Arrow => CursorIcon::Default,
            Cursor::Text => CursorIcon::Text,
            Cursor::SizeWe => CursorIcon::EwResize,
        },
    };
    with(|s| s.set_cursor(icon));
}

/// Collects what threads, folders and signals have left for us.
fn receive() {
    let news = take_changes();
    let posted = POSTED.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default();
    let images = IMAGES.swap(false, Ordering::AcqRel);
    let quit = QUIT.swap(false, Ordering::AcqRel);
    with(|s| {
        for change in news {
            s.change(change);
        }
        s.todo.extend(posted.into_iter().map(|e| Todo::Input(Input::Event(e))));
        if images {
            s.push(Todo::Input(Input::Images));
        }
        if s.transfers.progress() {
            s.push(Todo::Drag(Drag::Over));
        }
        if quit {
            s.lost = true;
        }
    });
}

/// Sleeps until something happens, and takes in what the desktop sent.
fn wait(until: Option<Instant>) {
    let prepared = RUNNING.with(|cell| {
        let mut cell = cell.try_borrow_mut().ok()?;
        let Running { queue, state } = cell.as_mut()?;
        let guard = loop {
            if queue.dispatch_pending(state).is_err() {
                state.lost = true;
                return None;
            }
            if let Some(guard) = queue.prepare_read() {
                break guard;
            }
        };
        let mut events = libc::POLLIN;
        match state.conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => events |= libc::POLLOUT,
            Err(_) => {
                state.lost = true;
                return None;
            }
            Ok(()) => {}
        }
        let entry = |fd: RawFd, events| libc::pollfd { fd, events, revents: 0 };
        let mounts = state.mounts.as_ref().map_or(-1, |m| m.as_raw_fd());
        let mut fds = vec![
            entry(guard.connection_fd().as_raw_fd(), events),
            entry(wake_fd(), libc::POLLIN),
            entry(folders_fd(), libc::POLLIN),
            entry(mounts, libc::POLLPRI),
        ];
        state.transfers.poll(&mut fds);
        // The list scrolls while files are held near its edge.
        let scroll = state.transfers.hovering().then(|| Instant::now() + Duration::from_millis(60));
        let at = [until, state.deadline(), scroll].into_iter().flatten().min();
        let busy = !state.todo.is_empty() || state.resized || state.now || state.lost;
        let painting = state.dirty && !state.waiting && state.rest.is_none();
        let ms = match at {
            _ if busy || painting => 0,
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32
            }
            None => -1,
        };
        Some((guard, fds, ms, scroll))
    });
    let Some((guard, mut fds, ms, scroll)) = prepared else { return };
    // Safe: the list is ours and lives through the call.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };

    let mut lost = false;
    if fds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
        lost = match guard.read() {
            Ok(_) => false,
            Err(WaylandError::Io(e)) => e.kind() != std::io::ErrorKind::WouldBlock,
            Err(_) => true,
        };
    } else {
        drop(guard);
    }
    if fds[1].revents != 0 {
        let mut count = [0u8; 8];
        unsafe { libc::read(wake_fd(), count.as_mut_ptr().cast(), 8) };
    }
    RUNNING.with(|cell| {
        let Ok(mut cell) = cell.try_borrow_mut() else { return };
        let Some(Running { queue, state }) = cell.as_mut() else { return };
        state.lost |= queue.dispatch_pending(state).is_err() || lost;
        if state.lost {
            if let Some(error) = state.conn.protocol_error() {
                eprintln!("ledge: the desktop closed the window: {error}");
            }
        }
        if fds[3].revents != 0 {
            state.change(Change::Drives);
        }
        if scroll.is_some_and(|at| Instant::now() >= at) {
            state.push(Todo::Drag(Drag::Over));
        }
    });
}

// --------------------------------------------------------------------- input

fn near(a: (f32, f32), b: (f32, f32), d: f32) -> bool {
    (a.0 - b.0).abs() <= d && (a.1 - b.1).abs() <= d
}

fn handle(todo: Todo, modal: bool) {
    match todo {
        Todo::Input(Input::Close) if modal => {}
        Todo::Input(input) => {
            send(input);
        }
        Todo::Drag(step) => com::drag(step),
        Todo::Mods(mods) => {
            with(|s| s.mods = mods);
        }
        Todo::Leave => {
            let held = with(|s| {
                (s.inside, s.edge, s.grab, s.cursor) = (false, None, None, None);
                s.told_down = false;
                std::mem::take(&mut s.captured)
            });
            if held == Some(true) {
                send(Input::CaptureLost);
            }
            send(Input::Leave);
        }
        Todo::Enter(x, y) => {
            with(|s| s.inside = true);
            moved((x, y), modal);
        }
        Todo::Motion(x, y) => moved((x, y), modal),
        _ if modal => {}
        Todo::Press { button, serial, at } => pressed(button, serial, at),
        Todo::Release { button, at } => released(button, at),
        Todo::Wheel(turns) => wheel(turns),
        Todo::Key { event, repeat } => key(event, repeat),
    }
}

fn moved(at: (f32, f32), modal: bool) {
    let send_as = with(|s| {
        s.mouse = at;
        if let Some((serial, from)) = s.grab {
            if !near(at, from, 3.0) {
                s.grab = None;
                if let Some(seat) = &s.seat {
                    s.window.move_(seat, serial);
                }
            }
            return None;
        }
        // While a button is down the pointer belongs to what was pressed.
        let edge = if s.buttons == 0 { s.mouse_edge() } else { None };
        let was = std::mem::replace(&mut s.edge, edge);
        match (was, edge) {
            (_, None) => Some(Input::Move(at.0, at.1)),
            (None, Some(_)) => Some(Input::Leave),
            _ => None,
        }
    });
    if let (Some(input), false) = (send_as.flatten(), modal) {
        send(input);
    }
}

fn pressed(button: u32, serial: u32, at: (f32, f32)) {
    let Some(hooks) = hooks() else { return };
    let edge = with(|s| {
        s.mouse = at;
        s.fling.speed = None;
        s.mouse_edge()
    });
    if let (Some(edge), LEFT) = (edge.flatten(), button) {
        send(Input::FrameDown);
        with(|s| {
            if let Some(seat) = &s.seat {
                s.window.resize(seat, serial, edge);
            }
        });
        return;
    }
    if button != LEFT && button != RIGHT {
        return;
    }
    let caption = (hooks.frame)(at.0, at.1) == Frame::Caption;
    if caption {
        send(Input::FrameDown);
    }
    if button == RIGHT {
        with(|s| s.menu_press = caption);
        if caption {
            with(|s| {
                if let Some(seat) = &s.seat {
                    s.window.show_window_menu(seat, serial, (at.0 as i32, at.1 as i32));
                }
            });
        } else {
            send(Input::RightDown(at.0, at.1));
        }
        return;
    }
    let double = with(|s| {
        let last = s.last_click.take();
        let double = last.is_some_and(|(t, p, c)| t.elapsed() < DOUBLE_CLICK && near(p, at, 4.0) && c == caption);
        if !double {
            s.last_click = Some((Instant::now(), at, caption));
        }
        s.told_down = !caption;
        double
    })
    .unwrap_or(false);
    match (caption, double) {
        (true, true) => toggle_maximize(WINDOW),
        (true, false) => {
            with(|s| s.grab = Some((serial, at)));
        }
        (false, true) => {
            send(Input::Double(at.0, at.1));
        }
        (false, false) => {
            send(Input::Down(at.0, at.1));
        }
    }
}

fn released(button: u32, at: (f32, f32)) {
    let quiet = with(|s| {
        s.mouse = at;
        match button {
            LEFT => {
                s.grab = None;
                !std::mem::take(&mut s.told_down)
            }
            RIGHT => std::mem::take(&mut s.menu_press),
            _ => false,
        }
    });
    if quiet == Some(true) {
        return;
    }
    let (x, y) = at;
    send(match button {
        LEFT => Input::Up(x, y),
        RIGHT => Input::RightUp(x, y),
        MIDDLE => Input::MiddleUp(x, y),
        0x113 | 0x116 => Input::Back,
        0x114 | 0x115 => Input::Forward,
        _ => return,
    });
}

fn wheel(turns: f32) {
    let input = with(|s| {
        let ctrl = s.mods.ctrl;
        if !ctrl {
            s.zoom = 0.0;
            return Some(Input::Wheel { turns, ctrl });
        }
        // Zooming goes in steps, which the tiny ones of a touchpad would miss.
        s.fling.speed = None;
        s.zoom += turns;
        let ready = s.zoom.abs() >= 0.25;
        ready.then(|| Input::Wheel { turns: std::mem::take(&mut s.zoom), ctrl })
    });
    if let Some(input) = input.flatten() {
        send(input);
    }
}

fn key(event: KeyEvent, repeat: bool) {
    let key = virtual_key(event.keysym.raw(), event.raw_code);
    let used = key.is_some_and(|key| send(Input::Key { key, repeat }));
    let Some(mods) = with(|s| {
        s.fling.speed = None;
        s.mods
    }) else {
        return;
    };
    if key == Some(0x73) && mods.alt && !used {
        send(Input::Close); // Alt+F4, where the desktop leaves it to us
        return;
    }
    for unit in typed(&event, &mods) {
        send(Input::Char(unit));
    }
}

// ------------------------------------------------------------- the window API

pub fn destroy(_: Handle) {
    with(|s| s.done = true);
}

/// Asks the app to close, as the desktop's own menu does.
pub fn close(_: Handle) {
    with(|s| s.push(Todo::Input(Input::Close)));
}

pub fn redraw(_: Handle) {
    with(|s| s.dirty = true);
}

/// Comes again every `ms` until `kill_timer`. Setting it again starts anew.
pub fn set_timer(_: Handle, id: usize, ms: u32) {
    let every = Duration::from_millis(ms.max(10) as u64);
    with(|s| {
        s.timers.retain(|t| t.id != id);
        s.timers.push(Timer { id, every, next: Instant::now() + every });
    });
}

pub fn kill_timer(_: Handle, id: usize) {
    with(|s| s.timers.retain(|t| t.id != id));
}

/// Wayland sends the pointer to the window by itself while a button is down.
/// This only makes sure that the app hears when that ends early.
pub fn capture(_: Handle) {
    with(|s| s.captured = s.buttons > 0);
}

pub fn release(_: Handle) {
    with(|s| s.captured = false);
}

pub fn title(_: Handle, text: &str) {
    with(|s| s.window.set_title(text));
}

pub fn minimize(_: Handle) {
    with(|s| s.window.set_minimized());
}

pub fn toggle_maximize(_: Handle) {
    with(|s| if s.shape.maximized { s.window.unset_maximized() } else { s.window.set_maximized() });
}

pub fn is_maximized(_: Handle) -> bool {
    with(|s| s.shape.maximized).unwrap_or(false)
}

/// Wayland doesn't say whether a window is minimized, only that nobody sees it.
pub fn is_minimized(_: Handle) -> bool {
    with(|s| s.suspended).unwrap_or(false)
}

/// Device pixels per logical unit.
pub fn scale(_: Handle) -> f32 {
    with(|s| s.scale).unwrap_or(1.0)
}

pub fn size(_: Handle) -> (f32, f32) {
    with(|s| (s.size.0 as f32, s.size.1 as f32)).unwrap_or_default()
}

/// The size to come back to, and whether the window is maximized. A window
/// can't know or choose its position here.
pub fn placement(_: Handle) -> Option<([i32; 4], bool)> {
    with(|s| ([0, 0, s.normal.0, s.normal.1], s.shape.maximized))
}

/// Places from `DropInfo` are already in the window.
pub fn from_screen(_: Handle, x: i32, y: i32) -> (f32, f32) {
    (x as f32, y as f32)
}

/// Blurs what is behind the window. False if the desktop can't; when that
/// changes later, `Input::ThemeChanged` comes.
pub fn glass(_: Handle) -> bool {
    with(|s| {
        s.glass = true;
        s.dirty = true;
        s.can_blur()
    })
    .unwrap_or(false)
}

/// The desktop draws nothing of this window, so it needn't know.
pub fn dark(_: Handle, _: bool) {}

/// The icon comes from `ledge.desktop`, by the name the window has.
pub fn icon(_: Handle, _: bool) {}

pub fn key_down(key: u16) -> bool {
    let (ctrl, shift, alt) = with(|s| s.held()).unwrap_or_default();
    match key {
        keys::VK_CONTROL => ctrl,
        keys::VK_SHIFT => shift,
        keys::VK_MENU => alt,
        _ => false,
    }
}

/// Where text is typed, for the input method's window. A height of 0 means
/// nowhere, and turns the input method off.
pub fn place_ime(_: Handle, x: f32, y: f32, height: f32) {
    let at = (height > 0.0).then_some([x as i32, y as i32, height as i32]);
    with(|s| {
        if s.text_at != at {
            s.text_at = at;
            s.update_text_input();
        }
    });
}

/// A yes or no question, asked by the desktop's own tool. False without one.
pub fn ask(_: Handle, text: &str) -> bool {
    let kde = ["--title", "Ledge", "--yesno", text];
    let gnome = ["--question", "--title=Ledge", "--no-markup", "--text", text];
    let child = Command::new("kdialog").args(kde).spawn();
    let Ok(mut child) = child.or_else(|_| Command::new("zenity").args(gnome).spawn()) else { return false };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => return false,
        }
        if with(|s| s.done || s.lost).unwrap_or(true) {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        turn(true, Some(Instant::now() + Duration::from_millis(50)));
    }
}

/// Shows a finished frame: premultiplied BGRA, `w` times `h` device pixels,
/// each being the window's size times the scale, rounded.
pub fn present(_: Handle, w: i32, h: i32, pixels: &[u32]) {
    with(|s| s.show(w, h, pixels));
}

pub fn clipboard_set(_: Handle, contents: Vec<(&'static str, Vec<u8>)>) {
    with(|s| com::clipboard_set(s, contents));
}

pub fn clipboard_types(_: Handle) -> Vec<String> {
    with(|s| com::clipboard_types(s)).unwrap_or_default()
}

pub fn clipboard_get(_: Handle, mime: &str) -> Option<Vec<u8>> {
    match with(|s| com::clipboard_ask(s, mime)).flatten()? {
        Got::Data(data) => Some(data),
        Got::Pipe(from) => com::read_all(from),
    }
}

/// Changes whenever the clipboard does.
pub fn clipboard_serial(_: Handle) -> u32 {
    with(|s| s.transfers.changes).unwrap_or(0)
}

// ------------------------------------------------------- from other threads

static POSTED: Mutex<Vec<Box<dyn Any + Send>>> = Mutex::new(Vec::new());
static IMAGES: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// Writing to this ends the loop's sleep.
fn wake_fd() -> RawFd {
    static MADE: OnceLock<RawFd> = OnceLock::new();
    *MADE.get_or_init(|| {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        WAKE.store(fd, Ordering::Release);
        fd
    })
}

fn wake() {
    let one = 1u64;
    unsafe { libc::write(WAKE.load(Ordering::Acquire), (&raw const one).cast(), 8) };
}

/// Sends an `Input::Event`, from any thread.
pub fn post(_: Handle, event: Box<dyn Any + Send>) {
    if let Ok(mut posted) = POSTED.lock() {
        posted.push(event);
    }
    wake();
}

/// Sends an `Input::Images`, from any thread; many at once become one.
pub fn wake_images(_: Handle) {
    if !IMAGES.swap(true, Ordering::AcqRel) {
        wake();
    }
}

/// The end of the session, or Ctrl+C in a terminal: save and leave.
extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Release);
    wake();
}

fn watch_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // Safe: the handler only stores a flag and writes to a descriptor.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
}

// ----------------------------------------------------------- folder watching

#[derive(Clone, Copy, PartialEq, Debug)]
enum Change {
    Folder(usize),
    Drives,
    Theme,
}

impl Change {
    fn input(self) -> Input {
        match self {
            Change::Folder(id) => Input::FolderChanged(id),
            Change::Drives => Input::Drives,
            Change::Theme => Input::ThemeChanged,
        }
    }
}

struct Watched {
    /// The kernel gives the same number for the same folder.
    number: i32,
    key: u64,
    what: Change,
}

static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

/// Sends an `Input::FolderChanged` when something in a folder changes.
pub struct Watch {
    key: u64,
    alive: Arc<AtomicBool>,
}

fn folders_fd() -> RawFd {
    static MADE: OnceLock<RawFd> = OnceLock::new();
    *MADE.get_or_init(|| unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) })
}

pub fn watch(_: Handle, path: &Path, id: usize) -> Option<Watch> {
    start_watch(path, Change::Folder(id))
}

fn start_watch(path: &Path, what: Change) -> Option<Watch> {
    static KEYS: AtomicU64 = AtomicU64::new(0);
    if folders_fd() < 0 {
        return None;
    }
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let key = KEYS.fetch_add(1, Ordering::Relaxed);
    let alive = Arc::new(AtomicBool::new(true));
    let (watch, path) = (Watch { key, alive: alive.clone() }, path.to_path_buf());
    // A network folder that doesn't answer must not hold up the window.
    std::thread::spawn(move || {
        if !path.is_dir() {
            return;
        }
        let Ok(mut all) = WATCHED.lock() else { return };
        if !alive.load(Ordering::Acquire) {
            return;
        }
        // Not every write to a file, only when its writer is finished.
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR;
        let number = unsafe { libc::inotify_add_watch(folders_fd(), name.as_ptr(), mask) };
        if number >= 0 {
            all.push(Watched { number, key, what });
        }
    });
    Some(watch)
}

impl Drop for Watch {
    fn drop(&mut self) {
        let Ok(mut all) = WATCHED.lock() else { return };
        self.alive.store(false, Ordering::Release);
        let Some(at) = all.iter().position(|w| w.key == self.key) else { return };
        let number = all.swap_remove(at).number;
        if !all.iter().any(|w| w.number == number) {
            unsafe { libc::inotify_rm_watch(folders_fd(), number) };
        }
    }
}

/// Desktops keep their colours in files here.
fn watch_theme() {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
    let config = config.or_else(|| Some(Path::new(&std::env::var_os("HOME")?).join(".config")));
    let Some(config) = config.filter(|c| c.is_absolute()) else { return };
    for folder in [config.join("dconf"), config] {
        // For as long as the program runs.
        std::mem::forget(start_watch(&folder, Change::Theme));
    }
}

/// Reads what the kernel noticed in the watched folders.
fn take_changes() -> Vec<Change> {
    let mut found = Vec::new();
    let mut data = [0u8; 8192];
    loop {
        let n = unsafe { libc::read(folders_fd(), data.as_mut_ptr().cast(), data.len()) };
        if n <= 0 {
            return found;
        }
        let Ok(mut all) = WATCHED.lock() else { return found };
        for (number, mask, name) in inotify_events(&data[..n as usize]) {
            for w in all.iter() {
                let theme = matches!(name, b"kdeglobals" | b"user");
                let meant = w.what != Change::Theme || theme;
                // -1: there were too many, so anything may have changed.
                if (w.number == number && meant || number == -1) && !found.contains(&w.what) {
                    found.push(w.what);
                }
            }
            if mask & libc::IN_IGNORED != 0 {
                all.retain(|w| w.number != number);
            }
        }
    }
}

/// Splits what inotify gives: the folder's number, what happened, the name.
fn inotify_events(mut data: &[u8]) -> Vec<(i32, u32, &[u8])> {
    let mut out = Vec::new();
    while let Some((head, rest)) = data.split_at_checked(16) {
        let word = |i: usize| u32::from_ne_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        let Some((name, next)) = rest.split_at_checked(word(12) as usize) else { break };
        let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
        out.push((word(0) as i32, word(4), &name[..end]));
        data = next;
    }
    out
}

// ------------------------------------------------------ events of the toolkit

smithay_client_toolkit::delegate_registry!(State);
smithay_client_toolkit::delegate_dispatch2!(State);

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    fn runtime_add_global(&mut self, conn: &Connection, qh: &QueueHandle<Self>, name: u32, interface: &str, version: u32) {
        <OutputState as RegistryHandler<State>>::new_global(self, conn, qh, name, interface, version);
        <SeatState as RegistryHandler<State>>::new_global(self, conn, qh, name, interface, version);
        // KWin offers this only while its blur effect is on.
        if interface == BLUR {
            if let Ok(manager) = self.registry.bind_specific(qh, name, 1..=1, Mine) {
                self.kde_blur = Some((name, manager));
                self.blur_changed();
            }
        }
    }

    fn runtime_remove_global(&mut self, conn: &Connection, qh: &QueueHandle<Self>, name: u32, interface: &str) {
        <OutputState as RegistryHandler<State>>::remove_global(self, conn, qh, name, interface);
        <SeatState as RegistryHandler<State>>::remove_global(self, conn, qh, name, interface);
        if self.kde_blur.as_ref().is_some_and(|b| b.0 == name) {
            self.kde_blur = None;
            self.blur_changed();
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, factor: i32) {
        if self.fractional.is_none() && surface == self.window.wl_surface() {
            self.set_scale(factor as f32);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &WlOutput) {}
}

impl WindowHandler for State {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.push(Todo::Input(Input::Close));
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, c: WindowConfigure, _: u32) {
        let filled = c.is_maximized() || c.is_fullscreen();
        let tiled = [c.is_tiled_left(), c.is_tiled_right(), c.is_tiled_top(), c.is_tiled_bottom()];
        let shape = Shape {
            maximized: c.is_maximized(),
            free: tiled.map(|t| !t && !filled),
            round: !filled && !tiled.contains(&true),
        };
        let size = match c.new_size {
            (Some(w), Some(h)) => (w.get() as i32, h.get() as i32),
            _ => {
                // Ours to choose: the usual size, if the screen is big enough.
                let most = c.suggested_bounds.map_or((i32::MAX, i32::MAX), |b| (b.0 as i32, b.1 as i32));
                let fit = |v: i32, min: i32, max: i32| if max > 0 { v.min(max).max(min) } else { v };
                (fit(self.normal.0, self.min.0, most.0), fit(self.normal.1, self.min.1, most.1))
            }
        };
        if shape.round {
            self.normal = size;
        }
        if self.size != size || self.shape != shape || !self.configured {
            (self.size, self.shape) = (size, shape);
            self.resized = true;
        }
        self.configured = true;
        // The desktop's request counts as answered with the next frame.
        self.dirty = true;
        self.suspended = c.state.contains(smithay_client_toolkit::reexports::csd_frame::WindowState::SUSPENDED);
        if self.active != c.is_activated() {
            self.active = c.is_activated();
            self.push(Todo::Input(Input::Focus(self.active)));
        }
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        self.use_seat(&seat);
    }

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat, what: Capability) {
        if !self.use_seat(&seat) {
            return;
        }
        if what == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            let shm = self.shm.wl_shm().clone();
            let theme = ThemeSpec::System;
            self.pointer = self.seats.get_pointer_with_theme_and_data(qh, &seat, &shm, surface, theme, ()).ok();
        }
        if what == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seats.get_keyboard(qh, &seat, None).ok();
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat, what: Capability) {
        if self.seat.as_ref() != Some(&seat) {
            return;
        }
        if what == Capability::Pointer && self.pointer.take().is_some() {
            self.buttons = 0;
            self.push(Todo::Leave);
        }
        if what == Capability::Keyboard {
            if let Some(keyboard) = self.keyboard.take() {
                if keyboard.version() >= 3 {
                    keyboard.release();
                }
            }
            self.repeat = None;
            self.push(Todo::Mods(Modifiers::default()));
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        if self.seat.as_ref() == Some(&seat) {
            (self.seat, self.pointer, self.keyboard, self.repeat) = (None, None, None, None);
            (self.text, self.text_focus, self.transfers.device) = (None, false, None);
        }
    }
}

impl PointerHandler for State {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlPointer, events: &[PointerEvent]) {
        for event in events {
            if event.surface != *self.window.wl_surface() {
                continue;
            }
            let at = (event.position.0 as f32, event.position.1 as f32);
            match event.kind {
                PointerEventKind::Enter { .. } => self.push(Todo::Enter(at.0, at.1)),
                PointerEventKind::Motion { .. } => self.push(Todo::Motion(at.0, at.1)),
                PointerEventKind::Leave { .. } => {
                    // The desktop took over, to move the window for example.
                    self.buttons = 0;
                    self.fling = Fling::default();
                    self.push(Todo::Leave);
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.buttons += 1;
                    (self.serial, self.press_serial) = (serial, serial);
                    self.push(Todo::Press { button, serial, at });
                }
                PointerEventKind::Release { button, .. } => {
                    self.buttons = self.buttons.saturating_sub(1);
                    self.push(Todo::Release { button, at });
                }
                PointerEventKind::Axis { vertical, source, .. } => self.scrolled(&vertical, source),
            }
        }
    }
}

impl State {
    fn scrolled(&mut self, v: &AxisScroll, source: Option<AxisSource>) {
        let turned = turns(v, source);
        let now = Instant::now();
        self.fling.speed = None;
        if turned != 0.0 {
            self.push(Todo::Wheel(turned));
        }
        if source != Some(AxisSource::Finger) && !v.stop {
            self.fling.recent.clear();
            return;
        }
        if turned != 0.0 {
            self.fling.recent.push_back((now, turned));
        }
        if v.stop {
            let recent = std::mem::take(&mut self.fling.recent);
            self.fling.speed = coast(&recent, now).map(|speed| (speed, now));
        } else {
            while self.fling.recent.front().is_some_and(|f| now - f.0 > Duration::from_millis(100)) {
                self.fling.recent.pop_front();
            }
        }
    }
}

/// How fast to coast on after the fingers have left, in turns a second.
fn coast(recent: &VecDeque<(Instant, f32)>, now: Instant) -> Option<f32> {
    let (first, last) = (recent.front()?.0, recent.back()?.0);
    // Resting before letting go means stop.
    if now - last > Duration::from_millis(40) || recent.len() < 3 {
        return None;
    }
    let speed = recent.iter().skip(1).map(|r| r.1).sum::<f32>() / (last - first).as_secs_f32().max(0.01);
    (speed.abs() > 2.0).then_some(speed.clamp(-80.0, 80.0))
}

impl KeyboardHandler for State {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: &WlSurface, serial: u32, _: &[u32], _: &[Keysym]) {
        self.serial = serial;
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: &WlSurface, _: u32) {
        self.repeat = None;
        self.push(Todo::Mods(Modifiers::default()));
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, serial: u32, event: KeyEvent) {
        self.serial = serial;
        if repeats(event.keysym.raw()) {
            self.repeat = self.repeat_every.map(|(delay, _)| (event.clone(), Instant::now() + delay));
        }
        self.push(Todo::Key { event, repeat: false });
    }

    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: u32, event: KeyEvent) {
        self.push(Todo::Key { event, repeat: true });
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: u32, event: KeyEvent) {
        if self.repeat.as_ref().is_some_and(|r| r.0.raw_code == event.raw_code) {
            self.repeat = None;
        }
    }

    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, _: u32, mods: Modifiers, _: RawModifiers, _: u32) {
        self.push(Todo::Mods(mods));
    }

    fn update_repeat_info(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlKeyboard, info: RepeatInfo) {
        self.repeat_every = match info {
            RepeatInfo::Repeat { rate, delay } => {
                Some((Duration::from_millis(delay as u64), Duration::from_secs(1) / rate.get()))
            }
            RepeatInfo::Disable => None,
        };
    }
}

// ----------------------------------------------- events of the other objects

impl Dispatch2<WlCallback, State> for Frames {
    fn event(&self, s: &mut State, _: &WlCallback, _: wl_callback::Event, _: &Connection, _: &QueueHandle<State>) {
        if self.0 == s.frame {
            s.waiting = false;
        }
    }
}

impl Dispatch2<WpFractionalScaleV1, State> for Mine {
    fn event(&self, s: &mut State, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, _: &Connection, _: &QueueHandle<State>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            s.set_scale(scale as f32 / 120.0);
        }
    }
}

impl Dispatch2<ExtBackgroundEffectManagerV1, State> for Mine {
    fn event(&self, s: &mut State, _: &ExtBackgroundEffectManagerV1, event: effect_manager::Event, _: &Connection, _: &QueueHandle<State>) {
        if let effect_manager::Event::Capabilities { flags } = event {
            let can = matches!(flags, WEnum::Value(f) if f.contains(effect_manager::Capability::Blur));
            if let Some(effects) = s.effects.as_mut().filter(|e| e.1 != can) {
                effects.1 = can;
                s.blur_changed();
            }
        }
    }
}

impl Dispatch2<ZwpTextInputV3, State> for Mine {
    fn event(&self, s: &mut State, _: &ZwpTextInputV3, event: zwp_text_input_v3::Event, _: &Connection, _: &QueueHandle<State>) {
        use zwp_text_input_v3::Event;
        match event {
            Event::Enter { .. } => {
                s.text_focus = true;
                if s.text_at.is_some() {
                    s.update_text_input();
                }
            }
            Event::Leave { .. } => s.text_focus = false,
            Event::CommitString { text } => s.committed = text.unwrap_or_default(),
            Event::Done { .. } => {
                for unit in std::mem::take(&mut s.committed).encode_utf16() {
                    s.push(Todo::Input(Input::Char(unit)));
                }
            }
            _ => {}
        }
    }
}

/// Objects that never say anything.
macro_rules! silent {
    ($($object:ty: $event:ty),* $(,)?) => {
        $(impl Dispatch2<$object, State> for Mine {
            fn event(&self, _: &mut State, _: &$object, _: $event, _: &Connection, _: &QueueHandle<State>) {}
        })*
    };
}

silent! {
    WlRegion: wl_region::Event,
    WpViewporter: wp_viewporter::Event,
    WpViewport: wp_viewport::Event,
    WpFractionalScaleManagerV1: wp_fractional_scale_manager_v1::Event,
    XdgActivationV1: xdg_activation_v1::Event,
    ZwpTextInputManagerV3: zwp_text_input_manager_v3::Event,
    ExtBackgroundEffectSurfaceV1: effect_surface::Event,
    OrgKdeKwinBlurManager: org_kde_kwin_blur_manager::Event,
    OrgKdeKwinBlur: org_kde_kwin_blur::Event,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [bool; 4] = [true; 4];

    #[test]
    fn edges_and_corners() {
        let at = |x, y, free| edge_at((x, y), (800.0, 600.0), free);
        assert_eq!(at(400.0, 300.0, ALL), None);
        assert_eq!(at(1.0, 300.0, ALL), Some(ResizeEdge::Left));
        assert_eq!(at(799.0, 300.0, ALL), Some(ResizeEdge::Right));
        assert_eq!(at(400.0, 1.0, ALL), Some(ResizeEdge::Top));
        assert_eq!(at(12.0, 1.0, ALL), Some(ResizeEdge::TopLeft));
        assert_eq!(at(799.0, 590.0, ALL), Some(ResizeEdge::BottomRight));
        assert_eq!(at(12.0, 12.0, ALL), None);
        assert_eq!(at(1.0, 1.0, [false; 4]), None);
        // Tiled to the left half: only the right edge moves.
        let half = [false, true, false, false];
        assert_eq!(at(799.0, 1.0, half), Some(ResizeEdge::Right));
        assert_eq!(at(1.0, 300.0, half), None);
        assert_eq!(at(-3.0, 300.0, ALL), None);
    }

    #[test]
    fn corners_become_round() {
        let (w, h) = (40, 30);
        let mut pixels = vec![200u8; w * h * 4];
        round_corners(&mut pixels, w, h, 10.0);
        let at = |x: usize, y: usize| pixels[(y * w + x) * 4];
        for (x, y) in [(0, 0), (39, 0), (0, 29), (39, 29)] {
            assert_eq!(at(x, y), 0);
        }
        assert_eq!((at(10, 0), at(0, 10), at(20, 15), at(3, 3)), (200, 200, 200, 200));
        assert!((1..200).contains(&at(3, 2)), "{}", at(3, 2));
        assert_eq!(at(3, 2), at(36, 27));
        // Too small for it, but still no panic.
        round_corners(&mut vec![9u8; 3 * 2 * 4], 3, 2, 10.0);
    }

    #[test]
    fn blur_stays_inside_the_corners() {
        let rects = covered(100, 50, 10.0);
        let area: i32 = rects.iter().map(|r| r[2] * r[3]).sum();
        assert!((4860..4914).contains(&area), "{area}");
        assert!(rects.iter().all(|r| r[0] >= 0 && r[2] > 0 && r[0] * 2 + r[2] == 100));
        assert_eq!(covered(100, 50, 0.0), [[0, 0, 100, 50]]);
    }

    #[test]
    fn keys_by_symbol_and_place() {
        assert_eq!(virtual_key(0x61, 16), Some(0x41)); // A on a French keyboard
        assert_eq!(virtual_key(0x43, 46), Some(0x43));
        assert_eq!(virtual_key(0x6D3, 46), Some(0x43)); // Cyrillic es, where C is
        assert_eq!(virtual_key(0x26, 2), Some(0x31)); // the French 1
        assert_eq!(virtual_key(0xE9, 3), Some(0x32));
        assert_eq!(virtual_key(0xFFBF, 60), Some(keys::VK_F2));
        assert_eq!(virtual_key(0xFF51, 105), Some(keys::VK_LEFT));
        assert_eq!(virtual_key(0xFE20, 15), Some(keys::VK_TAB));
        assert_eq!(virtual_key(0xFE51, 13), Some(0xBB)); // a dead accent
        assert_eq!(virtual_key(0x27, 16), Some(0xDE)); // Dvorak's quote
        assert_eq!(virtual_key(0xFE03, 100), None); // AltGr
        assert_eq!(virtual_key(0x1008FF13, 115), None); // louder
    }

    #[test]
    fn text_like_windows() {
        let event = |sym: u32, text: &str| KeyEvent {
            time: 0,
            raw_code: 0,
            keysym: Keysym::new(sym),
            utf8: Some(text.to_string()),
        };
        let none = Modifiers::default();
        assert_eq!(typed(&event(0x61, "a"), &none), [0x61]);
        assert_eq!(typed(&event(0x1F3A8, "🎨"), &none), [0xD83C, 0xDFA8]);
        assert_eq!(typed(&event(0xFF08, "\u{8}"), &none), [8]);
        assert_eq!(typed(&event(0xFFFF, "\u{7f}"), &none), []);
        assert_eq!(typed(&event(0x61, "a"), &Modifiers { alt: true, ..none }), []);
        assert_eq!(typed(&event(0x61, "\u{1}"), &Modifiers { ctrl: true, ..none }), [1]);
    }

    #[test]
    fn wheels_and_touchpads() {
        let v = |absolute, discrete, value120| AxisScroll { absolute, discrete, value120, ..Default::default() };
        assert_eq!(turns(&v(15.0, 0, 120), Some(AxisSource::Wheel)), -1.0);
        assert_eq!(turns(&v(-7.5, 0, -60), Some(AxisSource::Wheel)), 0.5);
        assert_eq!(turns(&v(-10.0, -1, 0), Some(AxisSource::Wheel)), 1.0);
        assert_eq!(turns(&v(50.0, 0, 0), Some(AxisSource::Finger)), -0.5);

        let now = Instant::now();
        let ago = |ms| now - Duration::from_millis(ms);
        let flick: VecDeque<_> = [(ago(30), 0.2), (ago(20), 0.2), (ago(10), 0.2)].into();
        assert!((coast(&flick, now).unwrap() - 20.0).abs() < 0.1);
        let rested: VecDeque<_> = [(ago(90), 0.2), (ago(80), 0.2), (ago(70), 0.2)].into();
        assert_eq!(coast(&rested, now), None);
    }

    #[test]
    fn splits_inotify_events() {
        let mut data = Vec::new();
        for (number, mask, name) in [(3i32, 0x100u32, &b"kdeglobals\0\0\0\0\0\0"[..]), (-1, 0x4000, b"")] {
            data.extend(number.to_ne_bytes());
            data.extend(mask.to_ne_bytes());
            data.extend([0; 4]);
            data.extend((name.len() as u32).to_ne_bytes());
            data.extend(name);
        }
        assert_eq!(inotify_events(&data), [(3, 0x100, &b"kdeglobals"[..]), (-1, 0x4000, b"")]);
        assert_eq!(inotify_events(&data[..20]), []);
    }
}
