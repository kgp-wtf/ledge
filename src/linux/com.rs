//! Files and data going to and from other programs: drag and drop, and the
//! transfers behind the clipboard. Wayland uses the same objects for both, so
//! their events are handled here; `window` calls in from its loop.
//!
//! The events only note what happened. The app's hooks run later from the
//! loop, when nothing is borrowed, so they may call anything.

use std::cell::RefCell;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smithay_client_toolkit::dispatch2::Dispatch2;
use wayland_client::backend::ObjectData;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{self, DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Proxy, QueueHandle, WEnum};

use crate::window::{with, Handle, Mine, State, Todo};

const FILES: &str = "text/uri-list";
/// How long another program may take to hand over what is being dragged.
const PATIENCE: Duration = Duration::from_secs(5);
/// More than this is not a list of files.
const LIMIT: usize = 64 << 20;

pub struct DropInfo<'a> {
    pub files: &'a [PathBuf],
    /// Logical units in the window.
    pub x: i32,
    pub y: i32,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub right_button: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DropAction {
    None,
    Copy,
    Move,
}

/// `leave` is not called after `drop`; it is when a drop is refused before
/// `drop` runs. `drop` does the work itself, may block, and says what it did.
#[derive(Clone, Copy)]
pub struct DropHooks {
    pub over: fn(&DropInfo) -> DropAction,
    pub leave: fn(),
    pub drop: fn(&DropInfo) -> DropAction,
}

// ------------------------------------------------------------- lists of files

/// A `text/uri-list`. Names are bytes, so any name survives.
pub fn uris(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths.iter().filter(|p| p.is_absolute()) {
        out.extend_from_slice(b"file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                out.push(b);
            } else {
                out.extend_from_slice(format!("%{b:02X}").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// The local files in a list of addresses; web addresses, comments and the
/// "copy" or "cut" line of `x-special/gnome-copied-files` are left out.
pub fn paths_from_uris(list: &[u8]) -> Vec<PathBuf> {
    list.split(|b| matches!(b, b'\n' | b'\r' | 0)).filter_map(path_from_uri).collect()
}

fn path_from_uri(uri: &[u8]) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_at_checked(5)?;
    if !scheme.eq_ignore_ascii_case(b"file:") {
        return None;
    }
    let path = match rest.strip_prefix(b"//") {
        Some(rest) => {
            let (host, path) = rest.split_at(rest.iter().position(|b| *b == b'/')?);
            let here = host.is_empty() || host.eq_ignore_ascii_case(b"localhost") || host == host_name();
            here.then_some(path)?
        }
        None => rest,
    };
    let mut out = Vec::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() {
        let code = path.get(at + 1..at + 3).filter(|_| path[at] == b'%');
        let code = code.filter(|c| c.iter().all(u8::is_ascii_hexdigit));
        match code.and_then(|c| std::str::from_utf8(c).ok()).and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(b) => {
                out.push(b);
                at += 3;
            }
            None => {
                out.push(path[at]);
                at += 1;
            }
        }
    }
    let good = out.starts_with(b"/") && !out.contains(&0);
    good.then(|| PathBuf::from(std::ffi::OsString::from_vec(out)))
}

/// Some programs write the name of this computer into addresses.
fn host_name() -> Vec<u8> {
    std::fs::read("/proc/sys/kernel/hostname").map(|n| n.trim_ascii().to_vec()).unwrap_or_default()
}

/// Whether moving the files into `dest` stays on one disk. Asked again for
/// every movement of a drag, so the last answer is kept.
pub fn same_disk(files: &[PathBuf], dest: &Path) -> bool {
    type Last = (Vec<PathBuf>, PathBuf, bool);
    thread_local! {
        static LAST: RefCell<Option<Last>> = const { RefCell::new(None) };
    }
    // Files that were dragged together nearly always share a folder.
    let mut folders: Vec<PathBuf> = files.iter().filter_map(|f| f.parent()).map(Path::to_path_buf).collect();
    folders.dedup();
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        if let Some((of, to, same)) = &*last {
            if *of == folders && to == dest {
                return *same;
            }
        }
        let disk = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        let to = disk(dest);
        let same = to.is_some() && folders.iter().all(|f| disk(f) == to);
        *last = Some((folders, dest.to_path_buf(), same));
        same
    })
}

// --------------------------------------------------------------------- state

/// What another program (or this one) offers.
#[derive(Default)]
pub(crate) struct Offer(Mutex<Offered>);

struct Offered {
    types: Vec<String>,
    source: DndAction,
    chosen: DndAction,
}

impl Default for Offered {
    fn default() -> Self {
        Offered { types: Vec::new(), source: DndAction::empty(), chosen: DndAction::empty() }
    }
}

fn offered<R>(offer: &WlDataOffer, f: impl FnOnce(&mut Offered) -> R) -> Option<R> {
    let data = offer.data::<Offer>()?;
    let mut data = data.0.lock().ok()?;
    Some(f(&mut data))
}

type Contents = Arc<Vec<(&'static str, Vec<u8>)>>;

struct Outgoing {
    source: WlDataSource,
    files: Rc<[PathBuf]>,
    icon: Option<WlSurface>,
}

struct Incoming {
    offer: WlDataOffer,
    serial: u32,
    at: (f64, f64),
    /// Not known until the other program has sent them.
    files: Option<Rc<[PathBuf]>>,
    reading: Option<(File, Vec<u8>, Instant)>,
    dropped: bool,
    /// What the source was last told, so it is told again only on a change.
    told: Option<DropAction>,
}

struct Sending {
    to: File,
    what: Contents,
    which: usize,
    at: usize,
}

#[derive(Default)]
pub(crate) struct Transfers {
    pub manager: Option<WlDataDeviceManager>,
    pub device: Option<WlDataDevice>,
    own: Option<(WlDataSource, Contents)>,
    selection: Option<WlDataOffer>,
    pub changes: u32,
    hooks: Option<DropHooks>,
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
    sending: Vec<Sending>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Drag {
    Over,
    Leave,
    Drop,
}

/// Offers from this very window carry this, because asking ourselves for data
/// and waiting for it would never end.
fn marker() -> String {
    format!("application/x-ledge-{}", std::process::id())
}

fn is_ours(offer: &WlDataOffer) -> bool {
    let marker = marker();
    offered(offer, |o| o.types.contains(&marker)).unwrap_or(false)
}

fn pipe() -> Option<(File, OwnedFd)> {
    let mut ends = [0; 2];
    // Safe: on success both are new and owned by nobody else.
    unsafe {
        if libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return None;
        }
        // Only our end: the other program may expect to block.
        libc::fcntl(ends[0], libc::F_SETFL, libc::O_NONBLOCK);
        Some((File::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])))
    }
}

/// Reads what has arrived. `Some` at the end: whether all went well.
fn read_some(from: &mut File, into: &mut Vec<u8>) -> Option<bool> {
    let mut part = [0; 16384];
    loop {
        match from.read(&mut part) {
            Ok(0) => return Some(true),
            Ok(n) if into.len() + n <= LIMIT => into.extend_from_slice(&part[..n]),
            Ok(_) => return Some(false),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Some(false),
        }
    }
}

impl Transfers {
    pub fn new(manager: Option<WlDataDeviceManager>) -> Transfers {
        Transfers { manager, ..Default::default() }
    }

    /// What the loop has to wait for.
    pub fn poll(&self, fds: &mut Vec<libc::pollfd>) {
        let mut add = |fd: RawFd, events| fds.push(libc::pollfd { fd, events, revents: 0 });
        if let Some((file, ..)) = self.incoming.as_ref().and_then(|i| i.reading.as_ref()) {
            add(file.as_raw_fd(), libc::POLLIN);
        }
        self.sending.iter().for_each(|s| add(s.to.as_raw_fd(), libc::POLLOUT));
    }

    pub fn deadline(&self) -> Option<Instant> {
        let reading = self.incoming.as_ref().and_then(|i| i.reading.as_ref());
        reading.map(|r| r.2)
    }

    /// Whether files are held over the window, where the list may scroll.
    pub fn hovering(&self) -> bool {
        self.incoming.as_ref().is_some_and(|i| !i.dropped && i.files.as_ref().is_some_and(|f| !f.is_empty()))
    }

    /// Moves waiting data along. True when dragged files have become known.
    pub fn progress(&mut self) -> bool {
        self.sending.retain_mut(|s| {
            let data = &s.what[s.which].1;
            loop {
                match s.to.write(&data[s.at..]) {
                    Ok(0) => return false,
                    Ok(n) => s.at += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => return false,
                }
            }
        });
        let Some(incoming) = &mut self.incoming else { return false };
        let Some((file, data, until)) = &mut incoming.reading else { return false };
        let done = read_some(file, data).or_else(|| (Instant::now() >= *until).then_some(false));
        let Some(whole) = done else { return false };
        incoming.files = Some(if whole { paths_from_uris(data) } else { Vec::new() }.into());
        incoming.reading = None;
        true
    }

    fn send(&mut self, what: Contents, mime: &str, to: OwnedFd) {
        let Some(which) = find(&what, mime) else { return };
        // Safe: the descriptor is ours and open.
        unsafe { libc::fcntl(to.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        self.sending.push(Sending { to: File::from(to), what, which, at: 0 });
    }

    fn forget_incoming(&mut self) {
        if let Some(old) = self.incoming.take() {
            old.offer.destroy();
        }
    }

    fn forget_outgoing(&mut self) {
        if let Some(old) = self.outgoing.take() {
            old.source.destroy();
            if let Some(icon) = old.icon {
                icon.destroy();
            }
        }
    }
}

/// Plain text goes by several names.
fn is_text(mime: &str) -> bool {
    let mime = mime.to_ascii_lowercase();
    matches!(&*mime, "text/plain" | "text/plain;charset=utf-8" | "utf8_string")
}

fn find(contents: &[(&'static str, Vec<u8>)], mime: &str) -> Option<usize> {
    let exact = contents.iter().position(|c| c.0 == mime);
    exact.or_else(|| contents.iter().position(|c| is_text(c.0) && is_text(mime)))
}

// ----------------------------------------------------------------- clipboard

pub(crate) fn clipboard_set(s: &mut State, contents: Vec<(&'static str, Vec<u8>)>) {
    let serial = s.serial;
    let (Some(manager), Some(device)) = (&s.transfers.manager, &s.transfers.device) else { return };
    let old = s.transfers.own.take();
    if contents.is_empty() {
        device.set_selection(None, serial);
    } else {
        let source = manager.create_data_source(&s.qh, Mine);
        for (mime, _) in &contents {
            source.offer(mime.to_string());
        }
        if contents.iter().any(|c| is_text(c.0)) {
            for name in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"] {
                if !contents.iter().any(|c| c.0 == name) {
                    source.offer(name.to_string());
                }
            }
        }
        source.offer(marker());
        device.set_selection(Some(&source), serial);
        s.transfers.own = Some((source, Arc::new(contents)));
    }
    if let Some((source, _)) = old {
        source.destroy();
    }
    s.transfers.changes = s.transfers.changes.wrapping_add(1);
}

pub(crate) fn clipboard_types(s: &State) -> Vec<String> {
    if let Some((_, contents)) = &s.transfers.own {
        return contents.iter().map(|c| c.0.to_string()).collect();
    }
    let theirs = s.transfers.selection.as_ref().filter(|o| !is_ours(o));
    theirs.and_then(|o| offered(o, |o| o.types.clone())).unwrap_or_default()
}

/// Either the data, or a pipe on which another program will send it.
pub(crate) enum Got {
    Data(Vec<u8>),
    Pipe(File),
}

pub(crate) fn clipboard_ask(s: &State, mime: &str) -> Option<Got> {
    if let Some((_, contents)) = &s.transfers.own {
        return find(contents, mime).map(|i| Got::Data(contents[i].1.clone()));
    }
    let offer = s.transfers.selection.as_ref().filter(|o| !is_ours(o))?;
    let name = offered(offer, |o| {
        let same = o.types.iter().find(|t| *t == mime);
        same.or_else(|| o.types.iter().find(|t| is_text(t) && is_text(mime))).cloned()
    })??;
    let (ours, theirs) = pipe()?;
    offer.receive(name, theirs.as_fd());
    s.conn.flush().ok()?;
    Some(Got::Pipe(ours))
}

/// Waits a second at most: a program that hangs must not hang this one.
pub(crate) fn read_all(mut from: File) -> Option<Vec<u8>> {
    let until = Instant::now() + Duration::from_secs(1);
    let mut data = Vec::new();
    loop {
        if let Some(whole) = read_some(&mut from, &mut data) {
            return whole.then_some(data);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let mut fd = libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut fd, 1, left.as_millis() as i32 + 1) };
    }
}

// ------------------------------------------------------------- dragging files

pub fn register_drop(_: Handle, hooks: DropHooks) -> bool {
    with(|s| {
        s.transfers.hooks = Some(hooks);
        s.transfers.manager.is_some()
    })
    .unwrap_or(false)
}

pub fn unregister_drop(_: Handle) {
    with(|s| s.transfers.hooks = None);
}

/// Starts dragging files out of the window and returns at once; the rest
/// happens in the window's loop.
///
/// Files are never deleted here, whatever the target reports. By custom the
/// target of a file list does a move itself; one that copied instead leaves the
/// person with two copies, which is the safe outcome.
pub fn start_drag(_: Handle, paths: &[PathBuf]) {
    let files: Rc<[PathBuf]> = paths.iter().filter(|p| p.is_absolute()).cloned().collect();
    if files.is_empty() {
        return;
    }
    with(|s| {
        // Only while a button is down, or the drag would drop at once.
        let Some(serial) = s.pressed_serial() else { return };
        let (Some(manager), Some(device)) = (&s.transfers.manager, &s.transfers.device) else { return };
        let (manager, device) = (manager.clone(), device.clone());
        s.transfers.forget_outgoing();
        let source = manager.create_data_source(&s.qh, Mine);
        source.offer(FILES.to_string());
        source.offer(marker());
        if source.version() >= 3 {
            source.set_actions(DndAction::Copy | DndAction::Move);
        }
        let icon = s.compositor.create_surface(&s.qh);
        s.pressed_became_drag();
        device.start_drag(Some(&source), s.surface(), Some(&icon), serial);
        s.draw_drag_icon(&icon, files.len());
        s.transfers.outgoing = Some(Outgoing { source, files, icon: Some(icon) });
    });
}

/// The keys to report for a drag. A source that allows only one of copy and
/// move looks as if the matching key were held, so the app picks that one.
/// `chosen` is what the desktop decided, when that is not what the app asked
/// for: the desktop sees keys that we are not told about during a drag.
fn keys(source: Option<DndAction>, chosen: Option<DropAction>, ctrl: bool, shift: bool) -> (bool, bool) {
    if let Some(source) = source {
        let (copy, moves) = (source.contains(DndAction::Copy), source.contains(DndAction::Move));
        if copy != moves {
            return (copy, moves);
        }
    }
    match chosen {
        Some(DropAction::Copy) => (true, false),
        Some(DropAction::Move) => (false, true),
        _ => (ctrl, shift),
    }
}

fn action_of(chosen: DndAction) -> DropAction {
    if chosen.contains(DndAction::Copy) {
        DropAction::Copy
    } else if chosen.contains(DndAction::Move) {
        DropAction::Move
    } else {
        DropAction::None
    }
}

struct Asked {
    hooks: DropHooks,
    files: Rc<[PathBuf]>,
    at: (i32, i32),
    /// None from desktops too old to negotiate.
    source: Option<DndAction>,
    chosen: DropAction,
    told: Option<DropAction>,
    keys: (bool, bool, bool),
}

impl Asked {
    fn ask(&self, hook: fn(&DropInfo) -> DropAction, (ctrl, shift): (bool, bool)) -> DropAction {
        let possible = self.source.is_none_or(|s| s.intersects(DndAction::Copy | DndAction::Move));
        if self.files.is_empty() || !possible {
            return DropAction::None;
        }
        let (x, y) = self.at;
        hook(&DropInfo { files: &self.files, x, y, ctrl, shift, alt: self.keys.2, right_button: false })
    }
}

fn asked(s: &State) -> Option<Asked> {
    let i = s.transfers.incoming.as_ref()?;
    let (source, chosen) = offered(&i.offer, |o| (o.source, o.chosen))?;
    Some(Asked {
        hooks: s.transfers.hooks?,
        files: i.files.clone()?,
        at: (i.at.0.floor() as i32, i.at.1.floor() as i32),
        source: (i.offer.version() >= 3).then_some(source),
        chosen: action_of(chosen),
        told: i.told,
        keys: s.held(),
    })
}

/// Runs the app's hooks for what happened to a drag. Nothing may be borrowed.
pub(crate) fn drag(step: Drag) {
    match step {
        Drag::Over => over(),
        Drag::Leave => {
            if let Some(hooks) = with(|s| s.transfers.hooks).flatten() {
                (hooks.leave)();
            }
        }
        Drag::Drop => dropped(),
    }
}

fn over() {
    if with(|s| s.transfers.incoming.as_ref().is_some_and(|i| i.dropped)).unwrap_or(true) {
        return;
    }
    let Some(a) = with(|s| asked(s)).flatten() else { return };
    let (ctrl, shift, _) = a.keys;
    let wish = a.ask(a.hooks.over, keys(a.source, None, ctrl, shift));
    // The desktop chose something else than we last asked for: a key is held.
    // Show that, but keep asking for the usual, to notice when it is let go.
    if !matches!(a.chosen, DropAction::None) && a.told == Some(wish) && a.chosen != wish && wish != DropAction::None {
        a.ask(a.hooks.over, keys(a.source, Some(a.chosen), ctrl, shift));
    }
    with(|s| {
        let Some(i) = &mut s.transfers.incoming else { return };
        if i.told == Some(wish) {
            return;
        }
        i.told = Some(wish);
        let (all, first) = match wish {
            DropAction::None => (DndAction::empty(), DndAction::empty()),
            DropAction::Copy => (DndAction::Copy | DndAction::Move, DndAction::Copy),
            DropAction::Move => (DndAction::Copy | DndAction::Move, DndAction::Move),
        };
        i.offer.accept(i.serial, (wish != DropAction::None).then(|| FILES.to_string()));
        if i.offer.version() >= 3 {
            i.offer.set_actions(all, first);
        }
    });
}

fn dropped() {
    // The desktop only drops what was accepted, so the files are known by now.
    let Some(a) = with(|s| asked(s)).flatten() else {
        with(|s| s.transfers.forget_incoming());
        return;
    };
    // The last word is the desktop's, because it is also what the source hears.
    let (ctrl, shift, _) = a.keys;
    let chosen = if a.source.is_some() { a.chosen } else { a.told.unwrap_or(DropAction::None) };
    let refused = a.files.is_empty() || matches!(a.told, None | Some(DropAction::None)) || chosen == DropAction::None;
    let done = if refused {
        (a.hooks.leave)();
        DropAction::None
    } else {
        a.ask(a.hooks.drop, keys(a.source, Some(chosen), ctrl, shift))
    };
    with(|s| {
        if let Some(i) = s.transfers.incoming.take() {
            // Without `finish` the source learns that nothing came of it.
            if done != DropAction::None && i.offer.version() >= 3 {
                i.offer.finish();
            }
            i.offer.destroy();
        }
    });
}

// -------------------------------------------------------------------- events

impl Dispatch2<WlDataDeviceManager, State> for Mine {
    fn event(&self, _: &mut State, _: &WlDataDeviceManager, _: wl_data_device_manager::Event, _: &Connection, _: &QueueHandle<State>) {}
}

impl Dispatch2<WlDataDevice, State> for Mine {
    fn event(&self, s: &mut State, _: &WlDataDevice, event: wl_data_device::Event, _: &Connection, _: &QueueHandle<State>) {
        use wl_data_device::Event;
        match event {
            Event::Enter { serial, x, y, id, .. } => {
                s.transfers.forget_incoming();
                let Some(offer) = id else { return };
                let mut incoming =
                    Incoming { serial, at: (x, y), files: None, reading: None, dropped: false, told: None, offer };
                let theirs = offered(&incoming.offer, |o| o.types.iter().any(|t| t == FILES)).unwrap_or(false);
                match &s.transfers.outgoing {
                    Some(own) if is_ours(&incoming.offer) => incoming.files = Some(own.files.clone()),
                    _ if theirs => {
                        if let Some((ours, end)) = pipe() {
                            incoming.offer.receive(FILES.to_string(), end.as_fd());
                            incoming.reading = Some((ours, Vec::new(), Instant::now() + PATIENCE));
                        }
                    }
                    _ => {}
                }
                if incoming.reading.is_none() && incoming.files.is_none() {
                    incoming.files = Some(Vec::new().into());
                }
                s.transfers.incoming = Some(incoming);
                s.push(Todo::Drag(Drag::Over));
            }
            Event::Motion { x, y, .. } => {
                if let Some(i) = &mut s.transfers.incoming {
                    i.at = (x, y);
                    s.push(Todo::Drag(Drag::Over));
                }
            }
            Event::Leave => {
                // This also follows a drop, which still needs its offer.
                if s.transfers.incoming.as_ref().is_some_and(|i| !i.dropped) {
                    s.transfers.forget_incoming();
                    s.push(Todo::Drag(Drag::Leave));
                }
            }
            Event::Drop => {
                if let Some(i) = &mut s.transfers.incoming {
                    i.dropped = true;
                    s.push(Todo::Drag(Drag::Drop));
                }
            }
            Event::Selection { id } => {
                if let Some(old) = s.transfers.selection.take() {
                    old.destroy();
                }
                // Our own clipboard was counted when it was set.
                if !id.as_ref().is_some_and(is_ours) {
                    s.transfers.changes = s.transfers.changes.wrapping_add(1);
                }
                s.transfers.selection = id;
            }
            _ => {}
        }
    }

    fn event_created_child(_: u16, qh: &QueueHandle<State>) -> Arc<dyn ObjectData> {
        qh.make_data::<WlDataOffer, _>(Offer::default())
    }
}

impl Dispatch2<WlDataOffer, State> for Offer {
    fn event(&self, s: &mut State, offer: &WlDataOffer, event: wl_data_offer::Event, _: &Connection, _: &QueueHandle<State>) {
        let Ok(mut o) = self.0.lock() else { return };
        match event {
            wl_data_offer::Event::Offer { mime_type } => o.types.push(mime_type),
            wl_data_offer::Event::SourceActions { source_actions: WEnum::Value(a) } => o.source = a,
            wl_data_offer::Event::Action { dnd_action: WEnum::Value(a) } => o.chosen = a,
            _ => return,
        }
        drop(o);
        if s.transfers.incoming.as_ref().is_some_and(|i| i.offer == *offer && !i.dropped) {
            s.push(Todo::Drag(Drag::Over));
        }
    }
}

impl Dispatch2<WlDataSource, State> for Mine {
    fn event(&self, s: &mut State, source: &WlDataSource, event: wl_data_source::Event, _: &Connection, _: &QueueHandle<State>) {
        use wl_data_source::Event;
        let clipboard = s.transfers.own.as_ref().filter(|o| o.0 == *source).map(|o| o.1.clone());
        let dragging = s.transfers.outgoing.as_ref().filter(|o| o.source == *source).map(|o| o.files.clone());
        match event {
            Event::Send { mime_type, fd } => {
                let what = clipboard.or_else(|| dragging.map(|files| Arc::new(vec![(FILES, uris(&files))])));
                if let Some(what) = what {
                    s.transfers.send(what, &mime_type, fd);
                }
            }
            Event::Cancelled if clipboard.is_some() => {
                s.transfers.own = None;
                s.transfers.changes = s.transfers.changes.wrapping_add(1);
                source.destroy();
            }
            Event::Cancelled | Event::DndFinished if dragging.is_some() => s.transfers.forget_outgoing(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn any_name_survives() {
        let odd: Vec<u8> = (1..=255).filter(|b| *b != b'/').collect();
        let odd = PathBuf::from(OsString::from_vec([b"/tmp/", &odd[..]].concat()));
        let paths = vec![PathBuf::from("/a b/ü 文.txt"), PathBuf::from("/100%25"), odd];
        assert_eq!(paths_from_uris(&uris(&paths)), paths);
        assert_eq!(uris(&[PathBuf::from("/a b/ü"), PathBuf::from("rel")]), b"file:///a%20b/%C3%BC\r\n");
    }

    #[test]
    fn reads_what_others_write() {
        let list = b"copy\nfile:///a%20b\r\n#file:///no\nhttps://x.org/c\nfile://localhost/d#1\nFILE:/e%zz%4\nfile://other.host/f\nfile://\nfile:///g%00h\n\0";
        let found = paths_from_uris(list);
        assert_eq!(found, ["/a b", "/d#1", "/e%zz%4"].map(PathBuf::from));
        assert!(paths_from_uris(b"").is_empty());
    }

    #[test]
    fn keys_follow_the_desktop() {
        let (both, copy, moves) = (DndAction::Copy | DndAction::Move, DndAction::Copy, DndAction::Move);
        assert_eq!(keys(Some(both), None, false, false), (false, false));
        assert_eq!(keys(Some(both), None, true, false), (true, false));
        assert_eq!(keys(Some(both), Some(DropAction::Copy), false, false), (true, false));
        assert_eq!(keys(Some(both), Some(DropAction::Move), true, false), (false, true));
        // Only one is possible, whatever is held.
        assert_eq!(keys(Some(copy), None, false, true), (true, false));
        assert_eq!(keys(Some(moves), None, true, false), (false, true));
        assert_eq!(keys(None, None, false, true), (false, true));
    }

    #[test]
    fn text_by_any_name() {
        let c = vec![(FILES, vec![1]), ("text/plain;charset=utf-8", vec![2])];
        assert_eq!(find(&c, "UTF8_STRING"), Some(1));
        assert_eq!(find(&c, "text/plain"), Some(1));
        assert_eq!(find(&c, FILES), Some(0));
        assert_eq!(find(&c, "image/png"), None);
    }
}
