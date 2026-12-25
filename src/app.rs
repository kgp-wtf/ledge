//! Window state, input handling and commands.
//!
//! Everything lives in one `RefCell<App>`. Windows can call back into the
//! window procedure during modal calls (menus, dialogs, drag and drop), so
//! those are queued as `Effect`s and run after the borrow has ended.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::Ime::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::anim::{self, Fades, Spring, Tween};
use crate::com::{self, DropAction, DropHooks, DropInfo};
use crate::folders;
use crate::group::{self, Group, GroupBy};
use crate::gfx::{Bitmap, Gfx, Rect};
use crate::images::Images;
use crate::input::{EditKey, TextInput};
use crate::quick;
use crate::model::{self, to_wide, Entry, Name, SortKey, COLUMNS};
use crate::settings::{Settings, Theme};
use crate::songs::{self, Found, Song};
use crate::shell::{self, FileOp, Kind, Place};
use crate::theme::Mood;
use crate::archive::{self, Failure};
use crate::undo::{self, Undo};
use crate::update::{self, Outcome};

const WM_EVENT: u32 = WM_APP + 1;
const WM_FOLDER_CHANGED: u32 = WM_APP + 2;
const WM_IMAGES: u32 = WM_APP + 3;

const TIMER_FRAME: usize = 1;
const TIMER_CARET: usize = 2;
const TIMER_TIP: usize = 3;
const TIMER_TOAST: usize = 4;
/// The open folder has been open long enough to count as used.
const TIMER_VISIT: usize = 5;
/// Plus the tab's id.
const TIMER_REFRESH: usize = 1000;

pub const TITLE: f32 = 44.0;
pub const TOOLBAR: f32 = 46.0;
pub const SIDEBAR: f32 = 204.0;
pub const PREVIEW: f32 = 264.0;
pub const GAP: f32 = 8.0;
/// Room for a short name and the close button.
const TAB_MIN: f32 = 110.0;
/// The height of a heading in the sidebar.
pub const SIDE_TITLE: f32 = 20.0;
/// How many folders quick access shows.
const QUICK: usize = 5;
const TAB_LIMITS: [usize; 5] = [5, 8, 10, 15, 20];
pub const HEADER: f32 = 34.0;
pub const ROW: f32 = 34.0;
/// A folder on the way to the open one, in the sidebar.
pub const BRANCH: f32 = 30.0;
pub const FOOTER: f32 = 38.0;
/// A group's heading among the files.
pub const GROUP: f32 = 36.0;
/// Room under the last row, so the action bar never covers it.
pub const TAIL: f32 = 24.0;

pub const ADDRESS: usize = 0;
pub const SEARCH: usize = 1;
pub const RENAME: usize = 2;

/// Something the mouse can point at. The view records these as it draws.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Hit {
    Tab(u64),
    TabClose(u64),
    Button(Cmd),
    Dock(Cmd),
    Crumb(PathBuf),
    Field(usize),
    Side(usize),
    /// Shows or hides the way to the open folder.
    SideTree,
    Row(usize),
    Blank,
    Header(SortKey),
    /// Resizes a column from its left edge.
    Resize(SortKey),
    Thumb,
    Track,
    /// The heading of a group of files.
    Group(usize),
    Menu(usize),
    /// Swallows clicks without doing anything.
    Shield,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Cmd {
    Back,
    Forward,
    Up,
    Refresh,
    NewTab,
    CloseTab,
    /// A tab that need not be the open one.
    CloseThis(u64),
    CloseOthers(u64),
    NewMenu,
    MoreMenu,
    ContextMenu,
    NewFolder,
    NewFile,
    ToggleView,
    ListView,
    GridView,
    Preview,
    Extensions,
    Hidden,
    Theme(Theme),
    Sort(SortKey),
    Open,
    OpenTab,
    OpenWith,
    Cut,
    Copy,
    Paste,
    CopyPath,
    Rename,
    Delete,
    DeleteForever,
    SelectAll,
    Properties,
    Terminal,
    Pin,
    Unpin,
    WindowsMenu,
    ClearSearch,
    Undo,
    /// Opens folders with Ledge everywhere in Windows.
    Folders,
    AutoUpdate,
    CheckUpdates,
    SortMenu,
    GroupMenu,
    ColumnMenu,
    /// Shows or hides a column in the open folder.
    Column(SortKey),
    DefaultColumns,
    Compress,
    Extract,
    /// Stops making or opening a ZIP file.
    StopZip,
    GroupBy(GroupBy),
    /// Opens or collapses all groups.
    OpenGroups(bool),
    ThemeMenu,
    LimitMenu,
    /// The most tabs; 0 for no limit.
    Limit(usize),
    QuickAccess,
    /// Adds what is selected, or the open folder, to the favorites or removes it.
    Favorite,
    /// Opens a favorite file.
    OpenFile,
    /// Shows a favorite file in its folder.
    Reveal,
    /// Removes a folder from quick access.
    Forget,
    Minimize,
    Maximize,
    CloseWindow,
}

pub enum MenuItem {
    Line,
    Item { glyph: &'static str, label: String, keys: &'static str, cmd: Cmd, on: bool, checked: bool },
}

pub struct Menu {
    pub items: Vec<MenuItem>,
    pub rect: Rect,
    pub hover: Option<usize>,
    /// The folder a sidebar menu was opened for.
    pub target: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Focus {
    List,
    Side,
    Field(usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Nav {
    New,
    Back,
    Forward,
    Refresh,
}

/// Results from background threads.
enum Event {
    Loaded {
        tab: u64,
        generation: u64,
        nav: Nav,
        path: PathBuf,
        select: Option<PathBuf>,
        result: std::io::Result<Vec<Entry>>,
        free: Option<u64>,
        sort: (SortKey, bool),
    },
    Found { tab: u64, generation: u64, entries: Vec<Entry> },
    SearchDone { tab: u64, generation: u64 },
    /// Details of songs, and whether that reading is done.
    Songs { reading: u64, found: Vec<Found>, done: bool },
    /// `clipboard` is the state to clear after moving cut files, `gone` what no longer exists.
    OpDone { result: Result<bool, String>, clipboard: Option<u32>, gone: HashSet<PathBuf>, undo: Option<Undo> },
    /// `left` is what still could not be undone.
    Undone { result: Result<String, String>, left: Option<Undo> },
    /// How far a ZIP file is, in thousandths.
    Progress(u32),
    Zipped { extract: bool, result: Result<archive::Done, Failure> },
    Drives(Vec<Entry>),
    /// The folders used most, best first.
    Quick(Vec<PathBuf>),
    Updated { result: Result<Outcome, String>, asked: bool },
}

/// Slow or modal calls, run once `App` is no longer borrowed.
enum Effect {
    Execute { verb: Option<&'static str>, file: PathBuf },
    OpenMany(Vec<PathBuf>),
    Terminal(PathBuf),
    Drag(Vec<PathBuf>),
    WindowsMenu(Vec<PathBuf>, POINT),
    Close,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SideKind {
    Place,
    Favorite,
    /// A favorite that is a file.
    File,
    Quick,
}

/// A ZIP file being made or opened.
pub struct Job {
    pub text: String,
    /// In thousandths; nothing until it has taken a moment.
    pub part: Option<u32>,
    stop: Arc<AtomicBool>,
}

pub struct SideItem {
    pub label: String,
    /// Empty for This PC.
    pub path: PathBuf,
    pub glyph: &'static str,
    pub kind: SideKind,
    /// A drive's total and free bytes.
    pub space: Option<(u64, u64)>,
    /// How far below a place this folder is; 0 for the places themselves.
    pub depth: usize,
    /// Starts a new group.
    pub gap: bool,
    /// The group's heading, or empty.
    pub title: &'static str,
}

pub struct Tab {
    pub id: u64,
    /// Empty means This PC.
    pub path: PathBuf,
    pub entries: Vec<Entry>,
    /// Indexes into `entries`, in display order.
    pub shown: Vec<usize>,
    pub selected: HashSet<Name>,
    pub focus: Option<usize>,
    /// Where a Shift selection starts.
    anchor: Option<Name>,
    pub back: Vec<PathBuf>,
    pub forward: Vec<PathBuf>,
    pub scroll: Spring,
    /// Shown as a grid rather than a list.
    pub grid: bool,
    pub groups: Rc<[Group]>,
    /// The collapsed groups.
    closed: HashSet<String>,
    pub filter: String,
    /// Showing results from subfolders rather than one folder.
    pub results: bool,
    pub searching: Option<Arc<AtomicBool>>,
    pub loading: Option<Instant>,
    pub free: Option<u64>,
    pub error: Option<String>,
    pub x: Spring,
    pub w: Spring,
    generation: u64,
    watcher: Option<Watcher>,
    /// The columns wanted here, whether or not there is room for them.
    pub cols: Vec<SortKey>,
    reading: Option<Reading>,
}

impl Tab {
    pub fn is_pc(&self) -> bool {
        self.path.as_os_str().is_empty()
    }
    pub fn title(&self) -> String {
        match self.path.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None if self.is_pc() => "This PC".into(),
            None => self.path.to_string_lossy().trim_end_matches('\\').to_string(),
        }
    }
    /// Every file here, also those in collapsed groups.
    pub fn count(&self) -> usize {
        if self.groups.is_empty() { self.shown.len() } else { self.groups.iter().map(|g| g.total).sum() }
    }
    pub fn entry(&self, row: usize) -> Option<&Entry> {
        self.entries.get(*self.shown.get(row)?)
    }
    pub fn path_at(&self, row: usize) -> Option<PathBuf> {
        Some(self.path.join(self.entry(row)?.name()))
    }
    fn row_of(&self, name: &Name) -> Option<usize> {
        self.shown.iter().position(|&i| self.entries[i].wide() == name)
    }
    /// Not before the folder is known, nor for search results.
    fn can_choose_columns(&self) -> bool {
        !self.is_pc() && !self.results && !(self.loading.is_some() && self.watcher.is_none())
    }
    fn stop_search(&mut self) {
        if let Some(cancel) = self.searching.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.stop_search();
    }
}

/// Song details being read; stops when dropped.
struct Reading {
    id: u64,
    stop: Arc<AtomicBool>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Tells us when an open folder changes; stops when dropped.
struct Watcher {
    id: usize,
    stop: HANDLE,
}

impl Watcher {
    fn start(hwnd: HWND, path: &Path, id: usize) -> Option<Watcher> {
        unsafe {
            let stop = CreateEventW(null(), 1, 0, null());
            if stop.is_null() {
                return None;
            }
            // The thread owns a duplicate, so closing ours can't race with it.
            let mut theirs: HANDLE = null_mut();
            let me = GetCurrentProcess();
            if DuplicateHandle(me, stop, me, &mut theirs, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
                CloseHandle(stop);
                return None;
            }
            let (hwnd, theirs, path) = (hwnd as isize, theirs as isize, to_wide(path));
            std::thread::spawn(move || {
                let theirs = theirs as HANDLE;
                let what = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;
                let change = FindFirstChangeNotificationW(path.as_ptr(), 0, what);
                if change != INVALID_HANDLE_VALUE {
                    let handles = [theirs, change];
                    while WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE)
                        == WAIT_OBJECT_0 + 1
                    {
                        PostMessageW(hwnd as HWND, WM_FOLDER_CHANGED, id, 0);
                        // Limits how often a busy folder can wake us.
                        if WaitForSingleObject(theirs, 300) == WAIT_OBJECT_0
                            || FindNextChangeNotification(change) == 0
                        {
                            break;
                        }
                    }
                    FindCloseChangeNotification(change);
                }
                CloseHandle(theirs);
            });
            Some(Watcher { id, stop })
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop);
            CloseHandle(self.stop);
        }
    }
}

/// A mouse button being held.
struct Press {
    hit: Option<Hit>,
    at: (f32, f32),
    /// Select only this row if the button comes up without a drag.
    collapse: Option<(Name, bool)>,
    /// Scroll thumb: where on the thumb it was grabbed.
    grab: f32,
    /// Column edge: the columns on screen, so that none comes back during the drag.
    cols: Vec<SortKey>,
}

/// The buttons in the bottom line.
#[derive(Clone, Default)]
pub struct Dock {
    /// Symbol, name, command and width.
    pub buttons: Vec<(&'static str, &'static str, Cmd, f32)>,
    /// Where the first one starts, from the left of the card.
    pub x: f32,
    /// Whether there is room for their names.
    pub labels: bool,
}

impl Dock {
    /// In the middle of `all` if possible, but always between `left` and `right`.
    pub fn new(buttons: Vec<(&'static str, &'static str, Cmd)>, widths: Vec<f32>, all: f32, left: f32, right: f32) -> Dock {
        let room = right - left;
        let labels = widths.iter().sum::<f32>() <= room;
        let one = |(b, w): ((_, _, _), f32)| (b.0, b.1, b.2, if labels { w } else { 34.0 });
        let buttons: Vec<_> = buttons.into_iter().zip(widths).map(one).collect();
        let w = buttons.iter().map(|b| b.3).sum::<f32>();
        if w > room {
            return Dock::default();
        }
        Dock { buttons, x: ((all - w) / 2.0).min(right - w).max(left), labels }
    }
}

/// Rubber-band selection, in list content coordinates.
pub struct Band {
    pub from: (f32, f32),
    pub to: (f32, f32),
    base: HashSet<Name>,
}

/// Where rows go, for the current window size and view.
#[derive(Clone)]
pub struct Geometry {
    pub view: Rect,
    pub cols: usize,
    pub cell: (f32, f32),
    pub list: bool,
    /// Empty when the files aren't grouped.
    pub groups: Rc<[Group]>,
}

impl Geometry {
    /// Position of a row, before scrolling.
    pub fn cell_at(&self, row: usize) -> Rect {
        let (mut first, mut top) = (0, 0.0);
        for g in self.groups.iter() {
            (first, top) = (g.rows.start, top + GROUP);
            if g.rows.contains(&row) {
                break;
            }
            top += self.lines(g.rows.len());
        }
        let (c, r) = (((row - first) % self.cols) as f32, ((row - first) / self.cols) as f32);
        let pad = self.pad();
        Rect::new(self.view.x + pad + c * self.cell.0, self.view.y + pad + top + r * self.cell.1, self.cell.0, self.cell.1)
    }
    pub fn height(&self, count: usize) -> f32 {
        self.groups.len() as f32 * GROUP + self.groups.iter().map(|g| self.lines(g.rows.len())).sum::<f32>()
            + if self.groups.is_empty() { self.lines(count) } else { 0.0 } + TAIL
    }
    fn pad(&self) -> f32 {
        if self.list { 0.0 } else { 10.0 }
    }
    /// The height of this many files.
    fn lines(&self, count: usize) -> f32 {
        count.div_ceil(self.cols) as f32 * self.cell.1
    }
    /// The headings, before scrolling.
    pub fn heads(&self) -> Vec<Rect> {
        let mut y = self.view.y + self.pad();
        let place = |g: &Group| {
            let r = Rect::new(self.view.x, y, self.view.w, GROUP);
            y += GROUP + self.lines(g.rows.len());
            r
        };
        self.groups.iter().map(place).collect()
    }
    /// Rows that may be between two heights, before scrolling.
    pub fn rows_between(&self, top: f32, bottom: f32, count: usize) -> std::ops::Range<usize> {
        let line = |y: f32| (y / self.cell.1).floor().max(0.0) as usize;
        let part = |y: f32, rows: &std::ops::Range<usize>| {
            let first = rows.start + line(top - y).saturating_sub(1) * self.cols;
            let last = rows.start + (line(bottom - y) + 2) * self.cols;
            first.min(rows.end)..last.min(rows.end)
        };
        if self.groups.is_empty() {
            return part(self.view.y + self.pad(), &(0..count));
        }
        let (mut first, mut last) = (count, 0);
        for (head, g) in self.heads().iter().zip(self.groups.iter()) {
            let y = head.bottom();
            if y <= bottom && y + self.lines(g.rows.len()) >= top && !g.rows.is_empty() {
                let rows = part(y, &g.rows);
                (first, last) = (first.min(rows.start), last.max(rows.end));
            }
        }
        first..last.max(first)
    }
    /// The row a line up or down from this one, or the same at the end.
    fn vertical(&self, row: usize, down: bool, count: usize) -> usize {
        let Some(at) = self.groups.iter().position(|g| g.rows.contains(&row)) else {
            let to = if down { row + self.cols } else { row.wrapping_sub(self.cols) };
            return if to < count { to } else { row };
        };
        let rows = &self.groups[at].rows;
        let (line, col) = ((row - rows.start) / self.cols, (row - rows.start) % self.cols);
        let last = (rows.len() - 1) / self.cols;
        let full = |g: &&Group| !g.rows.is_empty();
        if down && line < last {
            (row + self.cols).min(rows.end - 1)
        } else if down {
            self.groups[at + 1..].iter().find(full).map_or(row, |g| (g.rows.start + col).min(g.rows.end - 1))
        } else if line > 0 {
            row - self.cols
        } else {
            let above = self.groups[..at].iter().rev().find(full);
            above.map_or(row, |g| {
                let line = (g.rows.len() - 1) / self.cols;
                (g.rows.start + line * self.cols + col).min(g.rows.end - 1)
            })
        }
    }
}

pub struct Rename {
    pub name: Name,
    from: PathBuf,
    is_dir: bool,
    known: bool,
    old: String,
}

pub struct App {
    pub hwnd: HWND,
    pub gfx: Rc<Gfx>,
    pub images: Images<Bitmap>,
    generation: u32,
    pub settings: Settings,
    pub scale: f32,
    pub size: (f32, f32),
    pub dark: bool,
    /// Which icon the taskbar shows.
    icon: usize,
    /// Whether Windows blurs what is behind the window.
    pub glass: bool,

    pub tabs: Vec<Tab>,
    pub active: usize,
    pub side: Vec<SideItem>,
    quick: Vec<PathBuf>,
    /// Songs read so far, with the size and time they had.
    songs: HashMap<PathBuf, (u64, u64, Arc<Song>)>,
    places: Vec<Place>,
    drives: Vec<Entry>,
    kinds: HashMap<(String, bool), Rc<Kind>>,

    pub hits: Vec<(Rect, Hit)>,
    pub hover: Option<Hit>,
    pub mouse: (f32, f32),
    press: Option<Press>,
    pub band: Option<Band>,
    pub focus: Focus,
    pub fields: [TextInput; 3],
    pub field_rects: [Rect; 3],
    pub field_scroll: [f32; 3],
    pub caret_on: bool,
    pub rename: Option<Rename>,
    rename_next: Option<PathBuf>,
    pub menu: Option<Menu>,
    pub tip: Option<Hit>,
    pub toast: Option<(String, bool)>,
    pub job: Option<Job>,
    pub drop_hit: Option<Hit>,
    pub cut: HashSet<PathBuf>,
    /// Number of files and their total size in the selection.
    pub selection_info: (usize, u64),
    typed: (String, Option<Instant>),
    side_focus: usize,
    /// The window button being pressed.
    frame_press: Option<Cmd>,
    ops_running: u32,
    /// Actions that can be taken back, newest last.
    undo: Vec<Undo>,

    pub hovers: Fades<Hit>,
    pub presses: Fades<Hit>,
    pub selects: Fades<Name>,
    pub shows: Fades<&'static str>,
    pub enter: Tween,
    pub enter_from: (f32, f32),
    pub menu_in: Tween,
    pub side_pill: Spring,
    /// Height of the folders shown below one of the places.
    pub tree: Spring,
    tree_at: PathBuf,
    pub side_pill_h: Spring,
    pub side_scroll: Spring,
    pub tab_pill: (Spring, Spring),
    /// How far the tabs are scrolled when they don't all fit.
    pub tab_scroll: Spring,
    /// The group being folded, and how far those below still have to go.
    pub fold: (usize, Spring),
    /// The tab that was last scrolled into view.
    tab_seen: u64,
    /// Set by the view when an image is still fading in.
    pub fading_images: bool,
    /// Widths of the texts at both ends of the bottom line.
    pub footer: (f32, f32),
    pub dock: Dock,
    animating: bool,
    last_frame: Instant,

    effects: Vec<Effect>,
    next_id: u64,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app, then whatever effects it asked for.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let (hwnd, result, effects) = APP.with(|cell| {
        let mut slot = cell.try_borrow_mut().ok()?;
        let app = slot.as_mut()?;
        let result = f(app);
        Some((app.hwnd, result, std::mem::take(&mut app.effects)))
    })?;
    for effect in effects {
        run_effect(hwnd, effect);
    }
    Some(result)
}

fn post(hwnd: isize, event: Event) {
    let raw = Box::into_raw(Box::new(event));
    unsafe {
        if PostMessageW(hwnd as HWND, WM_EVENT, 0, raw as isize) == 0 {
            drop(Box::from_raw(raw));
        }
    }
}

fn run_effect(hwnd: HWND, effect: Effect) {
    match effect {
        Effect::Execute { verb, file } => {
            let dir = file.parent().unwrap_or(&file).to_path_buf();
            shell::execute(hwnd, verb, &file, "", &dir);
        }
        Effect::OpenMany(files) => {
            if files.len() > 10 {
                let text = to_wide(format!("Open all {} files?", files.len()));
                let title = to_wide("Ledge");
                let style = MB_ICONQUESTION | MB_YESNO;
                if unsafe { MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), style) } != IDYES {
                    return;
                }
            }
            for file in files {
                run_effect(hwnd, Effect::Execute { verb: None, file });
            }
        }
        Effect::Terminal(dir) => shell::open_terminal(hwnd, &dir),
        Effect::Drag(paths) => {
            com::start_drag(hwnd, &paths);
            with_app(|a| {
                a.press = None;
                a.drop_hit = None;
                a.redraw();
            });
        }
        Effect::WindowsMenu(paths, at) => {
            if !com::windows_menu(hwnd, &paths, at.x, at.y) {
                with_app(|a| a.say("Windows has no menu for this selection.", false));
            }
        }
        Effect::Close => unsafe {
            DestroyWindow(hwnd);
        },
    }
}

pub fn run() {
    unsafe {
        windows_sys::Win32::System::Com::CoInitializeEx(null(), 2);
        let _ = windows::Win32::System::Ole::OleInitialize(None);
        let instance = GetModuleHandleW(null());
        let class = to_wide("LedgeWindow");
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            hIcon: load_icon(1, SM_CXICON, SM_CYICON),
            hIconSm: load_icon(1, SM_CXSMICON, SM_CYSMICON),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        });
        let Some(gfx) = Gfx::new() else { return };
        let settings = Settings::load();
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            to_wide("Ledge").as_ptr(),
            // Without WS_SYSMENU, or Windows' own buttons would show through ours.
            WS_OVERLAPPEDWINDOW & !WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let app = App::new(hwnd, gfx, settings);
        let maximized = app.settings.maximized;
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        com::register_drop(hwnd, DropHooks { over: drag_over, leave: drag_leave, drop: drag_drop });

        folders::repair();
        let start = std::env::args_os().nth(1);
        let start = start.and_then(|a| model::start_folder(&a)).unwrap_or_else(shell::home);
        with_app(|a| {
            a.set_up();
            a.add_tab(start);
        });
        place_window(hwnd);
        ShowWindow(hwnd, if maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });

        // Once the window has settled, so starting stays quick.
        let (raw, updates) = (hwnd as isize, with_app(|a| a.settings.updates).unwrap_or(false));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            if let Some(result) = update::automatic(updates) {
                post(raw, Event::Updated { result, asked: false });
            }
        });

        message_loop(hwnd);
        com::unregister_drop(hwnd);
        APP.with(|cell| cell.borrow_mut().take());
    }
}

/// Restores the last position, or a comfortable default size.
unsafe fn place_window(hwnd: HWND) {
    let saved = with_app(|a| a.settings.window).flatten();
    if let Some([x, y, w, h]) = saved {
        let rc = RECT { left: x, top: y, right: x + w, bottom: y + h };
        // Only if that spot is still on a connected screen.
        if w > 200 && h > 200 && !MonitorFromRect(&rc, MONITOR_DEFAULTTONULL).is_null() {
            SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE);
            return;
        }
    }
    let dpi = GetDpiForWindow(hwnd) as i32;
    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE;
    SetWindowPos(hwnd, null_mut(), 0, 0, 1160 * dpi / 96, 740 * dpi / 96, flags);
}

/// Sleeps when idle; while something moves, draws once per screen refresh.
unsafe fn message_loop(hwnd: HWND) {
    let mut msg: MSG = std::mem::zeroed();
    let mut drawn = Instant::now();
    loop {
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if with_app(|a| a.step()).unwrap_or(false) {
            let start = Instant::now();
            UpdateWindow(hwnd);
            // Wait for the screen. Fast screens skip refreshes: up to about 144
            // frames a second, and no fewer than 75 when a big window is slow
            // to draw, which leaves the processor time to rest.
            let (least, most) = (Duration::from_micros(6500), Duration::from_micros(12500));
            let pace = (start.elapsed() * 4).clamp(least, most);
            loop {
                if DwmFlush() < 0 {
                    Sleep(15);
                }
                if drawn.elapsed() > pace {
                    break;
                }
            }
            drawn = Instant::now();

        } else {
            UpdateWindow(hwnd); // the last frame of an animation
            WaitMessage();
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(result) = com::menu_message(msg, wp, lp) {
        return result;
    }
    match msg {
        WM_NCCALCSIZE if wp != 0 => {
            // Keep the resize borders but take over the title bar.
            let rc = &mut (*(lp as *mut NCCALCSIZE_PARAMS)).rgrc[0];
            let top = rc.top;
            DefWindowProcW(hwnd, msg, wp, lp);
            rc.top = top;
            if IsZoomed(hwnd) != 0 {
                let dpi = GetDpiForWindow(hwnd);
                rc.top += GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
                    + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            }
            return 0;
        }
        // Windows turns the glass flat grey in inactive windows. Keep it.
        WM_NCACTIVATE => return DefWindowProcW(hwnd, msg, 1, lp),
        WM_ERASEBKGND => return 1,
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    let handled = with_app(|app| app.handle(msg, wp, lp)).flatten();
    handled.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp))
}

fn key_down(key: u16) -> bool {
    unsafe { GetKeyState(key as i32) < 0 }
}

// ---- drag and drop hooks ---------------------------------------------------

fn drag_over(info: &DropInfo) -> DropAction {
    with_app(|a| a.drop_target(info).map_or(DropAction::None, |t| t.1)).unwrap_or(DropAction::None)
}

fn drag_leave() {
    with_app(|a| {
        a.drop_hit = None;
        a.redraw();
    });
}

fn drag_drop(info: &DropInfo) -> DropAction {
    let target = with_app(|a| {
        let target = a.drop_target(info);
        a.drop_hit = None;
        a.redraw();
        target.map(|t| (a.hwnd, t.0, t.1))
    });
    let Some(Some((hwnd, dest, action))) = target else { return DropAction::None };
    let op = if action == DropAction::Move { FileOp::Move } else { FileOp::Copy };
    // Archive tools hand over files from a temporary folder and delete them as
    // soon as the drop returns, so those have to be finished before we return.
    let temp = std::env::temp_dir();
    if info.files.iter().any(|f| f.starts_with(&temp)) {
        with_app(|a| a.ops_running += 1);
        let (result, undo) = undo::perform(hwnd, op, info.files, Some(&dest), 0);
        post(hwnd as isize, Event::OpDone { result, clipboard: None, gone: HashSet::new(), undo });
    } else {
        with_app(|a| a.start_op(op, info.files.to_vec(), Some(dest), false));
    }
    action
}

impl App {
    fn new(hwnd: HWND, gfx: Gfx, settings: Settings) -> App {
        App {
            hwnd,
            generation: gfx.generation(),
            images: new_images(hwnd),
            gfx: Rc::new(gfx),
            settings,
            scale: unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0,
            size: (0.0, 0.0),
            dark: true,
            icon: 1,
            glass: false,
            tabs: Vec::new(),
            active: 0,
            side: Vec::new(),
            places: shell::places(),
            drives: Vec::new(),
            kinds: HashMap::new(),
            hits: Vec::new(),
            hover: None,
            mouse: (-1.0, -1.0),
            press: None,
            band: None,
            focus: Focus::List,
            fields: Default::default(),
            field_rects: Default::default(),
            field_scroll: [0.0; 3],
            caret_on: true,
            rename: None,
            rename_next: None,
            menu: None,
            tip: None,
            toast: None,
            job: None,
            drop_hit: None,
            cut: HashSet::new(),
            selection_info: (0, 0),
            typed: (String::new(), None),
            side_focus: 0,
            frame_press: None,
            undo: Vec::new(),
            ops_running: 0,
            hovers: Fades::new(0.14),
            presses: Fades::new(0.10),
            selects: Fades::new(0.16),
            shows: Fades::new(0.22),
            enter: Tween::done(),
            enter_from: (0.0, 0.0),
            menu_in: Tween::done(),
            side_pill: Spring::new(-100.0),
            tree: Spring::new(0.0),
            tree_at: PathBuf::new(),
            side_pill_h: Spring::new(34.0),
            side_scroll: Spring::new(0.0),
            tab_pill: (Spring::new(0.0), Spring::new(0.0)),
            tab_scroll: Spring::new(0.0),
            fold: (0, Spring::new(0.0)),
            quick: Vec::new(),
            songs: HashMap::new(),
            tab_seen: 0,
            fading_images: false,
            footer: (0.0, 0.0),
            dock: Dock::default(),
            animating: false,
            last_frame: Instant::now(),
            effects: Vec::new(),
            next_id: 1,
                    }
    }

    fn set_up(&mut self) {
        unsafe {
            // The whole window becomes glass; Windows blurs what is behind it.
            let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
            DwmExtendFrameIntoClientArea(self.hwnd, &margins);
            let acrylic: i32 = 3; // DWMSBT_TRANSIENTWINDOW
            let attribute = DWMWA_SYSTEMBACKDROP_TYPE as u32;
            self.glass = DwmSetWindowAttribute(self.hwnd, attribute, &acrylic as *const _ as _, 4) >= 0;
        }
        self.apply_theme();
        self.build_side();
        self.load_drives();
    }

    fn apply_theme(&mut self) {
        self.dark = match self.settings.theme {
            Theme::Auto => shell::system_dark(),
            Theme::Dark => true,
            Theme::Light => false,
        };
        anim::set_enabled(shell::animations_on());
        let dark = self.dark as i32;
        unsafe {
            DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &dark as *const _ as _, 4)
        };
        // Light on a dark taskbar and the other way round.
        let icon = if shell::taskbar_dark() { ICON_LIGHT } else { ICON_DARK };
        if icon != self.icon {
            self.icon = icon;
            unsafe {
                SendMessageW(self.hwnd, WM_SETICON, ICON_BIG as usize, load_icon(icon, SM_CXICON, SM_CYICON) as isize);
                SendMessageW(self.hwnd, WM_SETICON, ICON_SMALL as usize, load_icon(icon, SM_CXSMICON, SM_CYSMICON) as isize);
            }
        }
        self.redraw();
    }

    // ---- frames ------------------------------------------------------------

    /// Asks for a new frame, and for animation until everything settles.
    pub fn redraw(&mut self) {
        if !self.animating {
            self.animating = true;
            self.last_frame = Instant::now();
            // Drives animation while a menu, drag or resize runs its own loop.
            unsafe { SetTimer(self.hwnd, TIMER_FRAME, 15, None) };
        }
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Advances every animation. False once nothing is moving.
    fn step(&mut self) -> bool {
        if !self.animating {
            return false;
        }
        let dt = self.last_frame.elapsed().as_secs_f32().min(0.05);
        self.last_frame = Instant::now();
        let hover = self.hover.clone();
        if let Some(h) = &hover {
            self.hovers.set(h.clone(), true);
        }
        let mut moving = self.fading_images;
        moving |= self.hovers.tick(dt);
        moving |= self.presses.tick(dt);
        moving |= self.selects.tick(dt);
        moving |= self.shows.tick(dt);
        moving |= self.enter.tick(dt);
        moving |= self.menu_in.tick(dt);
        moving |= self.side_pill.tick(dt);
        moving |= self.side_scroll.tick(dt) | self.tree.tick(dt) | self.side_pill_h.tick(dt);
        moving |= self.tab_pill.0.tick(dt) | self.tab_pill.1.tick(dt) | self.tab_scroll.tick(dt) | self.fold.1.tick(dt);
        for tab in &mut self.tabs {
            moving |= tab.scroll.tick(dt) | tab.x.tick(dt) | tab.w.tick(dt);
        }
        // Loading and searching show a moving line.
        moving |= self.tab().searching.is_some();
        moving |= self.tab().loading.is_some_and(|t| t.elapsed() > Duration::from_millis(150));
        moving |= self.scroll_with_band();
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
            if !moving || IsIconic(self.hwnd) != 0 {
                self.animating = false;
                KillTimer(self.hwnd, TIMER_FRAME);
                return false;
            }
        }
        true
    }

    // ---- layout ------------------------------------------------------------

    pub fn card(&self) -> Rect {
        let (w, h) = self.size;
        let top = TITLE + TOOLBAR;
        let preview = self.preview_width();
        Rect::new(SIDEBAR + GAP, top, w - SIDEBAR - GAP * 2.0 - preview, h - top - GAP)
    }

    pub fn preview_width(&self) -> f32 {
        if self.size.0 < 860.0 {
            return 0.0;
        }
        self.shows.get(&"preview") * (PREVIEW + GAP)
    }

    pub fn geometry(&self) -> Geometry {
        let card = self.card();
        let pc = self.tab().is_pc();
        let list = !pc && !self.tab().grid;
        let groups = self.tab().groups.clone();
        let head = if list { HEADER } else { 0.0 };
        let view = Rect::new(card.x, card.y + head, card.w, (card.h - head - FOOTER).max(1.0));
        if list {
            return Geometry { view, cols: 1, cell: (view.w, ROW), list, groups };
        }
        let zoom = self.settings.zoom as f32;
        let (w, h) = if pc { (270.0, 96.0) } else { (zoom + 36.0, zoom + 58.0) };
        let room = view.w - 24.0;
        let cols = ((room / w) as usize).max(1);
        // Share the leftover space, so the grid always reaches both edges.
        let w = if pc { (room / cols as f32).min(340.0) } else { room / cols as f32 };
        Geometry { view, cols, cell: (w, h), list, groups }
    }

    /// Visible columns as (key, left edge, width); the name takes the rest.
    pub fn columns(&self) -> Vec<(SortKey, f32, f32)> {
        let view = self.geometry().view;
        let mut right = view.right() - 14.0;
        let mut out = Vec::new();
        let held = self.press.as_ref().map(|p| &p.cols).filter(|c| !c.is_empty());
        for (key, w) in fitting(held.unwrap_or(&self.tab().cols), &self.settings.columns, view.w - 14.0).into_iter().rev() {
            right -= w;
            out.push((key, right, w));
        }
        out.push((SortKey::Name, view.x, right - view.x));
        out
    }

    fn max_scroll(&self) -> f32 {
        let g = self.geometry();
        (g.height(self.tab().shown.len()) - g.view.h).max(0.0)
    }

    fn scroll_to(&mut self, y: f32, jump: bool) {
        let y = y.clamp(0.0, self.max_scroll());
        let scroll = &mut self.tab_mut().scroll;
        if jump {
            scroll.jump(y);
        } else {
            scroll.set(y);
        }
        self.redraw();
    }

    fn reveal(&mut self, row: usize) {
        let g = self.geometry();
        let cell = g.cell_at(row);
        let (top, bottom) = (cell.y - g.view.y, cell.bottom() - g.view.y);
        let at = self.tab().scroll.target();
        if top < at {
            self.scroll_to(top - 4.0, false);
        } else if bottom + 4.0 > at + g.view.h {
            self.scroll_to(bottom + 4.0 - g.view.h, false);
        }
    }

    /// Size and position of the scroll bar's thumb, if it is needed.
    pub fn scroll_thumb(&self) -> Option<Rect> {
        let max = self.max_scroll();
        if max < 1.0 {
            return None;
        }
        let v = self.geometry().view.inset_xy(0.0, 4.0);
        let h = (v.h * v.h / (max + v.h)).max(32.0);
        let y = v.y + (v.h - h) * (self.tab().scroll.value() / max).clamp(0.0, 1.0);
        Some(Rect::new(v.right() - 11.0, y, 8.0, h))
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub fn kind(&mut self, ext: &str, is_dir: bool) -> Rc<Kind> {
        kind_of(&mut self.kinds, ext, is_dir)
    }

    pub fn label_of(&mut self, tab: usize, index: usize) -> String {
        let e = &self.tabs[tab].entries[index];
        if let Some(d) = &e.drive {
            return d.label.clone();
        }
        let (name, dir, ext) = (e.file_name(), e.is_dir(), e.extension());
        let known = self.kind(&ext, dir).known;
        model::display_name(&name, dir, known, self.settings.show_extensions).to_string()
    }

    // ---- messages ----------------------------------------------------------

    fn handle(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let point = || {
            let (x, y) = (lp as i16 as f32, (lp >> 16) as i16 as f32);
            (x / self.scale, y / self.scale)
        };
        match msg {
            WM_PAINT => unsafe {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(self.hwnd, &mut ps);
                if !self.tabs.is_empty() {
                    self.paint(hdc);
                    if self.gfx.generation() != self.generation {
                        // The graphics driver restarted: load the pictures again.
                        self.generation = self.gfx.generation();
                        self.images = new_images(self.hwnd);
                        self.redraw();
                    }
                }
                EndPaint(self.hwnd, &ps);
            },
            WM_SIZE => {
                let (w, h) = ((lp & 0xFFFF) as i32, ((lp >> 16) & 0xFFFF) as i32);
                if w > 0 && h > 0 && !self.tabs.is_empty() {
                    self.size = (w as f32 / self.scale, h as f32 / self.scale);
                    self.settings.maximized = wp == SIZE_MAXIMIZED as usize;
                    let y = self.tab().scroll.target();
                    self.scroll_to(y, true);
                    self.layout_tabs(true);
                }
            }
            WM_GETMINMAXINFO => {
                let info = unsafe { &mut *(lp as *mut MINMAXINFO) };
                let s = self.scale;
                info.ptMinTrackSize = POINT { x: (640.0 * s) as i32, y: (460.0 * s) as i32 };
            }
            WM_DPICHANGED => {
                self.scale = (wp & 0xFFFF) as f32 / 96.0;
                let r = unsafe { &*(lp as *const RECT) };
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                // Arrives back as WM_SIZE through the queue-free fallback, so
                // set the size here as well.
                unsafe { SetWindowPos(self.hwnd, null_mut(), r.left, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
                self.measure_window();
            }
            WM_NCHITTEST => return self.hit_frame(lp),
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
                self.apply_theme();
                return None;
            }
            WM_ACTIVATE => {
                if wp & 0xFFFF == 0 {
                    self.menu = None;
                    self.finish_rename(true);
                } else {
                    self.load_drives(); // the free space may have changed
                    self.reload_side();
                }
                self.redraw();
                return None;
            }
            WM_MOUSEMOVE => self.mouse_move(point()),
            WM_MOUSELEAVE => {
                if self.press.is_none() {
                    self.mouse = (-1.0, -1.0);
                    self.set_hover(None);
                }
            }
            WM_NCMOUSEMOVE => {
                let hit = frame_button(wp).map(Hit::Button);
                if hit.is_some() {
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe { TrackMouseEvent(&mut t) };
                }
                self.set_hover(hit);
                return None;
            }
            WM_NCMOUSELEAVE => {
                if matches!(self.hover, Some(Hit::Button(Cmd::Minimize | Cmd::Maximize | Cmd::CloseWindow))) {
                    self.set_hover(None);
                }
                self.frame_press = None;
                return None;
            }
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
                self.close_menu();
                self.finish_rename(true);
                self.frame_press = frame_button(wp);
                self.frame_press?;
            }
            WM_NCLBUTTONUP => {
                let cmd = frame_button(wp)?;
                if self.frame_press.take() == Some(cmd) {
                    self.command(cmd);
                }
            }
            WM_LBUTTONDOWN => self.mouse_down(point(), false),
            WM_LBUTTONDBLCLK => self.mouse_down(point(), true),
            WM_LBUTTONUP => self.mouse_up(point()),
            WM_CAPTURECHANGED => {
                self.press = None;
                self.band = None;
                self.redraw();
            }
            WM_RBUTTONDOWN => {
                let p = point();
                self.menu = None;
                self.finish_rename(true);
                if let Some(Hit::Row(row)) = self.hit(p) {
                    if !self.is_selected(row) {
                        self.click_row(row, false, false);
                    }
                    self.focus = Focus::List;
                } else if let Some(Hit::Blank) = self.hit(p) {
                    self.clear_selection();
                }
                self.redraw();
            }
            WM_RBUTTONUP => self.context_menu(point()),
            WM_MBUTTONUP => match self.hit(point()) {
                Some(Hit::Tab(id) | Hit::TabClose(id)) => self.close_tab(id),
                Some(Hit::Row(row)) if self.tab().entry(row).is_some_and(|e| e.is_dir()) => {
                    if let Some(p) = self.tab().path_at(row) {
                        self.add_tab(p);
                    }
                }
                Some(Hit::Side(i)) => {
                    if let Some(path) = self.side.get(i).filter(|s| s.kind != SideKind::File).map(|s| s.path.clone()) {
                        self.add_tab(path);
                    }
                }
                Some(Hit::Crumb(p)) => self.add_tab(p),
                _ => {}
            },
            WM_XBUTTONUP => {
                self.finish_rename(true);
                self.command(if (wp >> 16) & 0xFFFF == 1 { Cmd::Back } else { Cmd::Forward });
                return Some(1);
            }
            WM_MOUSEWHEEL => self.wheel((wp >> 16) as i16 as f32 / 120.0, wp & MK_CONTROL_BIT != 0),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                // Holding these down must not open or close dozens of tabs.
                let repeat = lp & (1 << 30) != 0;
                if repeat && key_down(VK_CONTROL) && matches!(wp as u16, VK_T | VK_W | VK_N) {
                    return Some(0);
                }
                if !self.key(wp as u16) {
                    return None;
                }
            }
            WM_CHAR => self.character(wp as u16),
            WM_IME_STARTCOMPOSITION => {
                self.place_ime();
                return None;
            }
            WM_SETCURSOR if lp & 0xFFFF == HTCLIENT as isize => {
                let shape = match self.press.as_ref().and_then(|p| p.hit.as_ref()).or(self.hover.as_ref()) {
                    Some(Hit::Field(_)) => IDC_IBEAM,
                    Some(Hit::Resize(_)) => IDC_SIZEWE,
                    _ => IDC_ARROW,
                };
                unsafe { SetCursor(LoadCursorW(null_mut(), shape)) };
                return Some(1);
            }
            WM_TIMER => self.timer(wp),
            WM_FOLDER_CHANGED => {
                let tab = self.tabs.iter().find(|t| t.watcher.as_ref().is_some_and(|w| w.id == wp));
                if let Some(id) = tab.map(|t| t.id) {
                    self.refresh_soon(id, 150);
                }
            }
            WM_IMAGES => {
                let gfx = self.gfx.clone();
                if self.images.receive(|p| gfx.bitmap(p.w, p.h, &p.data)) {
                    self.redraw();
                }
            }
            WM_EVENT => {
                let event = *unsafe { Box::from_raw(lp as *mut Event) };
                self.event(event);
            }
            WM_DEVICECHANGE => {
                self.load_drives();
                return Some(1);
            }
            WM_CLOSE => {
                if self.ops_running > 0 {
                    self.say("Files are still being copied, moved, deleted or zipped. Let that finish or cancel it first.", true);
                } else {
                    self.save_window();
                    self.effects.push(Effect::Close);
                }
            }
            WM_ENDSESSION if wp != 0 => self.save_window(),
            _ => return None,
        }
        Some(0)
    }

    fn measure_window(&mut self) {
        unsafe {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(self.hwnd, &mut rc);
            if rc.right > 0 && rc.bottom > 0 {
                self.size = (rc.right as f32 / self.scale, rc.bottom as f32 / self.scale);
            }
        }
        self.layout_tabs(true);
        self.redraw();
    }

    fn save_window(&mut self) {
        unsafe {
            let mut p: WINDOWPLACEMENT = std::mem::zeroed();
            p.length = size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(self.hwnd, &mut p) != 0 {
                let r = p.rcNormalPosition;
                self.settings.window = Some([r.left, r.top, r.right - r.left, r.bottom - r.top]);
                self.settings.maximized = IsZoomed(self.hwnd) != 0
                    || (IsIconic(self.hwnd) != 0 && p.flags & WPF_RESTORETOMAXIMIZED != 0);
            }
        }
        self.settings.save();
    }

    /// Dragging and resizing by the parts of the title bar that are empty.
    fn hit_frame(&mut self, lp: LPARAM) -> Option<LRESULT> {
        let outside = unsafe { DefWindowProcW(self.hwnd, WM_NCHITTEST, 0, lp) };
        if outside != HTCLIENT as isize {
            return Some(outside);
        }
        let p = self.from_screen(lp as i16 as i32, (lp >> 16) as i16 as i32);
        // Saying which button this is gives Windows 11 its snap layouts menu.
        match self.hit(p) {
            Some(Hit::Button(Cmd::Minimize)) => return Some(HTMINBUTTON as isize),
            Some(Hit::Button(Cmd::Maximize)) => return Some(HTMAXBUTTON as isize),
            Some(Hit::Button(Cmd::CloseWindow)) => return Some(HTCLOSE as isize),
            _ => {}
        }
        if p.1 < 5.0 && unsafe { IsZoomed(self.hwnd) } == 0 {
            return Some(HTTOP as isize);
        }
        if p.1 < TITLE && self.menu.is_none() && self.hit(p).is_none() {
            return Some(HTCAPTION as isize);
        }
        Some(HTCLIENT as isize)
    }

    fn from_screen(&self, x: i32, y: i32) -> (f32, f32) {
        let mut p = POINT { x, y };
        unsafe { ScreenToClient(self.hwnd, &mut p) };
        (p.x as f32 / self.scale, p.y as f32 / self.scale)
    }

    fn to_screen(&self, p: (f32, f32)) -> POINT {
        let mut p = POINT { x: (p.0 * self.scale) as i32, y: (p.1 * self.scale) as i32 };
        unsafe { ClientToScreen(self.hwnd, &mut p) };
        p
    }

    fn timer(&mut self, id: usize) {
        match id {
            // Only needed when another message loop is running ours.
            TIMER_FRAME => {
                if self.last_frame.elapsed() > Duration::from_millis(40) {
                    self.step();
                }
            }
            TIMER_CARET => {
                if matches!(self.focus, Focus::Field(_)) {
                    self.caret_on = !self.caret_on;
                    unsafe { InvalidateRect(self.hwnd, null(), 0) };
                } else {
                    unsafe { KillTimer(self.hwnd, id) };
                }
            }
            TIMER_TIP => {
                unsafe { KillTimer(self.hwnd, id) };
                if self.press.is_none() && self.menu.is_none() {
                    self.tip = self.hover.clone();
                    self.shows.set("tip", true);
                    self.redraw();
                }
            }
            TIMER_VISIT => {
                unsafe { KillTimer(self.hwnd, id) };
                let path = self.tab().path.clone();
                // Not This PC or a whole drive.
                if self.settings.quick && path.parent().is_some() {
                    self.ask_quick(move || quick::visit(&path));
                }
            }
            TIMER_TOAST => {
                unsafe { KillTimer(self.hwnd, id) };
                self.shows.set("toast", false);
                self.redraw();
            }
            _ => {
                unsafe { KillTimer(self.hwnd, id) };
                let tab = (id - TIMER_REFRESH) as u64;
                let Some(at) = self.tabs.iter().position(|t| t.id == tab) else {
                    return self.redraw(); // a folder is taking a while: show it
                };
                if self.rename.is_some() || self.tabs[at].loading.is_some() || self.press.is_some() {
                    self.refresh_soon(tab, 300);
                } else if !self.tabs[at].results {
                    let path = self.tabs[at].path.clone();
                    self.load(at, path, Nav::Refresh, None);
                }
            }
        }
    }

    fn refresh_soon(&self, tab: u64, ms: u32) {
        unsafe { SetTimer(self.hwnd, TIMER_REFRESH + tab as usize, ms, None) };
    }

    /// A short message at the bottom of the window.
    pub fn say(&mut self, text: &str, problem: bool) {
        self.toast = Some((text.to_string(), problem));
        self.shows.set("toast", true);
        unsafe { SetTimer(self.hwnd, TIMER_TOAST, if problem || text.len() > 45 { 5000 } else { 2200 }, None) };
        self.redraw();
    }

    // ---- mouse -------------------------------------------------------------

    pub fn hit(&self, p: (f32, f32)) -> Option<Hit> {
        self.hits.iter().rev().find(|(r, _)| r.contains(p.0, p.1)).map(|(_, h)| h.clone())
    }

    fn set_hover(&mut self, hit: Option<Hit>) {
        if self.hover == hit {
            return;
        }
        if let Some(old) = self.hover.take() {
            self.hovers.set(old, false);
        }
        if let (Some(menu), Some(Hit::Menu(i))) = (&mut self.menu, &hit) {
            menu.hover = Some(*i);
        }
        self.hover = hit;
        self.shows.set("tip", false);
        unsafe { SetTimer(self.hwnd, TIMER_TIP, 550, None) };
        self.redraw();
    }

    fn mouse_move(&mut self, p: (f32, f32)) {
        if p == self.mouse {
            return;
        }
        if self.mouse.0 < 0.0 {
            let mut t = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe { TrackMouseEvent(&mut t) };
        }
        self.mouse = p;
        let Some(press) = &self.press else {
            let hit = self.hit(p);
            return self.set_hover(hit);
        };
        let moved = (p.0 - press.at.0).abs().max((p.1 - press.at.1).abs()) > 4.0;
        match press.hit.clone() {
            Some(Hit::Row(_)) if moved => {
                let paths = self.selected_paths();
                self.press = None;
                unsafe { ReleaseCapture() };
                if !paths.is_empty() && !self.tab().is_pc() {
                    self.effects.push(Effect::Drag(paths));
                }
            }
            Some(Hit::Blank) if moved || self.band.is_some() => self.drag_band(press.at),
            Some(Hit::Thumb) => {
                let grab = press.grab;
                if let Some(t) = self.scroll_thumb() {
                    let v = self.geometry().view.inset_xy(0.0, 4.0);
                    let at = (p.1 - grab - v.y) / (v.h - t.h).max(1.0);
                    self.scroll_to(at * self.max_scroll(), true);
                }
            }
            Some(Hit::Resize(key)) => {
                let all = self.columns();
                let name = all.last().map_or(0.0, |c| c.2);
                if let (Some(c), Some(i)) = (all.iter().find(|c| c.0 == key), key.column()) {
                    // No wider than leaves room for the name, or a column would drop out.
                    let most = (c.2 + name - NAME_ROOM).clamp(c.2, c.2.max(400.0));
                    self.settings.columns[i] = (c.1 + c.2 - p.0).clamp(40.0, most);
                    self.redraw();
                }
            }
            Some(Hit::Field(i)) => {
                let at = self.field_index(i, p.0);
                self.fields[i].click(at, true);
                self.redraw();
            }
            Some(Hit::Tab(id)) if moved => self.drag_tab(id, p.0),
            _ => {}
        }
    }

    fn mouse_down(&mut self, p: (f32, f32), double: bool) {
        self.mouse = p;
        self.shows.set("tip", false);
        unsafe { KillTimer(self.hwnd, TIMER_TIP) };
        let hit = self.hit(p);
        if self.menu.is_some() && !matches!(hit, Some(Hit::Menu(_) | Hit::Shield)) {
            // A click outside only closes the menu.
            self.close_menu();
            return;
        }
        if self.rename.is_some() && hit != Some(Hit::Field(RENAME)) {
            self.finish_rename(true);
        }
        let mut press = Press { hit: hit.clone(), at: p, collapse: None, grab: 0.0, cols: Vec::new() };
        if matches!(hit, Some(Hit::Resize(_))) {
            press.cols = self.columns().iter().map(|c| c.0).filter(|k| *k != SortKey::Name).collect();
        }
        let (ctrl, shift) = (key_down(VK_CONTROL), key_down(VK_SHIFT));
        match &hit {
            Some(Hit::Row(row)) => {
                let row = *row;
                self.set_focus(Focus::List);
                if double && !ctrl && !shift && self.is_selected(row) {
                    self.click_row(row, false, false);
                    self.command(Cmd::Open);
                    return;
                }
                if self.is_selected(row) && !shift {
                    // Could be the start of a drag, so keep the selection for now.
                    press.collapse = self.tab().entry(row).map(|e| (e.wide().clone(), ctrl));
                    self.tab_mut().focus = Some(row);
                } else {
                    self.click_row(row, ctrl, shift);
                }
            }
            Some(Hit::Blank) => {
                self.set_focus(Focus::List);
                if !ctrl && !shift {
                    self.clear_selection();
                }
            }
            Some(Hit::Field(i)) => {
                let i = *i;
                let at = self.field_index(i, p.0);
                if self.focus != Focus::Field(i) {
                    self.set_focus(Focus::Field(i));
                    if i == ADDRESS {
                        self.fields[i].select_all();
                        press.hit = None;
                    } else {
                        self.fields[i].click(at, false);
                    }
                } else if double {
                    self.fields[i].select_word(at);
                } else {
                    self.fields[i].click(at, shift);
                }
            }
            Some(Hit::Tab(id)) => self.activate(*id),
            Some(Hit::Thumb) => press.grab = p.1 - self.scroll_thumb().map_or(p.1, |t| t.y),
            Some(Hit::Track) => {
                let page = self.geometry().view.h * 0.9;
                let up = self.scroll_thumb().is_some_and(|t| p.1 < t.y);
                let at = self.tab().scroll.target();
                self.scroll_to(if up { at - page } else { at + page }, false);
            }
            Some(h) => self.presses.set(h.clone(), true),
            None => {}
        }
        if self.focus == Focus::Field(ADDRESS) && hit != Some(Hit::Field(ADDRESS)) {
            self.set_focus(Focus::List);
        }
        self.press = Some(press);
        unsafe { SetCapture(self.hwnd) };
        self.redraw();
    }

    fn mouse_up(&mut self, p: (f32, f32)) {
        let Some(press) = self.press.take() else { return };
        unsafe { ReleaseCapture() };
        if let Some(h) = &press.hit {
            self.presses.set(h.clone(), false);
        }
        self.band = None;
        self.redraw();
        let collapse = press.collapse.and_then(|(name, ctrl)| Some((self.tab().row_of(&name)?, ctrl)));
        if let Some((row, ctrl)) = collapse {
            self.click_row(row, ctrl, false);
        }
        if matches!(press.hit, Some(Hit::Resize(_))) {
            self.settings.save();
        }
        let hit = self.hit(p);
        self.set_hover(hit.clone());
        if hit != press.hit {
            return;
        }
        match hit {
            Some(Hit::Button(cmd) | Hit::Dock(cmd)) => self.command(cmd),
            Some(Hit::TabClose(id)) => self.close_tab(id),
            Some(Hit::Crumb(path)) => self.navigate(path),
            Some(Hit::Side(i)) => {
                self.side_focus = i;
                self.open_side(i);
            }
            Some(Hit::SideTree) => self.show_tree(!self.settings.tree),
            Some(Hit::Group(i)) => self.fold_group(i),
            Some(Hit::Header(key)) => self.command(Cmd::Sort(key)),
            Some(Hit::Menu(i)) => self.choose(i),
            _ => {}
        }
    }

    fn wheel(&mut self, turns: f32, ctrl: bool) {
        if self.menu.is_some() {
            return self.close_menu();
        }
        if ctrl {
            if self.tab().grid && !self.tab().is_pc() {
                let zoom = self.settings.zoom as f32 + turns * 16.0;
                self.settings.zoom = (zoom as u32).clamp(64, 200);
                self.settings.save();
                let y = self.tab().scroll.target();
                self.scroll_to(y, true);
            }
            return;
        }
        if self.mouse.1 < TITLE {
            return self.scroll_tabs(self.tab_scroll.target() - turns * TAB_MIN, false);
        }
        if self.mouse.0 < SIDEBAR && self.mouse.1 > TITLE + TOOLBAR {
            let y = self.side_scroll.target() - turns * 60.0;
            self.side_scroll.set(y.clamp(0.0, self.side_room()));
            return self.redraw();
        }
        let step = if self.geometry().list { ROW * 3.0 } else { 120.0 };
        let y = self.tab().scroll.target() - turns * step;
        self.scroll_to(y, false);
        // What is under the pointer changes as the list moves.
        self.shows.set("tip", false);
    }

    fn drag_band(&mut self, at: (f32, f32)) {
        let scroll = self.tab().scroll.value();
        let to = (self.mouse.0, self.mouse.1 + scroll);
        match &mut self.band {
            Some(band) => band.to = to,
            None => {
                let base = self.tab().selected.clone();
                self.band = Some(Band { from: (at.0, at.1 + scroll), to, base });
            }
        }
        self.select_band();
        self.redraw();
    }

    fn select_band(&mut self) {
        let Some(band) = &self.band else { return };
        let area = band.rect();
        let g = self.geometry();
        let mut selected = band.base.clone();
        for row in g.rows_between(area.y, area.bottom(), self.tab().shown.len()) {
            if g.cell_at(row).intersects(&area) {
                if let Some(e) = self.tab().entry(row) {
                    selected.insert(e.wide().clone());
                }
            }
        }
        self.tab_mut().selected = selected;
        self.selection_changed();
    }

    /// Scrolls when a rubber band is pulled past the edge.
    fn scroll_with_band(&mut self) -> bool {
        if self.band.is_none() {
            return false;
        }
        let v = self.geometry().view;
        let over = (self.mouse.1 - v.bottom()).max(0.0) - (v.y - self.mouse.1).max(0.0);
        if over == 0.0 {
            return false;
        }
        let y = self.tab().scroll.value() + over.clamp(-40.0, 40.0) * 0.4;
        self.scroll_to(y, true);
        let scroll = self.tab().scroll.value();
        let to = (self.mouse.0, self.mouse.1 + scroll);
        if let Some(band) = &mut self.band {
            band.to = to;
        }
        self.select_band();
        true
    }

    fn drag_tab(&mut self, id: u64, x: f32) {
        let Some(at) = self.tabs.iter().position(|t| t.id == id) else { return };
        let x = x + self.tab_scroll.value();
        let over = self.tabs.iter().position(|t| x >= t.x.target() && x < t.x.target() + t.w.target());
        if let Some(over) = over.filter(|&o| o != at) {
            let tab = self.tabs.remove(at);
            self.tabs.insert(over, tab);
            self.active = over;
            self.layout_tabs(false);
        }
    }

    // ---- selection ---------------------------------------------------------

    fn is_selected(&self, row: usize) -> bool {
        self.tab().entry(row).is_some_and(|e| self.tab().selected.contains(e.wide()))
    }

    pub fn selected_rows(&self) -> Vec<usize> {
        let tab = self.tab();
        if tab.selected.is_empty() {
            return Vec::new();
        }
        (0..tab.shown.len()).filter(|&r| self.is_selected(r)).collect()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_rows().into_iter().filter_map(|r| self.tab().path_at(r)).collect()
    }

    fn click_row(&mut self, row: usize, ctrl: bool, shift: bool) {
        let tab = self.tab_mut();
        let Some(name) = tab.entry(row).map(|e| e.wide().clone()) else { return };
        if shift {
            let anchor = tab.anchor.as_ref().and_then(|n| tab.row_of(n));
            let from = anchor.or(tab.focus).unwrap_or(row).min(tab.shown.len() - 1);
            if !ctrl {
                tab.selected.clear();
            }
            for r in from.min(row)..=from.max(row) {
                let name = tab.entries[tab.shown[r]].wide().clone();
                tab.selected.insert(name);
            }
            tab.anchor = tab.entry(from).map(|e| e.wide().clone());
        } else {
            tab.anchor = Some(name.clone());
            if ctrl {
                if !tab.selected.remove(&name) {
                    tab.selected.insert(name);
                }
            } else {
                tab.selected.clear();
                tab.selected.insert(name);
            }
        }
        tab.focus = Some(row);
        self.selection_changed();
    }

    fn clear_selection(&mut self) {
        self.tab_mut().selected.clear();
        self.selection_changed();
    }

    fn selection_changed(&mut self) {
        let tab = self.tab();
        let mut info = (0, 0);
        if !tab.selected.is_empty() {
            for e in tab.shown.iter().map(|&i| &tab.entries[i]) {
                if !e.is_dir() && tab.selected.contains(e.wide()) {
                    info = (info.0 + 1, info.1 + e.size);
                }
            }
        }
        self.selection_info = info;
        self.redraw();
    }

    // ---- keyboard ----------------------------------------------------------

    pub fn set_focus(&mut self, focus: Focus) {
        if self.focus == Focus::Field(RENAME) && focus != self.focus {
            self.finish_rename(true);
        }
        if let Focus::Field(i) = focus {
            if i == ADDRESS && self.focus != focus {
                let path = self.tab().path.to_string_lossy().into_owned();
                self.fields[ADDRESS].set(&path);
                self.fields[ADDRESS].select_all();
            }
            self.caret_on = true;
            unsafe { SetTimer(self.hwnd, TIMER_CARET, 530, None) };
        }
        self.focus = focus;
        self.shows.set("address", focus == Focus::Field(ADDRESS));
        self.shows.set("search", focus == Focus::Field(SEARCH));
        self.redraw();
    }

    /// Which character of a text field is at this x position.
    fn field_index(&self, field: usize, x: f32) -> usize {
        let input = &self.fields[field];
        let font = crate::gfx::Font::Body;
        let x = x - self.field_rects[field].x + self.field_scroll[field];
        let mut left = 0.0;
        for i in 1..=input.len() {
            let right = self.gfx.measure(&input.prefix(i), font);
            if x < (left + right) / 2.0 {
                return i - 1;
            }
            left = right;
        }
        input.len()
    }

    fn place_ime(&self) {
        let Focus::Field(i) = self.focus else { return };
        let r = self.field_rects[i];
        let caret = self.gfx.measure(&self.fields[i].prefix(self.fields[i].caret()), crate::gfx::Font::Body);
        let at = POINT {
            x: ((r.x + caret - self.field_scroll[i]) * self.scale) as i32,
            y: (r.y * self.scale) as i32,
        };
        unsafe {
            let ime = ImmGetContext(self.hwnd);
            let form = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: at, rcArea: std::mem::zeroed() };
            ImmSetCompositionWindow(ime, &form);
            ImmReleaseContext(self.hwnd, ime);
        }
    }

    fn character(&mut self, unit: u16) {
        if key_down(VK_CONTROL) && !key_down(VK_MENU) {
            return;
        }
        if self.menu.is_some() {
            return;
        }
        match self.focus {
            Focus::Field(i) => {
                self.caret_on = true;
                if self.fields[i].unit(unit) {
                    self.field_changed(i);
                }
                self.redraw();
            }
            Focus::List if unit >= 32 => self.type_ahead(unit),
            _ => {}
        }
    }

    /// Jumps to a file by typing the start of its name.
    fn type_ahead(&mut self, unit: u16) {
        let Some(c) = char::from_u32(unit as u32) else { return };
        let fresh = self.typed.1.is_none_or(|t| t.elapsed() > Duration::from_millis(900));
        if fresh {
            if c == ' ' {
                return;
            }
            self.typed.0.clear();
        }
        self.typed.0.extend(c.to_lowercase());
        self.typed.1 = Some(Instant::now());
        let tab = self.tab();
        let count = tab.shown.len();
        if count == 0 {
            return;
        }
        // A new letter moves on from the current file; more letters refine it.
        let start = tab.focus.map_or(0, |f| if fresh { f + 1 } else { f });
        let found = (0..count).map(|n| (start + n) % count).find(|&r| {
            tab.entry(r).is_some_and(|e| {
                let label = e.drive.as_ref().map_or_else(|| e.file_name(), |d| d.label.clone());
                label.to_lowercase().starts_with(&self.typed.0)
            })
        });
        if let Some(row) = found {
            self.click_row(row, false, false);
            self.reveal(row);
        }
    }

    /// True if the key was used.
    fn key(&mut self, key: u16) -> bool {
        let (ctrl, shift, alt) = (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU));
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        self.shows.set("tip", false);
        if let Focus::Field(i) = self.focus {
            if self.field_key(i, key, ctrl, shift, alt) {
                return true;
            }
            if i == RENAME {
                return false;
            }
        }
        let cmd = match (ctrl, shift, alt, key) {
            (false, false, true, VK_LEFT) => Cmd::Back,
            (false, false, true, VK_RIGHT) => Cmd::Forward,
            (false, false, true, VK_UP) => Cmd::Up,
            (false, _, false, VK_F5) | (true, false, false, VK_R) => Cmd::Refresh,
            (true, false, false, VK_T) => Cmd::NewTab,
            (true, false, false, VK_W) => Cmd::CloseTab,
            (true, _, false, VK_TAB) => {
                let n = self.tabs.len();
                let next = (self.active + if shift { n - 1 } else { 1 }) % n;
                self.activate(self.tabs[next].id);
                return true;
            }
            (true, false, false, VK_L) | (false, false, true, VK_D) | (false, false, false, VK_F4) => {
                self.set_focus(Focus::Field(ADDRESS));
                return true;
            }
            (true, false, false, VK_F | VK_E) | (false, false, false, VK_F3) => {
                self.set_focus(Focus::Field(SEARCH));
                self.fields[SEARCH].select_all();
                return true;
            }
            (true, false, false, VK_Z) if !matches!(self.focus, Focus::Field(_)) => Cmd::Undo,
            (true, false, false, VK_D) if !matches!(self.focus, Focus::Field(_)) => Cmd::Favorite,
            (true, false, false, VK_H) => Cmd::Hidden,
            (true, true, false, VK_E) => Cmd::Extensions,
            (true, true, false, VK_N) => Cmd::NewFolder,
            (true, false, false, VK_1) => Cmd::ListView,
            (true, false, false, VK_2) => Cmd::GridView,
            (false, false, true, VK_P) => Cmd::Preview,
            (false, _, false, VK_TAB) => {
                self.cycle_focus(shift);
                return true;
            }
            _ if matches!(self.focus, Focus::Field(_)) => return false,
            _ => return if self.focus == Focus::Side { self.side_key(key) } else { self.list_key(key, ctrl, shift, alt) },
        };
        self.command(cmd);
        true
    }

    fn cycle_focus(&mut self, backwards: bool) {
        let stops = [Focus::Field(ADDRESS), Focus::Field(SEARCH), Focus::Side, Focus::List];
        let at = stops.iter().position(|&s| s == self.focus).unwrap_or(3);
        self.set_focus(stops[(at + if backwards { 3 } else { 1 }) % 4]);
        if self.focus == Focus::Field(SEARCH) {
            self.fields[SEARCH].select_all();
        }
        if self.focus == Focus::List && self.tab().focus.is_none() && !self.tab().shown.is_empty() {
            self.click_row(0, false, false);
        }
    }

    pub fn side_focused(&self) -> Option<usize> {
        (self.focus == Focus::Side).then_some(self.side_focus)
    }

    fn side_key(&mut self, key: u16) -> bool {
        match key {
            VK_UP | VK_DOWN => {
                let seen = |i: &usize| self.settings.tree || self.side[*i].depth == 0;
                let next = if key == VK_UP {
                    (0..self.side_focus.min(self.side.len())).rev().find(seen)
                } else {
                    (self.side_focus + 1..self.side.len()).find(seen)
                };
                self.side_focus = next.unwrap_or(self.side_focus);
            }
            VK_LEFT => self.show_tree(false),
            VK_RIGHT => self.show_tree(true),
            VK_RETURN | VK_SPACE => {
                self.open_side(self.side_focus);
                self.set_focus(Focus::List);
            }
            VK_ESCAPE => self.set_focus(Focus::List),
            _ => return false,
        }
        self.redraw();
        true
    }

    fn list_key(&mut self, key: u16, ctrl: bool, shift: bool, alt: bool) -> bool {
        let cmd = match (ctrl, shift, alt, key) {
            (false, false, false, VK_RETURN) => Cmd::Open,
            (true, false, false, VK_RETURN) => Cmd::OpenTab,
            (false, false, true, VK_RETURN) => Cmd::Properties,
            (false, false, false, VK_BACK) => Cmd::Up,
            (false, false, false, VK_F2) => Cmd::Rename,
            (false, false, false, VK_DELETE) => Cmd::Delete,
            (false, true, false, VK_DELETE) => Cmd::DeleteForever,
            (true, false, false, VK_A) => Cmd::SelectAll,
            (true, false, false, VK_C) => Cmd::Copy,
            (true, false, false, VK_X) => Cmd::Cut,
            (true, false, false, VK_V) => Cmd::Paste,
            (true, true, false, VK_C) => Cmd::CopyPath,
            (false, false, false, VK_APPS) | (false, true, false, VK_F10) => Cmd::ContextMenu,
            (_, _, false, _) => return self.move_key(key, ctrl, shift),
            _ => return false,
        };
        self.command(cmd);
        true
    }

    fn move_key(&mut self, key: u16, ctrl: bool, shift: bool) -> bool {
        let g = self.geometry();
        let count = self.tab().shown.len();
        if key == VK_ESCAPE {
            if self.tab().results || !self.tab().filter.is_empty() {
                self.command(Cmd::ClearSearch);
            } else {
                self.clear_selection();
            }
            return true;
        }
        if count == 0 {
            return false;
        }
        let at = self.tab().focus.map(|f| f.min(count - 1));
        let page = ((g.view.h / g.cell.1) as usize).max(1) * g.cols;
        let from = at.unwrap_or(0);
        let to = match key {
            VK_SPACE => {
                self.click_row(from, ctrl, shift);
                return true;
            }
            VK_UP | VK_DOWN => g.vertical(from, key == VK_DOWN, count),
            VK_LEFT if !g.list => from.saturating_sub(1),
            VK_RIGHT if !g.list => (from + 1).min(count - 1),
            VK_HOME => 0,
            VK_END => count - 1,
            VK_PRIOR => from.saturating_sub(page),
            VK_NEXT => (from + page).min(count - 1),
            _ => return false,
        };
        let to = if at.is_none() && !matches!(key, VK_END) { 0 } else { to };
        if ctrl && !shift {
            self.tab_mut().focus = Some(to);
        } else {
            self.click_row(to, false, shift);
        }
        self.reveal(to);
        true
    }

    fn field_key(&mut self, i: usize, key: u16, ctrl: bool, shift: bool, alt: bool) -> bool {
        if alt {
            return false;
        }
        self.caret_on = true;
        let edit = match key {
            VK_LEFT => Some(EditKey::Left),
            VK_RIGHT => Some(EditKey::Right),
            VK_HOME => Some(EditKey::Home),
            VK_END => Some(EditKey::End),
            VK_BACK => Some(EditKey::Backspace),
            VK_DELETE => Some(EditKey::Delete),
            _ => None,
        };
        if let Some(edit) = edit {
            if self.fields[i].key(edit, shift, ctrl) {
                self.field_changed(i);
            }
            self.redraw();
            return true;
        }
        match (ctrl, key) {
            (true, VK_A) => self.fields[i].select_all(),
            (true, VK_C | VK_X) => {
                let text = self.fields[i].selected();
                if !text.is_empty() && shell::clipboard_set_text(self.hwnd, text.as_ref()) && key == VK_X {
                    self.fields[i].insert("");
                    self.field_changed(i);
                }
            }
            (true, VK_V) => {
                if let Some(text) = shell::clipboard_get_text(self.hwnd) {
                    self.fields[i].insert(&text);
                    self.field_changed(i);
                }
            }
            (false, VK_RETURN) => self.field_enter(i),
            (false, VK_ESCAPE) => match i {
                RENAME => {
                    self.finish_rename(false);
                    self.focus = Focus::List;
                }
                SEARCH => {
                    self.set_focus(Focus::List);
                    self.command(Cmd::ClearSearch);
                }
                _ => self.set_focus(Focus::List),
            },
            (false, VK_DOWN) if i == SEARCH => {
                self.set_focus(Focus::List);
                if !self.tab().shown.is_empty() {
                    self.click_row(0, false, false);
                }
            }
            (false, VK_UP | VK_DOWN) => {}
            (false, VK_TAB) if i == RENAME => {
                // Straight on to the next file, like Explorer.
                let next = self.tab().focus.map(|f| f + 1);
                self.finish_rename(true);
                self.focus = Focus::List;
                if let Some(row) = next.filter(|&r| r < self.tab().shown.len()) {
                    self.click_row(row, false, false);
                    self.start_rename(row);
                }
            }
            _ => return false,
        }
        self.redraw();
        true
    }

    fn field_enter(&mut self, i: usize) {
        match i {
            ADDRESS => {
                let text = shell::expand_environment(&self.fields[ADDRESS].text());
                let target = if text.trim().eq_ignore_ascii_case("this pc") {
                    Some(PathBuf::new())
                } else {
                    model::resolve_input(&text, &self.tab().path)
                };
                self.set_focus(Focus::List);
                if let Some(target) = target {
                    self.navigate(target);
                }
            }
            SEARCH => self.start_search(),
            _ => {
                self.finish_rename(true);
                self.focus = Focus::List;
            }
        }
    }

    fn field_changed(&mut self, i: usize) {
        if i != SEARCH {
            return;
        }
        let text = self.fields[SEARCH].text();
        if self.tab().results {
            self.tab_mut().filter = text;
            // Typing again goes back to filtering this folder.
            let (at, path) = (self.active, self.tab().path.clone());
            self.load(at, path, Nav::Refresh, None);
        } else {
            self.keep_focus(self.active, |t| t.filter = text);
            self.scroll_to(0.0, true);
        }
    }

    // ---- menus -------------------------------------------------------------

    fn open_menu(&mut self, items: Vec<MenuItem>, at: (f32, f32), target: Option<PathBuf>) {
        let height: f32 = items.iter().map(|i| if matches!(i, MenuItem::Line) { 9.0 } else { 32.0 }).sum();
        let (w, h) = (268.0, height + 12.0);
        let x = at.0.min(self.size.0 - w - 8.0).max(8.0);
        let y = at.1.min(self.size.1 - h - 8.0).max(8.0);
        self.menu = Some(Menu { items, rect: Rect::new(x, y, w, h), hover: None, target });
        self.menu_in = Tween::start(0.16);
        self.shows.set("tip", false);
        self.redraw();
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.redraw();
    }

    fn menu_key(&mut self, key: u16) -> bool {
        let Some(menu) = &mut self.menu else { return false };
        let usable: Vec<usize> = menu
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| matches!(i, MenuItem::Item { on: true, .. }))
            .map(|(i, _)| i)
            .collect();
        let at = menu.hover.and_then(|h| usable.iter().position(|&u| u == h));
        let n = usable.len();
        match key {
            VK_ESCAPE | VK_MENU | VK_LEFT => self.close_menu(),
            VK_DOWN if n > 0 => menu.hover = Some(usable[at.map_or(0, |a| (a + 1) % n)]),
            VK_UP if n > 0 => menu.hover = Some(usable[at.map_or(n - 1, |a| (a + n - 1) % n)]),
            VK_RETURN | VK_SPACE => {
                if let Some(h) = menu.hover {
                    self.choose(h);
                }
            }
            _ => {}
        }
        self.redraw();
        true
    }

    fn choose(&mut self, index: usize) {
        let Some(menu) = &self.menu else { return };
        let Some(&MenuItem::Item { cmd, on: true, .. }) = menu.items.get(index) else { return };
        if matches!(cmd, Cmd::Column(_) | Cmd::DefaultColumns) {
            // Stays open, to choose several.
            self.command(cmd);
            let items = self.column_items();
            if let Some(menu) = &mut self.menu {
                menu.items = items;
            }
            return;
        }
        let menu = self.menu.take();
        let target = menu.and_then(|m| m.target);
        match (cmd, target) {
            (Cmd::OpenTab, Some(path)) => self.add_tab(path),
            (Cmd::Open, Some(path)) => self.navigate(path),
            (Cmd::Pin | Cmd::Unpin, Some(path)) => self.favorite(vec![(path, false)], cmd == Cmd::Pin),
            (Cmd::Reveal, Some(path)) => self.navigate(path),
            (Cmd::OpenFile, Some(file)) => self.effects.push(Effect::Execute { verb: None, file }),
            (Cmd::Forget, Some(path)) => self.ask_quick(move || quick::forget(&path)),
            (Cmd::Properties, Some(file)) => {
                self.effects.push(Effect::Execute { verb: Some("properties"), file })
            }
            _ => self.command(cmd),
        }
        self.redraw();
    }

    fn context_menu(&mut self, p: (f32, f32)) {
        match self.hit(p) {
            Some(Hit::Side(i)) => {
                let Some(s) = self.side.get(i) else { return };
                let (path, kind, real) = (s.path.clone(), s.kind, !s.path.as_os_str().is_empty());
                let mut items = if kind == SideKind::File {
                    vec![
                        item("\u{E8E5}", "Open", "", Cmd::OpenFile),
                        item("\u{E838}", "Show in folder", "", Cmd::Reveal),
                    ]
                } else {
                    vec![
                        item("\u{E838}", "Open", "", Cmd::Open),
                        item("\u{E8A7}", "Open in new tab", "", Cmd::OpenTab),
                    ]
                };
                match kind {
                    SideKind::Favorite | SideKind::File => {
                        items.push(item("\u{E8D9}", "Remove from favorites", "", Cmd::Unpin));
                    }
                    SideKind::Quick => {
                        items.push(item("\u{E734}", "Add to favorites", "", Cmd::Pin));
                        items.push(item("\u{E711}", "Remove from quick access", "", Cmd::Forget));
                    }
                    SideKind::Place => {}
                }
                if real {
                    items.push(MenuItem::Line);
                    items.push(item("\u{E946}", "Properties", "", Cmd::Properties));
                }
                self.open_menu(items, p, Some(path));
            }
            Some(Hit::Tab(id) | Hit::TabClose(id)) => {
                let items = vec![
                    item("\u{E8BB}", "Close tab", "", Cmd::CloseThis(id)),
                    enabled(item("", "Close other tabs", "", Cmd::CloseOthers(id)), self.tabs.len() > 1),
                ];
                self.open_menu(items, p, None);
            }
            Some(Hit::Group(_)) => {
                let closed = self.tab().closed.len();
                let items = vec![
                    enabled(item("\u{E70E}", "Collapse all groups", "", Cmd::OpenGroups(false)), closed < self.tab().groups.len()),
                    enabled(item("\u{E70D}", "Expand all groups", "", Cmd::OpenGroups(true)), closed > 0),
                ];
                self.open_menu(items, p, None);
            }
            Some(Hit::Header(_) | Hit::Resize(_)) if self.tab().can_choose_columns() => {
                let items = self.column_items();
                self.open_menu(items, p, None);
            }
            Some(Hit::Row(_) | Hit::Blank) => self.file_menu(p),
            _ => {}
        }
    }

    fn column_items(&self) -> Vec<MenuItem> {
        let t = self.tab();
        let label = |key: SortKey| if key == SortKey::Track { "Track number" } else { key.label() };
        let one = |&key: &SortKey| checked(item("", label(key), "", Cmd::Column(key)), t.cols.contains(&key));
        let mut items: Vec<_> = COLUMNS.iter().map(one).collect();
        items.push(MenuItem::Line);
        let own = self.settings.shown.iter().any(|(p, _)| same_path(p, &t.path));
        items.push(enabled(item("\u{E777}", "Default columns", "", Cmd::DefaultColumns), own));
        items
    }

    fn file_menu(&mut self, p: (f32, f32)) {
        let rows = self.selected_rows();
        let pc = self.tab().is_pc();
        let one = rows.len() == 1;
        let dir = one && self.tab().entry(rows[0]).is_some_and(|e| e.is_dir());
        let mut items = Vec::new();
        if !rows.is_empty() {
            items.push(item("\u{E8E5}", "Open", "Enter", Cmd::Open));
            if dir {
                items.push(item("\u{E8A7}", "Open in new tab", "Ctrl+Enter", Cmd::OpenTab));
            } else if one {
                items.push(item("\u{E7AC}", "Open with\u{2026}", "", Cmd::OpenWith));
            }
            let zip = one && self.tab().entry(rows[0]).is_some_and(|e| e.extension() == "zip");
            if zip {
                items.push(enabled(item("\u{E8B7}", "Extract all", "", Cmd::Extract), self.job.is_none()));
            }
            items.push(self.favorite_item());
            if !pc {
                items.push(MenuItem::Line);
                items.push(item("\u{E8C6}", "Cut", "Ctrl+X", Cmd::Cut));
                items.push(item("\u{E8C8}", "Copy", "Ctrl+C", Cmd::Copy));
                items.push(item("\u{E71B}", "Copy path", "Ctrl+Shift+C", Cmd::CopyPath));
                if one {
                    items.push(item("\u{E8AC}", "Rename", "F2", Cmd::Rename));
                }
                items.push(item("\u{E74D}", "Delete", "Del", Cmd::Delete));
                items.push(enabled(item("\u{F012}", "Compress to ZIP file", "", Cmd::Compress), self.job.is_none()));
            }
            items.push(MenuItem::Line);
            items.push(item("\u{E946}", "Properties", "Alt+Enter", Cmd::Properties));
            items.push(item("\u{E712}", "Show Windows menu", "", Cmd::WindowsMenu));
        } else if pc {
            items.push(item("\u{E72C}", "Refresh", "F5", Cmd::Refresh));
        } else {
            let paste = shell::clipboard_has_files() && !self.tab().results;
            items.push(enabled(item("\u{E77F}", "Paste", "Ctrl+V", Cmd::Paste), paste));
            items.push(self.undo_item());
            items.push(MenuItem::Line);
            items.push(item("\u{E8F4}", "New folder", "Ctrl+Shift+N", Cmd::NewFolder));
            items.push(item("\u{E8A5}", "New text file", "", Cmd::NewFile));
            items.push(MenuItem::Line);
            items.push(item("\u{E8B3}", "Select all", "Ctrl+A", Cmd::SelectAll));
            items.push(item("\u{E72C}", "Refresh", "F5", Cmd::Refresh));
            items.push(self.favorite_item());
            items.push(item("\u{E756}", "Open in terminal", "", Cmd::Terminal));
            items.push(item("\u{E71B}", "Copy path", "Ctrl+Shift+C", Cmd::CopyPath));
            items.push(MenuItem::Line);
            items.push(item("\u{E946}", "Properties", "Alt+Enter", Cmd::Properties));
            items.push(item("\u{E712}", "Show Windows menu", "", Cmd::WindowsMenu));
        }
        self.open_menu(items, p, None);
    }

    fn more_menu(&mut self) {
        let s = &self.settings;
        let mut items = vec![
            self.undo_item(),
            MenuItem::Line,
            checked(item("", "File name extensions", "Ctrl+Shift+E", Cmd::Extensions), s.show_extensions),
            checked(item("", "Hidden files", "Ctrl+H", Cmd::Hidden), s.show_hidden),
            checked(item("", "Preview pane", "Alt+P", Cmd::Preview), s.preview),
            checked(item("", "Quick access", "", Cmd::QuickAccess), s.quick),
            MenuItem::Line,
        ];
        let sort = sort_label(self.sort_of(self.active).0);
        let theme = THEMES.iter().find(|(t, _)| *t == s.theme).map_or("", |(_, l)| l);
        let limit = if s.max_tabs == 0 { "No limit".into() } else { s.max_tabs.to_string() };
        items.push(item("\u{E8CB}", &format!("Sort by: {sort}\u{2026}"), "", Cmd::SortMenu));
        let by = self.group_of(&self.tab().path);
        let by = GROUPS.iter().find(|(g, _)| *g == by).map_or("", |(_, l)| l);
        let group = item("\u{E8FD}", &format!("Group by: {by}\u{2026}"), "", Cmd::GroupMenu);
        items.push(enabled(group, !self.tab().is_pc()));
        let columns = item("\u{E90D}", "Columns\u{2026}", "", Cmd::ColumnMenu);
        items.push(enabled(columns, self.geometry().list && self.tab().can_choose_columns()));
        items.push(item("\u{E790}", &format!("Theme: {theme}\u{2026}"), "", Cmd::ThemeMenu));
        items.push(item("\u{E8A9}", &format!("Tab limit: {limit}\u{2026}"), "", Cmd::LimitMenu));
        items.push(MenuItem::Line);
        items.push(checked(item("", "Open folders with Ledge", "", Cmd::Folders), folders::current().is_some()));
        items.push(checked(item("", "Update automatically", "", Cmd::AutoUpdate), s.updates));
        items.push(item("", "Check for updates", "", Cmd::CheckUpdates));
        self.open_menu(items, self.below(Cmd::MoreMenu), None);
    }

    /// One of the choices behind an item of that menu.
    fn choice_menu(&mut self, cmd: Cmd) {
        let s = &self.settings;
        let items = match cmd {
            Cmd::SortMenu => {
                let now = self.sort_of(self.active).0;
                let songs = self.tab().cols.iter().copied().filter(|k| k.of_songs());
                let all = SORTS.into_iter().chain(songs);
                all.map(|k| checked(item("", sort_label(k), "", Cmd::Sort(k)), k == now)).collect()
            }
            Cmd::ColumnMenu => self.column_items(),
            Cmd::GroupMenu => {
                let by = self.group_of(&self.tab().path);
                GROUPS.iter().map(|&(g, l)| checked(item("", l, "", Cmd::GroupBy(g)), by == g)).collect()
            }
            Cmd::ThemeMenu => THEMES.iter().map(|&(t, l)| checked(item("", l, "", Cmd::Theme(t)), s.theme == t)).collect(),
            _ => {
                let label = |n: usize| if n == 0 { "No limit".into() } else { format!("Up to {n} tabs") };
                let all = TAB_LIMITS.into_iter().chain([0]);
                all.map(|n| checked(item("", &label(n), "", Cmd::Limit(n)), s.max_tabs == n)).collect()
            }
        };
        self.open_menu(items, self.below(Cmd::MoreMenu), None);
    }

    /// Where a toolbar button's menu goes.
    fn below(&self, cmd: Cmd) -> (f32, f32) {
        let hit = Hit::Button(cmd);
        let r = self.hits.iter().find(|(_, h)| *h == hit).map(|(r, _)| *r);
        r.map_or((self.size.0, TITLE + TOOLBAR), |r| (r.x, r.bottom() + 6.0))
    }

    // ---- commands ----------------------------------------------------------

    pub fn command(&mut self, cmd: Cmd) {
        let here = self.tab().path.clone();
        let pc = self.tab().is_pc();
        self.redraw();
        match cmd {
            Cmd::Back => {
                if let Some(p) = self.tab().back.last().cloned() {
                    self.load(self.active, p, Nav::Back, Some(here));
                }
            }
            Cmd::Forward => {
                if let Some(p) = self.tab().forward.last().cloned() {
                    self.load(self.active, p, Nav::Forward, None);
                }
            }
            Cmd::Up if self.tab().results => self.command(Cmd::ClearSearch),
            Cmd::Up if !pc => {
                let parent = here.parent().map(Path::to_path_buf).unwrap_or_default();
                self.load(self.active, parent, Nav::New, Some(here));
            }
            Cmd::Refresh => {
                self.load_drives();
                if self.tab().results {
                    self.start_search();
                } else {
                    self.load(self.active, here, Nav::Refresh, None);
                }
            }
            Cmd::NewTab => self.add_tab(here),
            Cmd::CloseTab => self.close_tab(self.tab().id),
            Cmd::CloseThis(id) => self.close_tab(id),
            Cmd::CloseOthers(id) => {
                self.activate(id);
                self.tabs.retain(|t| t.id == id);
                self.active = 0;
                self.layout_tabs(false);
            }
            Cmd::NewMenu => {
                let items = vec![
                    item("\u{E8F4}", "Folder", "Ctrl+Shift+N", Cmd::NewFolder),
                    item("\u{E8A5}", "Text file", "", Cmd::NewFile),
                ];
                self.open_menu(items, self.below(Cmd::NewMenu), None);
            }
            Cmd::MoreMenu => self.more_menu(),
            Cmd::ContextMenu => {
                let g = self.geometry();
                let row = self.tab().focus.filter(|&r| self.is_selected(r));
                let cell = row.map(|r| g.cell_at(r).offset(0.0, -self.tab().scroll.value()));
                let at = cell.map_or((g.view.x + 40.0, g.view.y + 20.0), |c| (c.x + 48.0, c.y + c.h * 0.7));
                self.file_menu(at);
            }
            Cmd::ToggleView => {
                self.command(if self.tab().grid { Cmd::ListView } else { Cmd::GridView })
            }
            Cmd::ListView | Cmd::GridView if !pc => {
                let grid = cmd == Cmd::GridView;
                if self.tab().grid != grid {
                    self.finish_rename(true);
                    let s = &mut self.settings;
                    s.take_shared();
                    s.grids.retain(|p| !same_path(p, &here));
                    if grid {
                        s.grids.insert(0, here.clone());
                        s.grids.truncate(200);
                    }
                    s.save_all();
                    for tab in self.tabs.iter_mut().filter(|t| same_path(&t.path, &here)) {
                        tab.grid = grid;
                    }
                    self.enter = Tween::start(0.24);
                    self.enter_from = (0.0, 10.0);
                    self.scroll_to(0.0, true);
                    if let Some(row) = self.tab().focus {
                        self.reveal(row);
                    }
                }
            }
            Cmd::Preview => {
                self.settings.preview ^= true;
                self.shows.set("preview", self.settings.preview);
                self.settings.save();
            }
            Cmd::Extensions => {
                self.finish_rename(true);
                self.settings.show_extensions ^= true;
                self.settings.save();
                self.folder_shown(); // favorite files have names too
                let on = self.settings.show_extensions;
                self.say(if on { "Showing file name extensions" } else { "Hiding file name extensions" }, false);
            }
            Cmd::Hidden => {
                self.settings.show_hidden ^= true;
                self.settings.save();
                for i in 0..self.tabs.len() {
                    self.keep_focus(i, |_| {});
                }
                let on = self.settings.show_hidden;
                self.say(if on { "Showing hidden files" } else { "Hiding hidden files" }, false);
            }
            Cmd::Theme(theme) => {
                self.settings.theme = theme;
                self.settings.save();
                self.apply_theme();
            }
            Cmd::Sort(key) => {
                let (now, down) = self.sort_of(self.active);
                let down = now == key && !down;
                let songs = self.tab().cols.iter().any(|c| c.of_songs());
                let s = &mut self.settings;
                if songs {
                    s.song_sort = Some((key, down));
                } else {
                    (s.sort, s.descending) = (key, down);
                }
                s.save();
                for i in 0..self.tabs.len() {
                    self.sort_tab(i);
                }
                self.enter = Tween::start(0.18);
                self.enter_from = (0.0, 6.0);
            }
            Cmd::Open => self.open_selected(),
            Cmd::OpenTab => {
                let dirs: Vec<_> = self
                    .selected_rows()
                    .into_iter()
                    .filter(|&r| self.tab().entry(r).is_some_and(|e| e.is_dir()))
                    .filter_map(|r| self.tab().path_at(r))
                    .take(10)
                    .collect();
                for dir in dirs {
                    self.add_tab(dir);
                }
            }
            Cmd::OpenWith | Cmd::Properties => {
                let verb = Some(if cmd == Cmd::OpenWith { "openas" } else { "properties" });
                match self.selected_paths().into_iter().next() {
                    Some(file) => self.effects.push(Effect::Execute { verb, file }),
                    None if cmd == Cmd::Properties && !pc => {
                        self.effects.push(Effect::Execute { verb, file: here })
                    }
                    None => {}
                }
            }
            Cmd::Cut | Cmd::Copy if !pc => {
                let paths = self.selected_paths();
                if paths.is_empty() {
                    return;
                }
                let cut = cmd == Cmd::Cut;
                if shell::clipboard_set_files(self.hwnd, &paths, cut) {
                    let verb = if cut { "Cut" } else { "Copied" };
                    self.say(&format!("{verb} {}", count(paths.len())), false);
                    self.cut = if cut { paths.into_iter().collect() } else { HashSet::new() };
                } else {
                    self.say("The clipboard is busy. Please try again.", true);
                }
            }
            Cmd::Paste if !pc && !self.tab().results => {
                let Some((paths, cut)) = shell::clipboard_get_files(self.hwnd) else { return };
                self.cut.clear();
                if cut && paths.iter().all(|p| p.parent() == Some(&*here)) {
                    return; // already here
                }
                let op = if cut { FileOp::Move } else { FileOp::Copy };
                self.start_op(op, paths, Some(here), cut);
            }
            Cmd::CopyPath => {
                let mut paths = self.selected_paths();
                if paths.is_empty() && !pc {
                    paths.push(here);
                }
                let mut text = std::ffi::OsString::new();
                for (i, p) in paths.iter().enumerate() {
                    if i > 0 {
                        text.push("\r\n");
                    }
                    text.push(p);
                }
                if !paths.is_empty() && shell::clipboard_set_text(self.hwnd, &text) {
                    self.say("Path copied", false);
                }
            }
            Cmd::Rename if !pc => {
                let rows = self.selected_rows();
                if let Some(&row) = rows.first() {
                    self.click_row(row, false, false);
                    self.reveal(row);
                    self.start_rename(row);
                }
            }
            Cmd::Delete if !pc => self.start_op(FileOp::Recycle, self.selected_paths(), None, false),
            Cmd::DeleteForever if !pc => {
                self.start_op(FileOp::Delete, self.selected_paths(), None, false)
            }
            Cmd::SelectAll => {
                let tab = self.tab_mut();
                let all = tab.shown.iter().map(|&i| tab.entries[i].wide().clone()).collect();
                tab.selected = all;
                self.selection_changed();
            }
            Cmd::NewFolder | Cmd::NewFile if !pc => {
                if self.tab().results {
                    return self.say("Clear the search first to add something here.", false);
                }
                let made = if cmd == Cmd::NewFolder {
                    let target = here.join(model::unused_name(&here, "New folder"));
                    std::fs::create_dir(&target).map(|_| target)
                } else {
                    shell::new_file(&here)
                };
                match made {
                    Ok(target) => {
                        let label = if cmd == Cmd::NewFolder { "new folder" } else { "new file" };
                        self.remember(Undo::created(label, target.clone()));
                        self.set_filter("");
                        self.rename_next = Some(target.clone());
                        self.load(self.active, here, Nav::Refresh, Some(target));
                    }
                    Err(e) => self.say(&format!("Couldn't create that here: {}", model::plain(&e)), true),
                }
            }
            Cmd::Terminal if !pc => self.effects.push(Effect::Terminal(here)),
            Cmd::WindowsMenu => {
                let mut paths = self.selected_paths();
                if paths.is_empty() {
                    paths.push(here);
                }
                let at = self.to_screen(self.mouse);
                self.effects.push(Effect::WindowsMenu(paths, at));
            }
            Cmd::Compress | Cmd::Extract if !pc => self.start_zip(cmd == Cmd::Extract),
            Cmd::StopZip => {
                if let Some(job) = &self.job {
                    job.stop.store(true, Ordering::Relaxed);
                }
            }
            Cmd::Undo => self.undo_last(),
            Cmd::Folders => {
                if folders::current().is_some() {
                    folders::turn_off();
                    self.say("Windows opens folders the way it did before", false);
                } else if folders::turn_on() {
                    let installed = std::env::current_exe().is_ok_and(|e| e.with_file_name("unins000.exe").exists());
                    self.say(if installed {
                        "Windows now opens folders with Ledge"
                    } else {
                        "Windows now opens folders with Ledge. Turn this off before you delete the app."
                    }, false);
                } else {
                    self.say("Windows didn't allow that change.", true);
                }
            }
            Cmd::SortMenu | Cmd::GroupMenu | Cmd::ColumnMenu | Cmd::ThemeMenu | Cmd::LimitMenu => self.choice_menu(cmd),
            Cmd::GroupBy(by) if !pc => {
                let s = &mut self.settings;
                s.take_shared();
                s.groups.retain(|(p, _)| !same_path(p, &here));
                if by != self.group_of(&here) {
                    self.settings.groups.insert(0, (here.clone(), by));
                    self.settings.groups.truncate(200);
                }
                self.settings.save_all();
                for i in 0..self.tabs.len() {
                    if same_path(&self.tabs[i].path, &here) {
                        self.keep_focus(i, |t| t.closed.clear());
                    }
                }
                self.scroll_to(0.0, true);
                self.enter = Tween::start(0.18);
                self.enter_from = (0.0, 6.0);
            }
            Cmd::Column(_) | Cmd::DefaultColumns if self.tab().can_choose_columns() => {
                let mut cols = self.tab().cols.clone();
                if let Cmd::Column(key) = cmd {
                    let on = |c: &SortKey| cols.contains(c) != (*c == key);
                    cols = COLUMNS.into_iter().filter(on).collect();
                }
                let usual = usual_columns(&self.tab().entries);
                let s = &mut self.settings;
                s.take_shared();
                s.shown.retain(|(p, _)| !same_path(p, &here));
                if cmd != Cmd::DefaultColumns && cols != usual {
                    s.shown.insert(0, (here.clone(), cols));
                    s.shown.truncate(200);
                }
                s.save_all();
                for i in 0..self.tabs.len() {
                    if same_path(&self.tabs[i].path, &here) {
                        self.keep_focus(i, |_| ());
                        self.read_songs(i);
                        self.sort_tab(i);
                    }
                }
            }
            Cmd::OpenGroups(open) => {
                let all = self.tab().groups.iter().map(|g| g.label.clone()).collect();
                self.keep_focus(self.active, |t| t.closed = if open { HashSet::new() } else { all });
                self.enter = Tween::start(0.18);
                self.enter_from = (0.0, 6.0);
            }
            Cmd::Limit(n) => {
                self.settings.max_tabs = n;
                self.settings.save();
            }
            Cmd::QuickAccess => {
                self.settings.quick = !self.settings.quick;
                self.settings.save();
                if self.settings.quick {
                    self.ask_quick(quick::list);
                } else {
                    // Off means forgotten, too.
                    self.ask_quick(|| {
                        quick::clear();
                        Vec::new()
                    });
                }
            }
            Cmd::Favorite => {
                let list = self.favorite_targets();
                let on = !self.all_favorites(&list);
                self.favorite(list, on);
            }
            Cmd::AutoUpdate => {
                self.settings.updates = !self.settings.updates;
                self.settings.save();
            }
            Cmd::CheckUpdates => {
                self.say("Checking for updates...", false);
                let hwnd = self.hwnd as isize;
                std::thread::spawn(move || post(hwnd, Event::Updated { result: update::check_now(), asked: true }));
            }
            Cmd::Minimize | Cmd::Maximize | Cmd::CloseWindow => {
                let action = match cmd {
                    Cmd::Minimize => SC_MINIMIZE,
                    Cmd::CloseWindow => SC_CLOSE,
                    _ if self.settings.maximized => SC_RESTORE,
                    _ => SC_MAXIMIZE,
                };
                unsafe { PostMessageW(self.hwnd, WM_SYSCOMMAND, action as usize, 0) };
            }
            Cmd::ClearSearch => {
                let results = self.tab().results;
                self.set_filter("");
                if results {
                    self.load(self.active, here, Nav::Refresh, None);
                }
            }
            _ => {}
        }
    }

    fn open_selected(&mut self) {
        let rows = self.selected_rows();
        if let [row] = rows[..] {
            let (Some(path), Some(e)) = (self.tab().path_at(row), self.tab().entry(row)) else { return };
            if e.is_dir() {
                return self.navigate(path);
            }
            if e.extension() == "lnk" {
                if let Some(folder) = com::shortcut_folder(&path) {
                    return self.navigate(folder);
                }
            }
            return self.effects.push(Effect::Execute { verb: None, file: path });
        }
        let files: Vec<_> = rows
            .into_iter()
            .filter(|&r| self.tab().entry(r).is_some_and(|e| !e.is_dir()))
            .filter_map(|r| self.tab().path_at(r))
            .collect();
        self.effects.push(Effect::OpenMany(files));
    }

    fn remember(&mut self, undo: Undo) {
        if self.undo.len() >= 50 {
            self.undo.remove(0);
        }
        self.undo.push(undo);
    }

    fn undo_last(&mut self) {
        if self.ops_running > 0 {
            return self.say("Wait for the current file action to finish first.", false);
        }
        self.finish_rename(false);
        let Some(undo) = self.undo.pop() else { return self.say("Nothing to undo", false) };
        self.ops_running += 1;
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || {
            unsafe { windows_sys::Win32::System::Com::CoInitializeEx(null(), 2) };
            let (result, left) = undo::run(hwnd as HWND, undo, 0);
            unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
            post(hwnd, Event::Undone { result, left });
        });
    }

    fn undo_item(&self) -> MenuItem {
        let last = self.undo.last();
        let label = last.map_or("Undo".into(), |u| format!("Undo {}", u.label));
        enabled(item("\u{E7A7}", &label, "Ctrl+Z", Cmd::Undo), last.is_some())
    }

    fn start_op(&mut self, op: FileOp, paths: Vec<PathBuf>, dest: Option<PathBuf>, clear: bool) {
        if paths.is_empty() {
            return;
        }
        self.ops_running += 1;
        let hwnd = self.hwnd as isize;
        let clipboard = clear.then(shell::clipboard_state);
        std::thread::spawn(move || {
            unsafe { windows_sys::Win32::System::Com::CoInitializeEx(null(), 2) };
            let (result, undo) = undo::perform(hwnd as HWND, op, &paths, dest.as_deref(), 0);
            unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
            let clipboard = clipboard.filter(|_| result == Ok(true));
            let gone = paths.into_iter().filter(|p| is_gone(p)).collect();
            post(hwnd, Event::OpDone { result, clipboard, gone, undo });
        });
    }

    fn start_zip(&mut self, extract: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() || self.job.is_some() {
            return;
        }
        let what = if paths.len() == 1 {
            format!("\u{201C}{}\u{201D}", paths[0].file_name().unwrap_or_default().to_string_lossy())
        } else {
            count(paths.len())
        };
        let verb = if extract { "Extracting" } else { "Compressing" };
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { text: format!("{verb} {what}"), part: None, stop: stop.clone() });
        self.ops_running += 1;
        let (hwnd, folder) = (self.hwnd as isize, self.tab().path.clone());
        std::thread::spawn(move || {
            let tell = |part| post(hwnd, Event::Progress(part));
            let result = if extract {
                archive::extract(&paths[0], &stop, &tell)
            } else {
                archive::compress(&paths, &folder, &stop, &tell)
            };
            post(hwnd, Event::Zipped { extract, result });
        });
    }

    fn zipped(&mut self, extract: bool, result: Result<archive::Done, Failure>) {
        self.ops_running = self.ops_running.saturating_sub(1);
        self.job = None;
        self.redraw();
        let done = match result {
            Ok(done) => done,
            Err(Failure::Stopped) => return self.say("Stopped", false),
            Err(Failure::Problem(text)) => return self.say(&text, true),
        };
        self.remember(Undo::created(if extract { "extraction" } else { "compression" }, done.path.clone()));
        let name = done.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut text = format!("{} \u{201C}{name}\u{201D}", if extract { "Extracted to" } else { "Made" });
        if done.skipped > 0 {
            text += &format!(", without {}", if done.skipped == 1 { "1 link".into() } else { format!("{} links", done.skipped) });
        }
        self.say(&text, false);
        // Show it, unless the folder was left or something is being typed.
        let here = done.path.parent().unwrap_or(&done.path).to_path_buf();
        if self.tab().path == here && !self.tab().results && self.rename.is_none() {
            self.load(self.active, here, Nav::Refresh, Some(done.path));
        }
        for id in self.tabs.iter().map(|t| t.id).collect::<Vec<_>>() {
            self.refresh_soon(id, 10);
        }
        self.load_drives();
    }

    /// Where a drop would go and what it would do; also sets the highlight.
    fn drop_target(&mut self, info: &DropInfo) -> Option<(PathBuf, DropAction)> {
        let p = self.from_screen(info.x, info.y);
        // Scroll when hovering near the edge of the list.
        let v = self.geometry().view;
        if v.contains(p.0, p.1) {
            let push = if p.1 < v.y + 28.0 { -14.0 } else if p.1 > v.bottom() - 28.0 { 14.0 } else { 0.0 };
            if push != 0.0 {
                let y = self.tab().scroll.target() + push;
                self.scroll_to(y, false);
            }
        }
        let hit = self.hit(p);
        let on_folder = |app: &App, r: usize| {
            app.tab().entry(r).filter(|e| e.is_dir()).and_then(|_| app.tab().path_at(r))
        };
        let (dest, mark) = match hit {
            Some(Hit::Row(r)) => match on_folder(self, r) {
                Some(path) if !info.files.contains(&path) => (path, Some(Hit::Row(r))),
                _ => (self.tab().path.clone(), None),
            },
            Some(Hit::Side(i)) if self.side.get(i)?.kind != SideKind::File => {
                (self.side[i].path.clone(), Some(Hit::Side(i)))
            }
            Some(Hit::Crumb(path)) => (path.clone(), Some(Hit::Crumb(path))),
            Some(Hit::Tab(id) | Hit::TabClose(id)) => {
                let path = self.tabs.iter().find(|t| t.id == id)?.path.clone();
                (path, Some(Hit::Tab(id)))
            }
            Some(Hit::Blank | Hit::Group(_)) => (self.tab().path.clone(), Some(Hit::Blank)),
            _ => (PathBuf::new(), None),
        };
        let same_drive = |a: &Path, b: &Path| a.components().next() == b.components().next();
        // Explorer asks after a drag with the right button; copying is always safe.
        let copy = info.ctrl || info.right_button || (!info.shift && !info.files.iter().all(|f| same_drive(f, &dest)));
        let nothing = dest.as_os_str().is_empty()
            || info.files.is_empty()
            || info.alt // would make a shortcut in Explorer
            || info.files.iter().any(|f| dest.starts_with(f) && f.is_absolute())
            || (!copy && info.files.iter().all(|f| f.parent() == Some(&*dest)))
            || (self.tab().results && dest == self.tab().path && matches!(mark, None | Some(Hit::Blank)));
        let mark = if nothing { None } else { mark };
        if mark != self.drop_hit {
            self.drop_hit = mark;
            self.redraw();
        }
        (!nothing).then_some((dest, if copy { DropAction::Copy } else { DropAction::Move }))
    }

    // ---- renaming ----------------------------------------------------------

    fn start_rename(&mut self, row: usize) {
        let Some(e) = self.tab().entry(row) else { return };
        let (name, old, is_dir, ext) = (e.wide().clone(), e.file_name(), e.is_dir(), e.extension());
        let Some(from) = self.tab().path_at(row) else { return };
        let known = self.kind(&ext, is_dir).known;
        let shown = model::display_name(&old, is_dir, known, self.settings.show_extensions).to_string();
        // Select the name but not its extension.
        let stem = if is_dir || shown != old {
            shown.chars().count()
        } else {
            Path::new(&shown).file_stem().map_or(0, |s| s.to_string_lossy().chars().count())
        };
        self.fields[RENAME].set(&shown);
        self.fields[RENAME].select(0, stem);
        self.field_scroll[RENAME] = 0.0;
        self.rename = Some(Rename { name, from, is_dir, known, old });
        self.set_focus(Focus::Field(RENAME));
    }

    fn finish_rename(&mut self, keep: bool) {
        let Some(r) = self.rename.take() else { return };
        if self.focus == Focus::Field(RENAME) {
            self.focus = Focus::List;
        }
        self.redraw();
        // Windows drops trailing dots and spaces, so do it visibly here.
        let typed = self.fields[RENAME].text();
        let typed = typed.trim_start().trim_end_matches([' ', '.']);
        let shown = model::display_name(&r.old, r.is_dir, r.known, self.settings.show_extensions);
        if !keep || typed.is_empty() || typed == shown {
            return;
        }
        let name = model::renamed(&r.old, typed, r.is_dir, r.known, self.settings.show_extensions);
        if let Err(why) = model::check_name(&name) {
            return self.say(why, true);
        }
        let to = r.from.with_file_name(&name);
        match shell::rename(&r.from, &to) {
            Ok(()) => {
                self.remember(Undo::rename(r.from.clone(), to.clone()));
                if self.tab().results {
                    self.start_search();
                } else {
                    let here = self.tab().path.clone();
                    self.load(self.active, here, Nav::Refresh, Some(to));
                }
            }
            Err(e) => self.say(&format!("Couldn't rename to \u{201C}{name}\u{201D}: {}", model::plain(&e)), true),
        }
    }

    // ---- tabs --------------------------------------------------------------

    fn add_tab(&mut self, path: PathBuf) {
        let limit = self.settings.max_tabs;
        if limit > 0 && self.tabs.len() >= limit {
            return self.say(&format!("Up to {limit} tabs can be open. Change this in the ... menu."), false);
        }
        let id = self.next_id;
        self.next_id += 1;
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        let x = self.tabs.get(self.active).map_or(GAP, |t| t.x.target() + t.w.target());
        self.tabs.insert(at, Tab {
            id,
            path: path.clone(),
            entries: Vec::new(),
            shown: Vec::new(),
            selected: HashSet::new(),
            focus: None,
            anchor: None,
            back: Vec::new(),
            forward: Vec::new(),
            scroll: Spring::new(0.0),
            grid: false,
            groups: Rc::new([]),
            closed: HashSet::new(),
            filter: String::new(),
            results: false,
            searching: None,
            loading: None,
            free: None,
            error: None,
            x: Spring::new(x),
            w: Spring::new(0.0),
            generation: 0,
            watcher: None,
            cols: COLUMNS[5..].to_vec(),
            reading: None,
        });
        self.switch_to(at);
        self.layout_tabs(false);
        self.load(at, path, Nav::New, None);
    }

    fn close_tab(&mut self, id: u64) {
        if self.tabs.len() == 1 {
            unsafe { PostMessageW(self.hwnd, WM_CLOSE, 0, 0) };
            return;
        }
        let Some(at) = self.tabs.iter().position(|t| t.id == id) else { return };
        self.finish_rename(true);
        self.tabs.remove(at);
        let active = if self.active > at || self.active == self.tabs.len() { self.active - 1 } else { self.active };
        self.switch_to(active);
        self.layout_tabs(false);
    }

    fn activate(&mut self, id: u64) {
        if let Some(at) = self.tabs.iter().position(|t| t.id == id).filter(|&at| at != self.active) {
            let dx = if at > self.active { 28.0 } else { -28.0 };
            self.finish_rename(true);
            self.switch_to(at);
            self.enter = Tween::start(0.26);
            self.enter_from = (dx, 0.0);
            self.layout_tabs(false);
        }
    }

    fn switch_to(&mut self, at: usize) {
        self.finish_rename(true);
        self.active = at;
        self.band = None;
        self.press = None;
        self.fold.1.jump(0.0);
        self.set_focus(Focus::List);
        let filter = self.tab().filter.clone();
        self.fields[SEARCH].set(&filter);
        let y = self.tab().scroll.target();
        self.scroll_to(y, true);
        self.selection_changed();
        self.folder_shown();
    }

    /// Slides the tabs to their places; `jump` when the window is resized.
    fn layout_tabs(&mut self, jump: bool) {
        if self.tabs.is_empty() {
            return;
        }
        // Leaves room for the new-tab button and the window buttons.
        let room = self.tab_room();
        let w = (room / self.tabs.len() as f32).clamp(TAB_MIN, 210.0);
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let x = GAP + i as f32 * w;
            if jump {
                tab.x.jump(x);
                tab.w.jump(w);
            } else {
                tab.x.set(x);
                tab.w.set(w);
            }
        }
        let x = GAP + self.active as f32 * w;
        if jump || self.tab_pill.1.value() < 1.0 {
            self.tab_pill.0.jump(x);
            self.tab_pill.1.jump(w);
        } else {
            self.tab_pill.0.set(x);
            self.tab_pill.1.set(w);
        }
        let mut to = self.tab_scroll.target();
        let id = self.tab().id;
        if jump || id != self.tab_seen {
            to = to.min(x - GAP).max(x - GAP + w - room);
            self.tab_seen = id;
        }
        self.scroll_tabs(to, jump);
    }

    /// The width tabs may take, leaving some of the title bar to drag.
    pub fn tab_room(&self) -> f32 {
        (self.size.0 - GAP - 42.0 - 180.0).max(TAB_MIN)
    }

    fn scroll_tabs(&mut self, to: f32, jump: bool) {
        let width: f32 = self.tabs.iter().map(|t| t.w.target()).sum();
        let to = to.min(width - self.tab_room()).max(0.0);
        if jump { self.tab_scroll.jump(to) } else { self.tab_scroll.set(to) }
        self.redraw();
    }

    // ---- opening folders ---------------------------------------------------

    fn navigate(&mut self, path: PathBuf) {
        self.finish_rename(true);
        self.load(self.active, path, Nav::New, None);
    }

    fn open_side(&mut self, i: usize) {
        if let Some((path, kind)) = self.side.get(i).map(|s| (s.path.clone(), s.kind)) {
            self.set_focus(Focus::List);
            if kind == SideKind::File {
                return self.effects.push(Effect::Execute { verb: None, file: path });
            }
            self.navigate(path);
        }
    }

    fn load(&mut self, at: usize, path: PathBuf, nav: Nav, select: Option<PathBuf>) {
        let (key, down) = (self.settings.sort, self.settings.descending);
        let hwnd = self.hwnd as isize;
        let tab = &mut self.tabs[at];
        tab.stop_search();
        tab.generation += 1;
        tab.loading = Some(Instant::now());
        let (id, generation) = (tab.id, tab.generation);
        // Off the UI thread, so a slow network folder can't freeze the window.
        std::thread::spawn(move || {
            let (mut path, mut select) = (path, select);
            let pc = path.as_os_str().is_empty();
            if nav == Nav::New && !pc && path.is_file() {
                // A file's path was given: show it in its folder.
                if let Some(parent) = path.parent().map(Path::to_path_buf) {
                    select = Some(std::mem::replace(&mut path, parent));
                }
            }
            let mut result = if pc { Ok(shell::drives()) } else { model::read_folder(&path) };
            if nav == Nav::Refresh && result.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                // The open folder was deleted or moved: show the closest one left.
                path = path.ancestors().skip(1).find(|p| p.is_dir()).map(Path::to_path_buf).unwrap_or_default();
                result = if path.as_os_str().is_empty() { Ok(shell::drives()) } else { model::read_folder(&path) };
            }
            let pc = path.as_os_str().is_empty();
            let free = if pc { None } else { shell::free_space(&path) };
            if let (Ok(entries), false) = (&mut result, pc) {
                model::sort(entries, key, down);
            }
            let sort = (key, down);
            post(hwnd, Event::Loaded { tab: id, generation, nav, path, select, result, free, sort });
        });
        // Wakes the loading line if this takes a while.
        unsafe { SetTimer(self.hwnd, TIMER_REFRESH, 200, None) };
        self.redraw();
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Loaded { tab, generation, nav, path, select, result, free, sort } => {
                let at = self.tabs.iter().position(|t| t.id == tab && t.generation == generation);
                if let Some(at) = at {
                    self.loaded(at, nav, path, select, result, free, sort);
                }
            }
            Event::Found { tab, generation, entries } => {
                let at = self.tabs.iter().position(|t| t.id == tab && t.generation == generation);
                let Some(at) = at else { return };
                let (key, down) = (self.settings.sort, self.settings.descending);
                self.keep_focus(at, |t| {
                    t.entries.extend(entries);
                    model::sort(&mut t.entries, key, down);
                });
            }
            Event::SearchDone { tab, generation } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab && t.generation == generation) {
                    t.searching = None;
                }
                self.redraw();
            }
            Event::Songs { reading, found, done } => {
                // Forgets songs of folders no longer open once there are many.
                let open = |t: &Tab| t.entries.iter().filter(|e| e.song.is_some()).count();
                if self.songs.len() > 50_000 && self.songs.len() > 2 * self.tabs.iter().map(open).sum::<usize>() {
                    self.songs.clear();
                    for t in &self.tabs {
                        for e in &t.entries {
                            if let Some(song) = e.song.as_ref().filter(|s| !s.is_blank()) {
                                self.songs.insert(t.path.join(e.name()), (e.size, e.modified, song.clone()));
                            }
                        }
                    }
                }
                let at = self.tabs.iter().position(|t| t.reading.as_ref().is_some_and(|r| r.id == reading));
                if let Some(at) = at {
                    let t = &mut self.tabs[at];
                    let new: HashMap<Name, &Found> =
                        found.iter().filter_map(|f| Some((to_wide(f.0 .0.file_name()?).into(), f))).collect();
                    for e in t.entries.iter_mut() {
                        if let Some(((_, size, modified), song)) = new.get(e.wide()) {
                            if (e.size, e.modified) == (*size, *modified) {
                                e.song = Some(song.clone());
                            }
                        }
                    }
                    if done {
                        t.reading = None;
                        // Only now, so that rows don't jump about meanwhile.
                        if self.sort_of(at).0.of_songs() {
                            self.sort_tab(at);
                        }
                    }
                    self.redraw();
                }
                // Blank ones may only have been busy, so they are tried again next time.
                let found = found.into_iter().filter(|(_, song)| !song.is_blank());
                self.songs.extend(found.map(|((path, size, modified), song)| (path, (size, modified, song))));
            }
            Event::Undone { result, left } => {
                self.ops_running = self.ops_running.saturating_sub(1);
                self.undo.extend(left);
                for tab in 0..self.tabs.len() {
                    self.refresh_soon(self.tabs[tab].id, 10);
                }
                if self.tab().results {
                    self.start_search();
                }
                match result {
                    Ok(text) => self.say(&text, false),
                    Err(text) => self.say(&text, true),
                }
                self.load_drives();
            }
            Event::OpDone { result, clipboard, gone, undo } => {
                self.ops_running = self.ops_running.saturating_sub(1);
                // Something newer may have been copied in the meantime.
                if clipboard == Some(shell::clipboard_state()) {
                    shell::clipboard_clear(self.hwnd);
                }
                for at in 0..self.tabs.len() {
                    if self.tabs[at].results && !gone.is_empty() {
                        self.keep_focus(at, |t| {
                            let root = t.path.clone();
                            t.entries.retain(|e| !root.join(e.name()).ancestors().any(|p| gone.contains(p)));
                        });
                    }
                }
                for id in self.tabs.iter().map(|t| t.id).collect::<Vec<_>>() {
                    self.refresh_soon(id, 10);
                }
                let binned = undo.as_ref().is_some_and(|u| u.label == "delete" && u.possible() && u.complete());
                if let Some(undo) = undo {
                    self.remember(undo);
                }
                if let Err(text) = result {
                    self.say(&text, true);
                } else if binned {
                    self.say("Moved to the Recycle Bin. Press Ctrl+Z to undo.", false);
                }
                self.load_drives();
            }
            Event::Progress(part) => {
                if let Some(job) = &mut self.job {
                    job.part = Some(part);
                    self.redraw();
                }
            }
            Event::Zipped { extract, result } => self.zipped(extract, result),
            Event::Drives(drives) => {
                self.drives = drives;
                self.folder_shown();
            }
            Event::Quick(list) => {
                self.quick = if self.settings.quick { list } else { Vec::new() };
                self.folder_shown();
            }
            Event::Updated { result, asked } => match result {
                Ok(Outcome::Installed(v)) => {
                    self.say(&format!("Ledge {v} is ready. New windows will use it."), false);
                }
                Ok(Outcome::Current) if asked => {
                    self.say(concat!("Ledge ", env!("CARGO_PKG_VERSION"), " is the latest version"), false);
                }
                Err(e) if asked => self.say(&e, true),
                _ => {}
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn loaded(
        &mut self,
        at: usize,
        nav: Nav,
        path: PathBuf,
        select: Option<PathBuf>,
        result: std::io::Result<Vec<Entry>>,
        free: Option<u64>,
        sort: (SortKey, bool),
    ) {
        let first = self.tabs[at].entries.is_empty() && self.tabs[at].watcher.is_none();
        self.tabs[at].loading = None;
        let mut entries = match result {
            Ok(entries) => entries,
            Err(error) => {
                // Don't get stuck on a history entry that can't be opened.
                match nav {
                    Nav::Back => drop(self.tabs[at].back.pop()),
                    Nav::Forward => drop(self.tabs[at].forward.pop()),
                    _ => {}
                }
                let text = model::plain(&error);
                if nav == Nav::Refresh || first {
                    let tab = &mut self.tabs[at];
                    tab.reading = None;
                    tab.error = Some(text);
                    tab.entries.clear();
                    tab.path = path;
                    self.rebuild(at);
                    self.folder_shown();
                } else {
                    self.say(&format!("Can't open {}: {text}", path.display()), true);
                }
                return;
            }
        };
        self.recall_songs(&path, &mut entries);
        let now = self.sort_in(&self.columns_for(&path, false, &entries));
        if now != sort && !path.as_os_str().is_empty() {
            model::sort(&mut entries, now.0, now.1);
        }

        let same = self.tabs[at].path == path;
        let mut select = select;
        if at == self.active {
            if !same {
                self.finish_rename(false); // its file is no longer on screen
            } else if let Some(r) = &self.rename {
                select = Some(r.from.clone()); // stay on the file being renamed
            }
        }
        let tab = &mut self.tabs[at];
        let from = std::mem::replace(&mut tab.path, path);
        if !same {
            match nav {
                Nav::New => {
                    tab.back.push(from.clone());
                    tab.forward.clear();
                }
                Nav::Back => {
                    tab.back.pop();
                    tab.forward.push(from.clone());
                }
                Nav::Forward => {
                    tab.forward.pop();
                    tab.back.push(from.clone());
                }
                Nav::Refresh => {}
            }
        } else if nav == Nav::Back {
            tab.back.pop();
        } else if nav == Nav::Forward {
            tab.forward.pop();
        }
        tab.error = None;
        tab.free = free;
        tab.results = false;
        let focus = tab.focus.and_then(|r| tab.entry(r)).map(|e| e.wide().clone());
        tab.entries = entries;
        // Keep watching across a refresh, so changes made meanwhile aren't missed.
        if (!same || tab.watcher.is_none()) && !tab.is_pc() {
            self.next_id += 1;
            tab.watcher = Watcher::start(self.hwnd, &tab.path, self.next_id as usize);
        } else if tab.is_pc() {
            tab.watcher = None;
        }
        if !same || first {
            tab.focus = None;
            tab.anchor = None;
            tab.selected.clear();
            tab.filter.clear();
            tab.closed.clear();
            tab.scroll.jump(0.0);
            self.images.forget();
        }
        self.rebuild(at);
        self.read_songs(at);
        let choosing = |i: &MenuItem| matches!(i, MenuItem::Item { cmd: Cmd::Column(_), .. });
        if at == self.active && self.menu.as_ref().is_some_and(|m| m.items.iter().any(choosing)) {
            // It is about the folder that was open.
            let items = self.column_items();
            self.menu = self.menu.take().filter(|_| same).map(|m| Menu { items, ..m });
        }
        if at == self.active && !same {
            unsafe { SetTimer(self.hwnd, TIMER_VISIT, 3000, None) };
        }

        // Not in a collapsed group, please.
        let tab = &self.tabs[at];
        let hidden = |p: &PathBuf| {
            let name = p.strip_prefix(&tab.path).ok().and_then(|p| p.components().next());
            let name: Option<Name> = name.map(|n| to_wide(n.as_os_str()).into());
            name.is_some_and(|n| tab.row_of(&n).is_none())
        };
        if !tab.closed.is_empty() && select.iter().chain(&self.rename_next).any(hidden) {
            self.keep_focus(at, |t| t.closed.clear());
        }

        // The wanted file, or the folder here that contains it.
        let tab = &mut self.tabs[at];
        let wanted = select.as_ref().and_then(|p| {
            let name: Name = if tab.is_pc() {
                to_wide(p.ancestors().last()?).into()
            } else {
                to_wide(p.strip_prefix(&tab.path).ok()?.components().next()?.as_os_str()).into()
            };
            Some((tab.row_of(&name)?, name))
        });
        let select = wanted.is_some();
        if let Some((row, name)) = wanted {
            tab.selected = HashSet::from([name.clone()]);
            tab.focus = Some(row);
            tab.anchor = Some(name);
        } else if same {
            tab.focus = focus.and_then(|n| tab.row_of(&n));
        }
        if at != self.active {

            return self.redraw();
        }
        if let (Some(row), true) = (self.tab().focus, select) {
            self.reveal(row);
            if !same {
                let y = self.tab().scroll.target();
                self.scroll_to(y, true);
            }
        }
        if !same || first {
            self.fields[SEARCH].set("");
            // Going deeper slides in from the right, going back from the left.
            let deeper = self.tab().path.starts_with(&from) && nav != Nav::Back;
            self.enter = Tween::start(0.30);
            self.enter_from = match nav {
                Nav::Back => (-26.0, 0.0),
                _ if deeper || nav == Nav::Forward => (26.0, 0.0),
                _ => (0.0, 14.0),
            };
        }
        self.selection_changed();
        self.folder_shown();
        if let Some(target) = self.rename_next.take() {
            if target.parent() == Some(&*self.tab().path) {
                let rows = 0..self.tab().shown.len();
                let row = rows.into_iter().find(|&r| self.tab().path_at(r).as_ref() == Some(&target));
                if let Some(row) = row {
                    self.click_row(row, false, false);
                    self.reveal(row);
                    self.start_rename(row);
                }
            }
        }
    }

    /// Updates what depends on the open folder: title, sidebar mark.
    /// Marks the open folder in the sidebar, or the place it is in.
    fn place_pill(&mut self) {
        let here = |s: &SideItem| s.path == self.tab().path && s.kind != SideKind::Quick;
        let mut on = self.side.iter().position(here);
        if on.is_some_and(|i| self.side[i].depth > 0) && !self.settings.tree {
            on = self.side.iter().position(|s| s.path == self.tree_at);
        }
        let Some(r) = on.and_then(|i| self.side_rects(self.tree.target()).get(i).copied()) else {
            self.shows.set("side", false);
            return;
        };
        if self.shows.get(&"side") < 0.05 {
            self.side_pill.jump(r.y);
            self.side_pill_h.jump(r.h);
        } else {
            self.side_pill.set(r.y);
            self.side_pill_h.set(r.h);
        }
        self.shows.set("side", true);
        // Keep it in view.
        let (top, bottom) = (TITLE + TOOLBAR + 4.0, self.size.1 - GAP);
        let y = self.side_scroll.target().min(r.y - top).max(r.bottom() - bottom);
        self.side_scroll.set(y.clamp(0.0, self.side_room()));
    }

    fn show_tree(&mut self, on: bool) {
        if self.settings.tree != on {
            self.settings.tree = on;
            self.settings.save();
            self.folder_shown();
        }
    }

    fn folder_shown(&mut self) {
        let title = to_wide(format!("{} - Ledge", self.tab().title()));
        unsafe { SetWindowTextW(self.hwnd, title.as_ptr()) };
        self.build_side();
        self.place_pill();
        self.shows.set("preview", self.settings.preview);
        self.redraw();
    }

    fn set_filter(&mut self, text: &str) {
        self.fields[SEARCH].set(text);
        self.keep_focus(self.active, |t| t.filter = text.to_string());
    }

    /// Changes a tab's entries while keeping the focused file focused.
    fn keep_focus(&mut self, at: usize, change: impl FnOnce(&mut Tab)) {
        let tab = &mut self.tabs[at];
        let name = tab.focus.and_then(|r| tab.entry(r)).map(|e| e.wide().clone());
        change(tab);
        self.rebuild(at);
        let tab = &mut self.tabs[at];
        tab.focus = name.and_then(|n| tab.row_of(&n));
    }

    /// How this folder's files are grouped. Downloads is about what is new.
    fn group_of(&self, path: &Path) -> GroupBy {
        let downloads = || self.places.iter().any(|p| p.mood == Mood::Downloads && same_path(&p.path, path));
        let chosen = self.settings.groups.iter().find(|(p, _)| same_path(p, path)).map(|(_, by)| *by);
        chosen.unwrap_or_else(|| if downloads() { GroupBy::Date } else { GroupBy::None })
    }

    /// The columns wanted in a folder.
    fn columns_for(&self, path: &Path, results: bool, entries: &[Entry]) -> Vec<SortKey> {
        if results || path.as_os_str().is_empty() {
            return COLUMNS[5..].to_vec();
        }
        let chosen = self.settings.shown.iter().find(|(p, _)| same_path(p, path));
        chosen.map_or_else(|| usual_columns(entries), |(_, cols)| cols.clone())
    }

    /// Songs have an order of their own, so that other folders keep theirs.
    fn sort_in(&self, cols: &[SortKey]) -> (SortKey, bool) {
        let s = &self.settings;
        let songs = cols.iter().any(|c| c.of_songs());
        let own = s.song_sort.filter(|(key, _)| songs && (cols.contains(key) || !key.of_songs()));
        own.unwrap_or((s.sort, s.descending))
    }

    pub fn sort_of(&self, at: usize) -> (SortKey, bool) {
        self.sort_in(&self.tabs[at].cols)
    }

    fn sort_tab(&mut self, at: usize) {
        let (key, down) = self.sort_of(at);
        if !self.tabs[at].is_pc() {
            self.keep_focus(at, |t| model::sort(&mut t.entries, key, down));
        }
    }

    /// Fills in what is known already.
    fn recall_songs(&self, folder: &Path, entries: &mut [Entry]) {
        if self.songs.is_empty() {
            return;
        }
        for e in entries.iter_mut().filter(|e| e.song.is_none() && songs::is_song(e)) {
            let known = self.songs.get(&folder.join(e.name()));
            e.song = known.filter(|k| (k.0, k.1) == (e.size, e.modified)).map(|k| k.2.clone());
        }
    }

    /// Reads the details of songs not known yet, if they are shown.
    fn read_songs(&mut self, at: usize) {
        self.tabs[at].reading = None;
        if !self.tabs[at].cols.iter().any(|c| c.of_songs()) {
            return;
        }
        let path = self.tabs[at].path.clone();
        let mut entries = std::mem::take(&mut self.tabs[at].entries);
        self.recall_songs(&path, &mut entries);
        // Reading a file that is only in the cloud would download it.
        let new = |e: &&Entry| e.song.is_none() && songs::is_song(e) && !e.is_cloud_only();
        let files: Vec<_> = entries.iter().filter(new).map(|e| (path.join(e.name()), e.size, e.modified)).collect();
        self.tabs[at].entries = entries;
        if files.is_empty() {
            return;
        }
        self.next_id += 1;
        let (reading, stop) = (self.next_id, Arc::new(AtomicBool::new(false)));
        self.tabs[at].reading = Some(Reading { id: reading, stop: stop.clone() });
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || {
            songs::read_all(files, &stop, &|found| post(hwnd, Event::Songs { reading, found, done: false }));
            post(hwnd, Event::Songs { reading, found: Vec::new(), done: true });
        });
    }

    /// Collapses or opens a group; what follows glides to its new place.
    fn fold_group(&mut self, i: usize) {
        let Some(label) = self.tab().groups.get(i).map(|g| g.label.clone()) else { return };
        let before = self.geometry().height(0);
        self.keep_focus(self.active, |t| {
            if !t.closed.remove(&label) {
                t.closed.insert(label);
            }
        });
        let g = self.geometry();
        let by = (before - g.height(0)).clamp(-g.view.h, g.view.h);
        self.fold.0 = i;
        self.fold.1.jump(by);
        self.fold.1.set(0.0);
        self.redraw();
    }

    /// Recomputes which entries are shown after a change of any kind.
    fn rebuild(&mut self, at: usize) {
        let by = self.group_of(&self.tabs[at].path);
        let grid = self.settings.grids.iter().any(|p| same_path(p, &self.tabs[at].path));
        self.tabs[at].grid = grid;
        let t = &self.tabs[at];
        self.tabs[at].cols = self.columns_for(&t.path, t.results, &t.entries);
        let tab = &mut self.tabs[at];
        let filter = if tab.results { "" } else { &tab.filter };
        tab.shown = model::visible(&tab.entries, filter, self.settings.show_hidden || tab.is_pc());
        let mut groups = Vec::new();
        if by != GroupBy::None && !tab.is_pc() {
            let dates = group::Dates::now();
            let (entries, kinds) = (&tab.entries, &mut self.kinds);
            let key = |i: usize| {
                let e: &Entry = &entries[i];
                match by {
                    GroupBy::Date => dates.key(e.modified),
                    GroupBy::Size => group::size_key(e.is_dir(), e.size),
                    GroupBy::Name => group::name_key(&model::from_wide(e.last())),
                    _ if e.is_dir() => (0, "Folders".into()),
                    _ => (1, kind_of(kinds, &e.extension(), false).label.clone()),
                }
            };
            (tab.shown, groups) = group::arrange(std::mem::take(&mut tab.shown), key, &tab.closed);
        }
        tab.groups = groups.into();
        // Never leave something selected that can't be seen.
        if !tab.selected.is_empty() {
            let shown = tab.shown.iter().map(|&i| tab.entries[i].wide());
            tab.selected = shown.filter(|n| tab.selected.contains(*n)).cloned().collect();
        }
        if tab.focus.is_some_and(|f| f >= tab.shown.len()) {
            tab.focus = None;
        }
        if at == self.active {
            // Rows may have moved: ignore clicks on them until they are drawn again.
            self.hits.retain(|(_, h)| !matches!(h, Hit::Row(_) | Hit::Blank | Hit::Group(_)));
            let y = self.tab().scroll.target();
            if y > self.max_scroll() {
                self.scroll_to(y, false);
            }
            self.selection_changed();
        }
    }

    fn start_search(&mut self) {
        let text = self.fields[SEARCH].text().trim().to_string();
        if text.is_empty() || self.tab().is_pc() {
            return;
        }
        let hidden = self.settings.show_hidden;
        let hwnd = self.hwnd as isize;
        let tab = self.tab_mut();
        tab.stop_search();
        tab.generation += 1;
        tab.loading = None;
        tab.reading = None;
        tab.results = true;
        tab.filter = text.clone();
        tab.entries.clear();
        tab.selected.clear();
        tab.focus = None;
        let cancel = Arc::new(AtomicBool::new(false));
        tab.searching = Some(cancel.clone());
        let (id, generation, root) = (tab.id, tab.generation, tab.path.clone());
        std::thread::spawn(move || {
            model::search(&root, &text, hidden, &cancel, &mut |entries| {
                post(hwnd, Event::Found { tab: id, generation, entries });
            });
            post(hwnd, Event::SearchDone { tab: id, generation });
        });
        self.rebuild(self.active);
        self.scroll_to(0.0, true);
        self.set_focus(Focus::List);
    }

    // ---- sidebar -----------------------------------------------------------

    fn load_drives(&self) {
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || post(hwnd, Event::Drives(shell::drives())));
    }

    /// What Ctrl+D is about, and whether each is a file.
    fn favorite_targets(&self) -> Vec<(PathBuf, bool)> {
        let tab = self.tab();
        let rows = self.selected_rows().into_iter();
        let list: Vec<_> = rows.filter_map(|r| Some((tab.path_at(r)?, !tab.entry(r)?.is_dir()))).collect();
        if list.is_empty() && !tab.is_pc() { vec![(tab.path.clone(), false)] } else { list }
    }

    fn all_favorites(&self, list: &[(PathBuf, bool)]) -> bool {
        let s = &self.settings;
        list.iter().all(|(p, _)| s.pins.contains(p) || s.pin_files.contains(p))
    }

    fn favorite_item(&self) -> MenuItem {
        if self.all_favorites(&self.favorite_targets()) {
            item("\u{E8D9}", "Remove from favorites", "Ctrl+D", Cmd::Favorite)
        } else {
            item("\u{E734}", "Add to favorites", "Ctrl+D", Cmd::Favorite)
        }
    }

    fn favorite(&mut self, list: Vec<(PathBuf, bool)>, on: bool) {
        if list.is_empty() {
            return;
        }
        let s = &mut self.settings;
        s.take_shared();
        for (path, file) in list {
            let to = if file { &mut s.pin_files } else { &mut s.pins };
            if on && !to.contains(&path) {
                to.push(path);
            } else if !on {
                s.pins.retain(|p| *p != path);
                s.pin_files.retain(|p| *p != path);
            }
        }
        s.save_all();
        self.folder_shown();
        self.say(if on { "Added to favorites" } else { "Removed from favorites" }, false);
    }

    /// Picks up what other windows changed.
    fn reload_side(&mut self) {
        if self.settings.take_shared() && !self.tabs.is_empty() {
            for i in 0..self.tabs.len() {
                self.keep_focus(i, |_| ());
                self.read_songs(i);
                self.sort_tab(i);
            }
            self.folder_shown();
        }
        if self.settings.quick {
            self.ask_quick(quick::list);
        }
    }

    fn ask_quick(&self, f: impl FnOnce() -> Vec<PathBuf> + Send + 'static) {
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || post(hwnd, Event::Quick(f())));
    }

    fn build_side(&mut self) {
        let mut side = Vec::new();
        let mut add = |label: String, path: PathBuf, glyph, kind, space, title: Option<&'static str>| {
            let (gap, title) = (title.is_some(), title.unwrap_or_default());
            side.push(SideItem { label, path, glyph, kind, space, gap, title, depth: 0 });
        };
        for p in &self.places {
            let glyph = match p.mood {
                Mood::Home => "\u{E80F}",
                Mood::Desktop => "\u{E7F4}",
                Mood::Documents => "\u{E8A5}",
                Mood::Downloads => "\u{E896}",
                Mood::Pictures => "\u{E8B9}",
                Mood::Music => "\u{E8D6}",
                Mood::Videos => "\u{E714}",
            };
            add(p.label.clone(), p.path.clone(), glyph, SideKind::Place, None, None);
        }
        let name = |p: &Path| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned();
        let s = &self.settings;
        let mut title = Some("Favorites");
        for p in &s.pins {
            add(name(p), p.clone(), "\u{E734}", SideKind::Favorite, None, title.take());
        }
        for p in &s.pin_files {
            let (full, ext) = (name(p), p.extension().unwrap_or_default().to_string_lossy().to_lowercase());
            let kind = shell::kind(&ext, false);
            let label = model::display_name(&full, false, kind.known, s.show_extensions);
            add(label.into(), p.clone(), "\u{E7C3}", SideKind::File, None, title.take());
        }
        add("This PC".into(), PathBuf::new(), "\u{E977}", SideKind::Place, None, Some(""));
        for d in &self.drives {
            let info = d.drive.as_ref();
            let space = info.filter(|i| i.total > 0).map(|i| (i.total, i.free));
            let label = info.map_or_else(|| d.file_name(), |i| i.label.clone());
            add(label, PathBuf::from(d.name()), "\u{EDA2}", SideKind::Place, space, None);
        }
        let mut title = Some("Quick access");
        let known = |p: &PathBuf| s.pins.contains(p) || self.places.iter().any(|place| place.path == *p);
        for p in self.quick.iter().filter(|p| !known(p)).take(QUICK) {
            add(name(p), p.clone(), "\u{E81C}", SideKind::Quick, None, title.take());
        }
        if !self.tabs.is_empty() {
            let open = &self.tab().path;
            // The closest place above the open folder, then the folders between.
            let real = |s: &SideItem| matches!(s.kind, SideKind::Place | SideKind::Favorite);
            let near = side.iter().enumerate().filter(|(_, s)| real(s)).filter_map(|(i, s)| Some((i, model::below(open, &s.path)?)));
            let near = near.min_by_key(|(_, rest)| rest.len());
            let (at, chain) = match near {
                Some((i, rest)) => (side[i].path.clone(), Some((i, rest))),
                None => (PathBuf::new(), None),
            };
            if at != self.tree_at {
                self.tree.jump(0.0);
                self.tree_at = at;
            }
            let mut count = 0;
            if let Some((i, mut rest)) = chain {
                // Too many to be useful: the middle becomes one "\u{2026}" row.
                let skip = rest.len() > 6;
                if skip {
                    rest.drain(1..rest.len() - 5);
                }
                count = rest.len();
                for (n, path) in rest.into_iter().enumerate() {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let label = if skip && n == 1 { "\u{2026}".into() } else { name.into_owned() };
                    let item = SideItem { label, path, glyph: "\u{E8B7}", kind: SideKind::Place, space: None, gap: false, title: "", depth: n + 1 };
                    side.insert(i + 1 + n, item);
                }
            }
            self.tree.set(if self.settings.tree { count as f32 * BRANCH } else { 0.0 });
        }
        if !self.side.iter().map(|s| &s.path).eq(side.iter().map(|s| &s.path)) {
            // Ignore clicks on old rows until the new ones are drawn.
            self.hits.retain(|(_, h)| !matches!(h, Hit::Side(_) | Hit::SideTree));
            let focused = self.side.get(self.side_focus).map(|s| s.path.clone());
            let same = side.iter().position(|s| Some(&s.path) == focused.as_ref());
            self.side_focus = same.unwrap_or(self.side_focus).min(side.len() - 1);
        }
        self.side = side;
    }

    /// Sidebar rows, before scrolling.
    /// Where the sidebar's rows are while the open branch is `tree` high.
    pub fn side_rects(&self, tree: f32) -> Vec<Rect> {
        let mut y = TITLE + TOOLBAR + 4.0;
        let mut rects = Vec::with_capacity(self.side.len());
        for s in &self.side {
            if s.depth > 0 {
                let above = rects.last().map_or(y, |r: &Rect| r.bottom());
                let x = GAP + 14.0 + 10.0 * s.depth.min(5) as f32;
                rects.push(Rect::new(x, above, SIDEBAR - x, BRANCH));
                continue;
            }
            if s.gap {
                y += if s.title.is_empty() { 15.0 } else { 15.0 + SIDE_TITLE };
            }
            let h = if s.space.is_some() { 52.0 } else { 34.0 };
            rects.push(Rect::new(GAP, y, SIDEBAR - GAP, h));
            y += h + 2.0;
            if s.path == self.tree_at {
                y += tree;
            }
        }
        rects
    }

    /// How far the sidebar can scroll.
    fn side_room(&self) -> f32 {
        let end = self.side_rects(self.tree.target()).iter().zip(&self.side).fold(0.0f32, |end, (r, s)| {
            if s.depth > 0 && !self.settings.tree { end } else { end.max(r.bottom()) }
        });
        (end + 8.0 + GAP - self.size.1).max(0.0)
    }
}

fn kind_of(kinds: &mut HashMap<(String, bool), Rc<Kind>>, ext: &str, is_dir: bool) -> Rc<Kind> {
    let key = (ext.to_string(), is_dir);
    kinds.entry(key).or_insert_with(|| Rc::new(shell::kind(ext, is_dir))).clone()
}

impl Band {
    pub fn rect(&self) -> Rect {
        let (x, y) = (self.from.0.min(self.to.0), self.from.1.min(self.to.1));
        Rect::new(x, y, (self.from.0 - self.to.0).abs(), (self.from.1 - self.to.1).abs())
    }
}

const SORTS: [SortKey; 4] = [SortKey::Name, SortKey::Modified, SortKey::Type, SortKey::Size];

fn sort_label(key: SortKey) -> &'static str {
    match key {
        SortKey::Modified => "Date",
        SortKey::Track => "Track number",
        _ => key.label(),
    }
}

/// What the name keeps, at least.
const NAME_ROOM: f32 = 200.0;

/// The columns of a folder nobody has chosen any for.
fn usual_columns(entries: &[Entry]) -> Vec<SortKey> {
    let (songs, plain) = COLUMNS.split_at(5);
    if songs::mostly(entries) { songs } else { plain }.to_vec()
}

/// The columns there is room for, from left to right, with their widths.
fn fitting(wanted: &[SortKey], widths: &[f32; 8], room: f32) -> Vec<(SortKey, f32)> {
    use SortKey::*;
    let mut left = room - NAME_ROOM;
    let mut fits = Vec::new();
    // The most useful ones first; what comes after the first that doesn't fit goes too.
    for key in [Title, Artist, Length, Size, Modified, Album, Track, Type].into_iter().filter(|k| wanted.contains(k)) {
        let w = key.column().map_or(0.0, |i| widths[i]);
        // Half a pixel of tolerance, as dragging goes exactly to the limit.
        if w > left + 0.5 {
            break;
        }
        left -= w;
        fits.push((key, w));
    }
    fits.sort_by_key(|(key, _)| key.column());
    fits
}

const GROUPS: [(GroupBy, &str); 5] = [
    (GroupBy::None, "None"),
    (GroupBy::Date, "Date"),
    (GroupBy::Type, "Type"),
    (GroupBy::Size, "Size"),
    (GroupBy::Name, "Name"),
];
const THEMES: [(Theme, &str); 3] =
    [(Theme::Auto, "Match Windows"), (Theme::Light, "Light"), (Theme::Dark, "Dark")];

const MK_CONTROL_BIT: usize = 8;

/// Numbers from build.rs; 1 is the program's own icon.
const ICON_DARK: usize = 2;
const ICON_LIGHT: usize = 3;

fn load_icon(id: usize, w: SYSTEM_METRICS_INDEX, h: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let instance = GetModuleHandleW(null());
        LoadImageW(instance, id as _, IMAGE_ICON, GetSystemMetrics(w), GetSystemMetrics(h), LR_SHARED)
    }
}

fn new_images(hwnd: HWND) -> Images<Bitmap> {
    let raw = hwnd as isize;
    Images::new(move || unsafe {
        PostMessageW(raw as HWND, WM_IMAGES, 0, 0);
    })
}

/// Windows ignores case, and so may a typed address.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b || a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn is_gone(path: &Path) -> bool {
    path.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn frame_button(hit_code: usize) -> Option<Cmd> {
    match hit_code as u32 {
        HTMINBUTTON => Some(Cmd::Minimize),
        HTMAXBUTTON => Some(Cmd::Maximize),
        HTCLOSE => Some(Cmd::CloseWindow),
        _ => None,
    }
}

fn item(glyph: &'static str, label: &str, keys: &'static str, cmd: Cmd) -> MenuItem {
    MenuItem::Item { glyph, label: label.into(), keys, cmd, on: true, checked: false }
}

fn enabled(mut i: MenuItem, yes: bool) -> MenuItem {
    if let MenuItem::Item { on, .. } = &mut i {
        *on = yes;
    }
    i
}

fn checked(mut i: MenuItem, yes: bool) -> MenuItem {
    if let MenuItem::Item { checked, .. } = &mut i {
        *checked = yes;
    }
    i
}

pub fn count(n: usize) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(cols: usize, sizes: &[usize]) -> (Geometry, usize) {
        let mut at = 0;
        let groups: Vec<Group> = sizes
            .iter()
            .map(|&n| {
                at += n;
                Group { label: String::new(), rows: at - n..at, total: n }
            })
            .collect();
        let view = Rect::new(0.0, 100.0, 400.0, 300.0);
        (Geometry { view, cols, cell: (400.0 / cols as f32, 50.0), list: cols == 1, groups: groups.into() }, at)
    }

    #[test]
    fn buttons_in_the_bottom_line() {
        let at = |all: f32, left: f32, right: f32| {
            let d = Dock::new(vec![("", "Open", Cmd::Open), ("", "Cut", Cmd::Cut)], vec![80.0, 70.0], all, left, right);
            let w = d.buttons.iter().map(|b| b.3).sum::<f32>();
            assert!(d.buttons.is_empty() || (d.x >= left && d.x + w <= right));
            (d.x, w, d.labels)
        };
        assert_eq!(at(900.0, 200.0, 800.0), (375.0, 150.0, true));
        // Off the middle if the text on one side is long, then without names.
        assert_eq!(at(500.0, 200.0, 400.0), (200.0, 150.0, true));
        assert_eq!(at(400.0, 200.0, 300.0), (200.0, 68.0, false));
        assert_eq!(at(300.0, 200.0, 250.0).1, 0.0);
    }

    #[test]
    fn columns_that_fit() {
        let widths = Settings::default().columns;
        let keys = |wanted: &[SortKey], room| {
            let fits = fitting(wanted, &widths, room);
            assert!(fits.iter().map(|f| f.1).sum::<f32>() <= (room - NAME_ROOM).max(0.0) + 0.5);
            fits.into_iter().map(|f| f.0.label()).collect::<Vec<_>>().join(" ")
        };
        let (songs, plain) = COLUMNS.split_at(5);
        assert_eq!(keys(songs, 900.0), "# Title Artist Album Length");
        assert_eq!(keys(songs, 700.0), "Title Artist Album Length");
        assert_eq!(keys(songs, 600.0), "Title Artist Length");
        assert_eq!(keys(songs, 100.0), "");
        assert_eq!(keys(plain, 900.0), "Modified Type Size");
        assert_eq!(keys(plain, 450.0), "Modified Size");
        assert_eq!(keys(plain, 300.0), "Size");
        assert_eq!(keys(&[], 900.0), "");
    }

    #[test]
    fn grouped_rows_follow_their_headings() {
        for cols in [1, 3, 4] {
            // The third one is collapsed.
            let (g, count) = grid(cols, &[5, 1, 0, 7]);
            let heads = g.heads();
            for (i, group) in g.groups.iter().enumerate() {
                for row in group.rows.clone() {
                    let cell = g.cell_at(row);
                    assert!(cell.y >= heads[i].bottom() && heads.get(i + 1).is_none_or(|h| cell.bottom() <= h.y));
                }
            }
            let end = g.cell_at(count - 1).bottom() - g.view.y - if cols == 1 { 0.0 } else { 10.0 };
            assert_eq!(g.height(count), end + TAIL);
            // Nothing on screen is ever skipped.
            for top in (0..900).step_by(7) {
                let (top, bottom) = (top as f32, top as f32 + 120.0);
                let rows = g.rows_between(top, bottom, count);
                for row in 0..count {
                    let c = g.cell_at(row);
                    assert!(rows.contains(&row) || c.bottom() <= top || c.y >= bottom, "{cols} {top} {row}");
                }
            }
        }
        let (plain, _) = grid(3, &[]);
        assert_eq!(plain.rows_between(-500.0, 5000.0, 8), 0..8);
        assert_eq!(plain.cell_at(4), Rect::new(10.0 + 400.0 / 3.0, 160.0, 400.0 / 3.0, 50.0));
    }

    #[test]
    fn up_and_down_cross_groups() {
        let (g, n) = grid(3, &[5, 1, 0, 7]);
        let walk = |row, down| g.vertical(row, down, n);
        assert_eq!([walk(1, true), walk(2, true), walk(4, true), walk(5, true)], [4, 4, 5, 6]);
        assert_eq!([walk(6, false), walk(5, false), walk(4, false), walk(1, false)], [5, 3, 1, 1]);
        assert_eq!([walk(10, true), walk(12, true)], [12, 12]);
        let (g, _) = grid(3, &[]);
        assert_eq!([g.vertical(1, false, 8), g.vertical(1, true, 8), g.vertical(6, true, 8)], [1, 4, 6]);
    }
}
