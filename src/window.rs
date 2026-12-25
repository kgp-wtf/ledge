//! The window itself, on Windows: messages in, `Input`s out.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::ptr::{null, null_mut};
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

use crate::com;
pub use crate::events::*;
use crate::model::to_wide;

pub type Handle = HWND;

const WM_EVENT: u32 = WM_APP + 1;
const WM_FOLDER_CHANGED: u32 = WM_APP + 2;
const WM_IMAGES: u32 = WM_APP + 3;
const MK_CONTROL_BIT: usize = 8;

/// Numbers from build.rs; 1 is the program's own icon.
const ICON_DARK: usize = 2;
const ICON_LIGHT: usize = 3;

thread_local! {
    static HOOKS: Cell<Option<Hooks>> = const { Cell::new(None) };
    static START: RefCell<Option<Start>> = const { RefCell::new(None) };
    static MIN: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
    /// Where to paint, during `Input::Paint`.
    static CANVAS: Cell<HDC> = const { Cell::new(null_mut()) };
    /// The frame button being pressed.
    static PRESSED: Cell<usize> = const { Cell::new(0) };
    /// Whether the mouse was last seen over the frame, and whether Windows
    /// will say when it leaves: (over the frame, over the rest).
    static OVER_FRAME: Cell<bool> = const { Cell::new(false) };
    static TRACKING: Cell<(bool, bool)> = const { Cell::new((false, false)) };
}

pub fn open(start: Start, hooks: Hooks) -> Option<Handle> {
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
        HOOKS.set(Some(hooks));
        MIN.set(start.min);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            to_wide(start.title).as_ptr(),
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
            return None;
        }
        SCALE.set(GetDpiForWindow(hwnd).max(96) as f32 / 96.0);
        START.set(Some(start));
        Some(hwnd)
    }
}

/// Shows the window and handles its messages until it is gone.
pub fn run(hwnd: Handle) {
    unsafe {
        if let Some(start) = START.take() {
            place(hwnd, &start);
            ShowWindow(hwnd, if start.maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });
        }
        message_loop(hwnd);
    }
}

/// Restores the last position, or a comfortable default size.
unsafe fn place(hwnd: HWND, start: &Start) {
    if let Some([x, y, w, h]) = start.size {
        let rc = RECT { left: x, top: y, right: x + w, bottom: y + h };
        // Only if that spot is still on a connected screen.
        if w > 200 && h > 200 && !MonitorFromRect(&rc, MONITOR_DEFAULTTONULL).is_null() {
            SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE);
            return;
        }
    }
    let px = |v: f32| (v * SCALE.get()) as i32;
    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE;
    SetWindowPos(hwnd, null_mut(), 0, 0, px(start.default.0), px(start.default.1), flags);
}

/// Sleeps when idle; while something moves, draws once per screen refresh.
unsafe fn message_loop(hwnd: HWND) {
    let Some(hooks) = HOOKS.get() else { return };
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
        if (hooks.step)() {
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
    let handled = HOOKS.get().and_then(|hooks| handle(hwnd, hooks, msg, wp, lp));
    handled.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wp, lp))
}

/// `None` leaves the message to Windows.
unsafe fn handle(hwnd: HWND, hooks: Hooks, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let scale = SCALE.get();
    let (x, y) = (lp as i16 as f32 / scale, (lp >> 16) as i16 as f32 / scale);
    let input = match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let before = CANVAS.replace(BeginPaint(hwnd, &mut ps));
            (hooks.input)(Input::Paint);
            CANVAS.set(before);
            EndPaint(hwnd, &ps);
            return Some(0);
        }
        WM_SIZE => {
            let (w, h) = ((lp & 0xFFFF) as f32, ((lp >> 16) & 0xFFFF) as f32);
            if w == 0.0 || h == 0.0 {
                return Some(0);
            }
            Input::Size { w: w / scale, h: h / scale, maximized: wp == SIZE_MAXIMIZED as usize }
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp as *mut MINMAXINFO);
            let (w, h) = MIN.get();
            info.ptMinTrackSize = POINT { x: (w * scale) as i32, y: (h * scale) as i32 };
            return Some(0);
        }
        WM_DPICHANGED => {
            let scale = (wp & 0xFFFF) as f32 / 96.0;
            SCALE.set(scale);
            (hooks.input)(Input::Scale(scale));
            let r = &*(lp as *const RECT);
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            SetWindowPos(hwnd, null_mut(), r.left, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            // The size in pixels may be the same as before.
            let (w, h) = size(hwnd);
            if w > 0.0 && h > 0.0 {
                (hooks.input)(Input::Size { w, h, maximized: IsZoomed(hwnd) != 0 });
            }
            return Some(0);
        }
        WM_NCHITTEST => return Some(hit_frame(hwnd, hooks, lp)),
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
            (hooks.input)(Input::ThemeChanged);
            return None;
        }
        WM_ACTIVATE => {
            (hooks.input)(Input::Focus(wp & 0xFFFF != 0));
            return None;
        }
        WM_MOUSEMOVE => {
            OVER_FRAME.set(false);
            track(hwnd, false);
            Input::Move(x, y)
        }
        WM_MOUSELEAVE => {
            TRACKING.set((TRACKING.get().0, false));
            if OVER_FRAME.get() {
                return Some(0);
            }
            Input::Leave
        }
        WM_NCMOUSEMOVE => {
            // Only the buttons light up; the rest of the frame counts as outside.
            OVER_FRAME.set(true);
            track(hwnd, true);
            let (x, y) = from_screen(hwnd, lp as i16 as i32, (lp >> 16) as i16 as i32);
            (hooks.input)(if is_button(wp) { Input::Move(x, y) } else { Input::Leave });
            return None;
        }
        WM_NCMOUSELEAVE => {
            TRACKING.set((false, TRACKING.get().1));
            PRESSED.set(0);
            if OVER_FRAME.get() {
                (hooks.input)(Input::Leave);
            }
            return None;
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
            (hooks.input)(Input::FrameDown);
            PRESSED.set(if is_button(wp) { wp } else { 0 });
            return is_button(wp).then_some(0);
        }
        WM_NCLBUTTONUP => {
            if !is_button(wp) {
                return None;
            }
            if PRESSED.replace(0) == wp {
                match wp as u32 {
                    HTMINBUTTON => minimize(hwnd),
                    HTMAXBUTTON => toggle_maximize(hwnd),
                    _ => close(hwnd),
                }
            }
            return Some(0);
        }
        WM_LBUTTONDOWN => Input::Down(x, y),
        WM_LBUTTONDBLCLK => Input::Double(x, y),
        WM_LBUTTONUP => Input::Up(x, y),
        WM_CAPTURECHANGED => Input::CaptureLost,
        WM_RBUTTONDOWN => Input::RightDown(x, y),
        WM_RBUTTONUP => Input::RightUp(x, y),
        WM_MBUTTONUP => Input::MiddleUp(x, y),
        WM_XBUTTONUP => {
            (hooks.input)(if (wp >> 16) & 0xFFFF == 1 { Input::Back } else { Input::Forward });
            return Some(1);
        }
        WM_MOUSEWHEEL => {
            Input::Wheel { turns: (wp >> 16) as i16 as f32 / 120.0, ctrl: wp & MK_CONTROL_BIT != 0 }
        }
        // Keys the app has no use for go on to Windows, such as Alt+F4.
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            return (hooks.input)(Input::Key { key: wp as u16, repeat: lp & (1 << 30) != 0 }).then_some(0);
        }
        WM_CHAR => Input::Char(wp as u16),
        WM_IME_STARTCOMPOSITION => {
            (hooks.input)(Input::Ime);
            return None;
        }
        WM_SETCURSOR if lp & 0xFFFF == HTCLIENT as isize => {
            let shape = match (hooks.cursor)() {
                Cursor::Text => IDC_IBEAM,
                Cursor::SizeWe => IDC_SIZEWE,
                Cursor::Arrow => IDC_ARROW,
            };
            SetCursor(LoadCursorW(null_mut(), shape));
            return Some(1);
        }
        WM_TIMER => Input::Timer(wp),
        WM_FOLDER_CHANGED => Input::FolderChanged(wp),
        WM_IMAGES => Input::Images,
        WM_EVENT => Input::Event(*Box::from_raw(lp as *mut Box<dyn Any + Send>)),
        WM_DEVICECHANGE => {
            (hooks.input)(Input::Drives);
            return Some(1);
        }
        WM_CLOSE => Input::Close,
        WM_ENDSESSION if wp != 0 => Input::End,
        _ => return None,
    };
    (hooks.input)(input).then_some(0)
}

fn is_button(hit: usize) -> bool {
    matches!(hit as u32, HTMINBUTTON | HTMAXBUTTON | HTCLOSE)
}

/// Asks Windows to say when the mouse leaves.
unsafe fn track(hwnd: HWND, frame: bool) {
    let (outer, inner) = TRACKING.get();
    if if frame { outer } else { inner } {
        return;
    }
    TRACKING.set(if frame { (true, inner) } else { (outer, true) });
    let mut t = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: if frame { TME_LEAVE | TME_NONCLIENT } else { TME_LEAVE },
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    TrackMouseEvent(&mut t);
}

/// Dragging and resizing by the parts of the title bar that are empty.
unsafe fn hit_frame(hwnd: HWND, hooks: Hooks, lp: LPARAM) -> LRESULT {
    let outside = DefWindowProcW(hwnd, WM_NCHITTEST, 0, lp);
    if outside != HTCLIENT as isize {
        return outside;
    }
    let (x, y) = from_screen(hwnd, lp as i16 as i32, (lp >> 16) as i16 as i32);
    let hit = match (hooks.frame)(x, y) {
        // Saying which button this is gives Windows 11 its snap layouts menu.
        Frame::Minimize => HTMINBUTTON,
        Frame::Maximize => HTMAXBUTTON,
        Frame::Close => HTCLOSE,
        _ if y < 5.0 && IsZoomed(hwnd) == 0 => HTTOP,
        Frame::Caption => HTCAPTION,
        Frame::Client => HTCLIENT,
    };
    hit as isize
}

// ---- what the app can ask for ----------------------------------------------

pub fn destroy(h: Handle) {
    unsafe { DestroyWindow(h) };
}

/// Closes the window as its button does, which the app can refuse.
pub fn close(h: Handle) {
    unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
}

pub fn redraw(h: Handle) {
    unsafe { InvalidateRect(h, null(), 0) };
}

pub fn set_timer(h: Handle, id: usize, ms: u32) {
    unsafe { SetTimer(h, id, ms, None) };
}

pub fn kill_timer(h: Handle, id: usize) {
    unsafe { KillTimer(h, id) };
}

pub fn capture(h: Handle) {
    unsafe { SetCapture(h) };
}

pub fn release(_: Handle) {
    unsafe { ReleaseCapture() };
}

pub fn title(h: Handle, text: &str) {
    unsafe { SetWindowTextW(h, to_wide(text).as_ptr()) };
}

pub fn minimize(h: Handle) {
    unsafe { PostMessageW(h, WM_SYSCOMMAND, SC_MINIMIZE as usize, 0) };
}

pub fn toggle_maximize(h: Handle) {
    let action = if unsafe { IsZoomed(h) } != 0 { SC_RESTORE } else { SC_MAXIMIZE };
    unsafe { PostMessageW(h, WM_SYSCOMMAND, action as usize, 0) };
}

pub fn is_minimized(h: Handle) -> bool {
    unsafe { IsIconic(h) != 0 }
}

pub fn scale(_: Handle) -> f32 {
    SCALE.get()
}

pub fn size(h: Handle) -> (f32, f32) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(h, &mut rc) };
    (rc.right as f32 / SCALE.get(), rc.bottom as f32 / SCALE.get())
}

/// Where the window is when it isn't maximized, and whether it is.
pub fn placement(h: Handle) -> Option<([i32; 4], bool)> {
    unsafe {
        let mut p: WINDOWPLACEMENT = std::mem::zeroed();
        p.length = size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(h, &mut p) == 0 {
            return None;
        }
        let r = p.rcNormalPosition;
        let maximized = IsZoomed(h) != 0 || (IsIconic(h) != 0 && p.flags & WPF_RESTORETOMAXIMIZED != 0);
        Some(([r.left, r.top, r.right - r.left, r.bottom - r.top], maximized))
    }
}

pub fn from_screen(h: Handle, x: i32, y: i32) -> (f32, f32) {
    let mut p = POINT { x, y };
    unsafe { ScreenToClient(h, &mut p) };
    (p.x as f32 / SCALE.get(), p.y as f32 / SCALE.get())
}

pub fn to_screen(h: Handle, p: (f32, f32)) -> (i32, i32) {
    let mut p = POINT { x: (p.0 * SCALE.get()) as i32, y: (p.1 * SCALE.get()) as i32 };
    unsafe { ClientToScreen(h, &mut p) };
    (p.x, p.y)
}

/// The whole window becomes glass; Windows blurs what is behind it.
pub fn glass(h: Handle) -> bool {
    unsafe {
        let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        DwmExtendFrameIntoClientArea(h, &margins);
        let acrylic: i32 = 3; // DWMSBT_TRANSIENTWINDOW
        DwmSetWindowAttribute(h, DWMWA_SYSTEMBACKDROP_TYPE as u32, &acrylic as *const _ as _, 4) >= 0
    }
}

pub fn dark(h: Handle, on: bool) {
    let on = on as i32;
    unsafe { DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &on as *const _ as _, 4) };
}

/// The icon in the taskbar and in Alt+Tab.
pub fn icon(h: Handle, light: bool) {
    let id = if light { ICON_LIGHT } else { ICON_DARK };
    unsafe {
        SendMessageW(h, WM_SETICON, ICON_BIG as usize, load_icon(id, SM_CXICON, SM_CYICON) as isize);
        SendMessageW(h, WM_SETICON, ICON_SMALL as usize, load_icon(id, SM_CXSMICON, SM_CYSMICON) as isize);
    }
}

fn load_icon(id: usize, w: SYSTEM_METRICS_INDEX, h: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let instance = GetModuleHandleW(null());
        LoadImageW(instance, id as _, IMAGE_ICON, GetSystemMetrics(w), GetSystemMetrics(h), LR_SHARED)
    }
}

pub fn key_down(key: u16) -> bool {
    unsafe { GetKeyState(key as i32) < 0 }
}

/// Puts an input method's window at the caret.
pub fn place_ime(h: Handle, x: f32, y: f32, _height: f32) {
    let at = POINT { x: (x * SCALE.get()) as i32, y: (y * SCALE.get()) as i32 };
    unsafe {
        let ime = ImmGetContext(h);
        let form = COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: at, rcArea: std::mem::zeroed() };
        ImmSetCompositionWindow(ime, &form);
        ImmReleaseContext(h, ime);
    }
}

pub fn ask(h: Handle, text: &str) -> bool {
    let (text, title) = (to_wide(text), to_wide("Ledge"));
    unsafe { MessageBoxW(h, text.as_ptr(), title.as_ptr(), MB_ICONQUESTION | MB_YESNO) == IDYES }
}

/// Sends an `Input::Event` from any thread.
pub fn post(h: Handle, event: Box<dyn Any + Send>) {
    let raw = Box::into_raw(Box::new(event));
    unsafe {
        if PostMessageW(h, WM_EVENT, 0, raw as isize) == 0 {
            drop(Box::from_raw(raw));
        }
    }
}

/// Sends an `Input::Images` from any thread.
pub fn wake_images(h: Handle) {
    unsafe { PostMessageW(h, WM_IMAGES, 0, 0) };
}

/// Where to paint, during `Input::Paint`.
pub fn canvas() -> HDC {
    CANVAS.get()
}

/// Sends an `Input::FolderChanged` when something in a folder changes.
pub struct Watch(HANDLE);

pub fn watch(hwnd: Handle, path: &Path, id: usize) -> Option<Watch> {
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
        Some(Watch(stop))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.0);
            CloseHandle(self.0);
        }
    }
}
