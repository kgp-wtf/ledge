//! Everything that talks to the Windows shell through COM: pictures, drag and
//! drop, Explorer's own context menu and shortcuts. No lock or borrow is ever
//! held across a COM call or a hook, because any of them can re-enter the app.

use std::cell::{Cell, RefCell};
use std::ffi::{c_void, OsString};
use std::mem::{size_of, zeroed, ManuallyDrop};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{fence, AtomicU32, Ordering};

use windows::core::{IUnknown, IUnknown_Vtbl, Interface, Result, GUID, HRESULT, PCSTR, PCWSTR};
use windows::Win32::Foundation::{HWND as WinHwnd, LPARAM, LRESULT, POINT, POINTL, SIZE, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IDataObject, IPersistFile, CLSCTX_INPROC_SERVER, FORMATETC,
    STGMEDIUM, STGMEDIUM_0, STGM_READ,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Vtbl, OleFlushClipboard, RegisterDragDrop, ReleaseStgMedium,
    RevokeDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CLSID_DragDropHelper, DragQueryFileW, IContextMenu,
    IContextMenu2, IContextMenu3, IDropTargetHelper, ILFindLastID, ILFree, IShellFolder,
    IShellItemImageFactory, IShellLinkW, SHBindToParent,
    SHCreateItemFromParsingName, SHDoDragDrop, SHGetDesktopFolder,
    SHGetNameFromIDList, SHParseDisplayName, ShellLink, CMF_EXTENDEDVERBS, CMF_NORMAL,
    CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, HDROP, SIGDN_FILESYSPATH, SIIGBF_ICONONLY,
    SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::HMENU as WinHmenu;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VK_LBUTTON, VK_RBUTTON, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetMenuItemCount, TrackPopupMenuEx, HMENU, SW_SHOWNORMAL,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
};

// ---------------------------------------------------------------- helpers

/// Nul-terminated text the shell can parse: it accepts neither the \\?\ prefix
/// nor forward slashes.
pub fn shell_path(path: &Path) -> Vec<u16> {
    const LONG: [u16; 4] = [92, 92, 63, 92];
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.starts_with(&LONG) {
        let unc = wide.len() > 8
            && String::from_utf16_lossy(&wide[4..8]).eq_ignore_ascii_case("UNC\\");
        if unc {
            wide.drain(2..8);
        } else {
            wide.drain(..4);
        }
    }
    wide.iter_mut().filter(|c| **c == 47).for_each(|c| *c = 92);
    wide.push(0);
    wide
}

/// Absolute item ids, freed on drop.
struct Ids(Vec<*const ITEMIDLIST>);

impl Ids {
    /// Paths that no longer exist are left out.
    fn new(paths: &[PathBuf]) -> Option<Ids> {
        let mut ids = Ids(Vec::with_capacity(paths.len()));
        // To the shell an empty or relative name can mean the desktop.
        for path in paths.iter().filter(|p| p.is_absolute()) {
            let wide = shell_path(path);
            let mut id = null_mut();
            let ok = unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut id, 0, None) };
            if ok.is_ok() && !id.is_null() {
                ids.0.push(id);
            }
        }
        (!ids.0.is_empty()).then_some(ids)
    }

    /// The same for items from several folders, such as search results. The
    /// desktop is the root of everything, so it understands absolute ids.
    fn from_desktop<T: Interface>(&self, hwnd: HWND) -> Result<T> {
        unsafe { SHGetDesktopFolder()?.GetUIObjectOf(WinHwnd(hwnd), &self.0, None) }
    }

    fn interface<T: Interface>(&self, hwnd: HWND, paths: &[PathBuf]) -> Option<T> {
        if same_parent(paths) {
            if let Ok(found) = self.from_parent(hwnd) {
                return Some(found);
            }
        }
        self.from_desktop(hwnd).ok()
    }

    /// Asks the shared parent folder for an interface on all the items.
    fn from_parent<T: Interface>(&self, hwnd: HWND) -> Result<T> {
        unsafe {
            let folder: IShellFolder = SHBindToParent(self.0[0], None)?;
            // The last part points into the absolute ids, which outlive the call.
            let last: Vec<*const ITEMIDLIST> =
                self.0.iter().map(|id| ILFindLastID(*id) as *const _).collect();
            folder.GetUIObjectOf(WinHwnd(hwnd), &last, None)
        }
    }
}

impl Drop for Ids {
    fn drop(&mut self) {
        for id in &self.0 {
            unsafe { ILFree(Some(*id)) };
        }
    }
}

fn same_parent(paths: &[PathBuf]) -> bool {
    let first = paths[0].parent();
    paths.iter().all(|p| p.parent() == first)
}

// --------------------------------------------------------------- pictures

/// Premultiplied BGRA, top row first.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// The thumbnail (`thumbnail_only`) or the plain file icon, at most `px` on a
/// side. May take a while: call it on a worker. The thread needs COM.
pub fn load_image(path: &Path, px: u32, thumbnail_only: bool) -> Option<Pixels> {
    if !path.is_absolute() {
        return None;
    }
    let wide = shell_path(path);
    let px = px.clamp(1, 2048) as i32;
    let flags = if thumbnail_only { SIIGBF_THUMBNAILONLY } else { SIIGBF_ICONONLY };
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let bitmap = item.GetImage(SIZE { cx: px, cy: px }, flags).ok()?;
        if bitmap.is_invalid() {
            return None;
        }
        let pixels = read_bitmap(bitmap.0);
        DeleteObject(bitmap.0);
        pixels
    }
}

unsafe fn read_bitmap(bitmap: *mut c_void) -> Option<Pixels> {
    let mut about: BITMAP = zeroed();
    let size = size_of::<BITMAP>() as i32;
    if GetObjectW(bitmap, size, &mut about as *mut _ as *mut _) == 0 {
        return None;
    }
    let (w, h) = (about.bmWidth, about.bmHeight.abs());
    if !(1..=8192).contains(&w) || !(1..=8192).contains(&h) {
        return None;
    }
    let mut info: BITMAPINFO = zeroed();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..zeroed()
    };
    let mut data = vec![0u8; w as usize * h as usize * 4];
    let dc = CreateCompatibleDC(null_mut());
    if dc.is_null() {
        return None;
    }
    let bits = data.as_mut_ptr() as *mut _;
    let rows = GetDIBits(dc, bitmap, 0, h as u32, bits, &mut info, DIB_RGB_COLORS);
    DeleteDC(dc);
    if rows != h {
        return None;
    }
    fix_alpha(&mut data, about.bmBitsPixel == 32);
    Some(Pixels { w: w as u32, h: h as u32, data })
}

/// Thumbnail handlers disagree about alpha: some leave it zero, some do not
/// premultiply. Ends up as valid premultiplied pixels in every case.
fn fix_alpha(data: &mut [u8], has_alpha: bool) {
    let no_alpha = data.chunks_exact(4).all(|p| p[3] == 0);
    if !has_alpha || (no_alpha && data.iter().any(|b| *b != 0)) {
        data.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        return;
    }
    // A colour brighter than its alpha cannot be premultiplied (2 for rounding).
    let straight = data
        .chunks_exact(4)
        .any(|p| p[..3].iter().any(|c| *c as u32 > p[3] as u32 + 2));
    for p in data.chunks_exact_mut(4) {
        let a = p[3];
        for c in &mut p[..3] {
            *c = if straight { ((*c as u32 * a as u32 + 127) / 255) as u8 } else { (*c).min(a) };
        }
    }
}

// ------------------------------------------------------------ drag source

fn data_object(hwnd: HWND, paths: &[PathBuf]) -> Option<IDataObject> {
    Ids::new(paths)?.interface(hwnd, paths)
}

/// Drags files out of the window. Blocks until they are dropped or cancelled.
///
/// The result is deliberately ignored. A target that moved the files itself has
/// already removed them; one that copied them and expects us to delete the
/// originals leaves the user with two copies, which is the safe outcome.
pub fn start_drag(hwnd: HWND, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let Some(data) = data_object(hwnd, paths) else { return };
    unsafe {
        // If the button is already up, the drag would drop at once on whatever
        // is under the pointer.
        if GetAsyncKeyState(VK_LBUTTON as i32) >= 0 && GetAsyncKeyState(VK_RBUTTON as i32) >= 0 {
            return;
        }
        let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        let _ = SHDoDragDrop(WinHwnd(hwnd), &data, None, allowed);
    }
}

// ------------------------------------------------------------ drop target

pub struct DropInfo<'a> {
    pub files: &'a [PathBuf],
    /// Screen pixels.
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
pub struct DropHooks {
    pub over: fn(&DropInfo) -> DropAction,
    pub leave: fn(),
    pub drop: fn(&DropInfo) -> DropAction,
}

const HGLOBAL_MEDIUM: u32 = 1;
const CF_HDROP: u16 = 15;
const KEY_RIGHT: u32 = 0x02;
const KEY_SHIFT: u32 = 0x04;
const KEY_CTRL: u32 = 0x08;
const KEY_ALT: u32 = 0x20;

fn global_format(format: u16) -> FORMATETC {
    FORMATETC { cfFormat: format, ptd: null_mut(), dwAspect: 1, lindex: -1, tymed: HGLOBAL_MEDIUM }
}

/// The real files in a data object; empty when it carries something else.
fn dropped_files(data: &IDataObject) -> Vec<PathBuf> {
    let mut files = Vec::new();
    unsafe {
        let Ok(mut medium) = data.GetData(&global_format(CF_HDROP)) else { return files };
        if medium.tymed == HGLOBAL_MEDIUM && !medium.u.hGlobal.is_invalid() {
            let list = HDROP(medium.u.hGlobal.0);
            for i in 0..DragQueryFileW(list, u32::MAX, None) {
                let mut text = vec![0u16; DragQueryFileW(list, i, None) as usize + 1];
                let len = DragQueryFileW(list, i, Some(&mut text)) as usize;
                if len > 0 {
                    files.push(PathBuf::from(OsString::from_wide(&text[..len])));
                }
            }
        }
        ReleaseStgMedium(&mut medium);
    }
    files
}

/// Leaves a DROPEFFECT for the drag source, e.g. "Performed DropEffect".
fn set_effect(data: &IDataObject, name: &str, effect: DROPEFFECT) {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe {
        let format = RegisterClipboardFormatW(name.as_ptr());
        if format == 0 {
            return;
        }
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, 4) else { return };
        let mut medium = STGMEDIUM {
            tymed: HGLOBAL_MEDIUM,
            u: STGMEDIUM_0 { hGlobal: memory },
            pUnkForRelease: ManuallyDrop::new(None),
        };
        let at = GlobalLock(memory) as *mut u32;
        let mut given = false;
        if !at.is_null() {
            *at = effect.0;
            let _ = GlobalUnlock(memory);
            // On success the data object owns the memory.
            given = data.SetData(&global_format(format as u16), &medium, true).is_ok();
        }
        if !given {
            ReleaseStgMedium(&mut medium);
        }
    }
}

/// A COM object written by hand: the `implement` macro would need another
/// dependency. The vtable pointer must come first.
#[repr(C)]
struct Target {
    vtable: *const IDropTarget_Vtbl,
    count: AtomicU32,
    hwnd: HWND,
    hooks: DropHooks,
    helper: Option<IDropTargetHelper>,
    files: RefCell<Rc<[PathBuf]>>,
    /// Button state while dragging: by the time of the drop it is already up.
    right: Cell<bool>,
}

impl Target {
    fn create(hwnd: HWND, hooks: DropHooks) -> IDropTarget {
        // Without the helper only the drag picture is missing.
        let helper = unsafe {
            CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok()
        };
        let files = RefCell::new(Vec::new().into());
        let target = Box::new(Target {
            vtable: &TARGET_VTABLE,
            count: AtomicU32::new(1),
            hwnd,
            hooks,
            helper,
            files,
            right: Cell::new(false),
        });
        // The interface owns the one reference; `release` frees the box.
        unsafe { IDropTarget::from_raw(Box::into_raw(target) as *mut c_void) }
    }

    /// Describes the drag to a hook. A source that allows only one of copy and
    /// move looks as if the matching key were held, so the app picks that one.
    fn ask(
        &self,
        hook: fn(&DropInfo) -> DropAction,
        files: &[PathBuf],
        keys: u32,
        at: &POINTL,
        allowed: DROPEFFECT,
    ) -> DropAction {
        let copy = allowed.0 & DROPEFFECT_COPY.0 != 0;
        let moves = allowed.0 & DROPEFFECT_MOVE.0 != 0;
        if files.is_empty() || !(copy || moves) {
            return DropAction::None;
        }
        let free = copy && moves;
        hook(&DropInfo {
            files,
            x: at.x,
            y: at.y,
            ctrl: if free { keys & KEY_CTRL != 0 } else { copy },
            shift: if free { keys & KEY_SHIFT != 0 } else { moves },
            alt: free && keys & KEY_ALT != 0,
            right_button: free && self.right.get(),
        })
    }

    /// What to show for a hovering drag.
    fn hover(&self, files: &[PathBuf], keys: u32, at: &POINTL, allowed: DROPEFFECT) -> DROPEFFECT {
        let effect = match self.ask(self.hooks.over, files, keys, at, allowed) {
            DropAction::None => DROPEFFECT_NONE,
            DropAction::Copy => DROPEFFECT_COPY,
            DropAction::Move => DROPEFFECT_MOVE,
        };
        effect & allowed
    }
}

impl Target {
    fn enter(
        &self,
        data: Option<&IDataObject>,
        keys: u32,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) {
        let files: Rc<[PathBuf]> = data.map(dropped_files).unwrap_or_default().into();
        let old = self.files.replace(files.clone());
        drop(old);
        self.right.set(keys & KEY_RIGHT != 0);
        let shown = unsafe {
            if effect.is_null() {
                return;
            }
            let shown = self.hover(&files, keys, at, *effect);
            *effect = shown;
            shown
        };
        if let (Some(helper), Some(data)) = (&self.helper, data) {
            let at = POINT { x: at.x, y: at.y };
            let _ = unsafe { helper.DragEnter(WinHwnd(self.hwnd), data, &at, shown) };
        }
    }

    fn over(
        &self,
        keys: u32,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) {
        if effect.is_null() {
            return;
        }
        let files = self.files.borrow().clone();
        self.right.set(keys & KEY_RIGHT != 0);
        let shown = unsafe {
            let shown = self.hover(&files, keys, at, *effect);
            *effect = shown;
            shown
        };
        if let Some(helper) = &self.helper {
            let _ = unsafe { helper.DragOver(&POINT { x: at.x, y: at.y }, shown) };
        }
    }

    fn left(&self) {
        let old = self.files.replace(Vec::new().into());
        drop(old);
        if let Some(helper) = &self.helper {
            let _ = unsafe { helper.DragLeave() };
        }
        (self.hooks.leave)();
    }

    fn dropped(
        &self,
        data: Option<&IDataObject>,
        keys: u32,
        at: &POINTL,
        effect: *mut DROPEFFECT,
    ) {
        let old = self.files.replace(Vec::new().into());
        drop(old);
        let allowed = if effect.is_null() { DROPEFFECT_NONE } else { unsafe { *effect } };
        // Read again: archive tools only extract the files for the real drop.
        let files = data.map(dropped_files).unwrap_or_default();
        let planned = self.hover(&files, keys, at, allowed);

        // Take the drag picture away before the hook, which may block.
        if let (Some(helper), Some(data)) = (&self.helper, data) {
            let _ = unsafe { helper.Drop(data, &POINT { x: at.x, y: at.y }, planned) };
        }
        let done = if planned == DROPEFFECT_NONE {
            (self.hooks.leave)();
            DropAction::None
        } else {
            self.ask(self.hooks.drop, &files, keys, at, allowed)
        };

        // "Optimized move" from Microsoft's shell data transfer rules: the
        // target has moved the files itself, so it must not report MOVE in the
        // effect or in Performed DropEffect. Either would let the source delete
        // the originals. What the user saw goes into the Logical format.
        let (performed, logical) = match done {
            DropAction::None => (DROPEFFECT_NONE, DROPEFFECT_NONE),
            DropAction::Copy => (DROPEFFECT_COPY, DROPEFFECT_COPY),
            DropAction::Move => (DROPEFFECT_NONE, DROPEFFECT_MOVE),
        };
        if let Some(data) = data {
            set_effect(data, "Performed DropEffect", performed);
            set_effect(data, "Logical Performed DropEffect", logical);
        }
        if !effect.is_null() {
            unsafe { *effect = performed };
        }
    }
}

static TARGET_VTABLE: IDropTarget_Vtbl = IDropTarget_Vtbl {
    base__: IUnknown_Vtbl { QueryInterface: query, AddRef: add_ref, Release: release },
    DragEnter: drag_enter,
    DragOver: drag_over,
    DragLeave: drag_leave,
    Drop: drag_drop,
};

const S_OK: HRESULT = HRESULT(0);

unsafe extern "system" fn query(
    this: *mut c_void,
    id: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if id.is_null() || out.is_null() {
        return HRESULT(0x8000_4003_u32 as i32); // E_POINTER
    }
    if *id == IDropTarget::IID || *id == IUnknown::IID {
        add_ref(this);
        *out = this;
        return S_OK;
    }
    *out = null_mut();
    HRESULT(0x8000_4002_u32 as i32) // E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    (*(this as *const Target)).count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    let left = (*(this as *const Target)).count.fetch_sub(1, Ordering::Release) - 1;
    if left == 0 {
        fence(Ordering::Acquire);
        drop(Box::from_raw(this as *mut Target));
    }
    left
}

// A hook may unregister the window, so each call keeps the target alive.
unsafe fn alive(this: &*mut c_void) -> (IDropTarget, &Target) {
    let keep = IDropTarget::from_raw_borrowed(this).unwrap().clone();
    (keep, &*(*this as *const Target))
}

unsafe extern "system" fn drag_enter(
    this: *mut c_void,
    data: *mut c_void,
    keys: MODIFIERKEYS_FLAGS,
    at: POINTL,
    effect: *mut DROPEFFECT,
) -> HRESULT {
    let (_keep, target) = alive(&this);
    target.enter(IDataObject::from_raw_borrowed(&data), keys.0, &at, effect);
    S_OK
}

unsafe extern "system" fn drag_over(
    this: *mut c_void,
    keys: MODIFIERKEYS_FLAGS,
    at: POINTL,
    effect: *mut DROPEFFECT,
) -> HRESULT {
    let (_keep, target) = alive(&this);
    target.over(keys.0, &at, effect);
    S_OK
}

unsafe extern "system" fn drag_leave(this: *mut c_void) -> HRESULT {
    let (_keep, target) = alive(&this);
    target.left();
    S_OK
}

unsafe extern "system" fn drag_drop(
    this: *mut c_void,
    data: *mut c_void,
    keys: MODIFIERKEYS_FLAGS,
    at: POINTL,
    effect: *mut DROPEFFECT,
) -> HRESULT {
    let (_keep, target) = alive(&this);
    target.dropped(IDataObject::from_raw_borrowed(&data), keys.0, &at, effect);
    S_OK
}

pub fn register_drop(hwnd: HWND, hooks: DropHooks) -> bool {
    let target = Target::create(hwnd, hooks);
    unsafe { RegisterDragDrop(WinHwnd(hwnd), &target).is_ok() }
}

pub fn unregister_drop(hwnd: HWND) {
    let _ = unsafe { RevokeDragDrop(WinHwnd(hwnd)) };
}

// ----------------------------------------------- Explorer's context menu

thread_local! {
    /// Set only while the menu is on screen.
    static OPEN_MENU: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
}

struct Menu {
    handle: HMENU,
    commands: IContextMenu,
}

const FIRST_COMMAND: u32 = 1;
const LAST_COMMAND: u32 = 0x7fff;

impl Menu {
    fn build(hwnd: HWND, paths: &[PathBuf], extended: bool) -> Option<Menu> {
        if paths.is_empty() {
            return None;
        }
        let commands: IContextMenu = Ids::new(paths)?.interface(hwnd, paths)?;
        let handle = unsafe { CreatePopupMenu() };
        if handle.is_null() {
            return None;
        }
        let menu = Menu { handle, commands };
        let flags = if extended { CMF_NORMAL | CMF_EXTENDEDVERBS } else { CMF_NORMAL };
        unsafe {
            let handle = WinHmenu(menu.handle);
            menu.commands
                .QueryContextMenu(handle, 0, FIRST_COMMAND, LAST_COMMAND, flags)
                .ok()?;
            (GetMenuItemCount(menu.handle) > 0).then_some(menu)
        }
    }

    fn run(&self, hwnd: HWND, command: u32, folder: Option<&Path>, x: i32, y: i32) {
        const UNICODE: u32 = 0x4000;
        const POINT_GIVEN: u32 = 0x2000_0000;
        let folder = folder.map(shell_path);
        // A command is passed as a small number in place of the verb's text.
        let verb = (command - FIRST_COMMAND) as usize;
        // Shift is not passed on: it would turn Delete into a permanent delete.
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: UNICODE | POINT_GIVEN,
            hwnd: WinHwnd(hwnd),
            lpVerb: PCSTR(verb as *const u8),
            lpVerbW: PCWSTR(verb as *const u16),
            lpDirectoryW: PCWSTR(folder.as_ref().map_or(null(), |f| f.as_ptr())),
            nShow: SW_SHOWNORMAL,
            ptInvoke: POINT { x, y },
            ..Default::default()
        };
        unsafe {
            let info = &info as *const _ as *const CMINVOKECOMMANDINFO;
            let _ = self.commands.InvokeCommand(info);
            // After Cut or Copy, keep the files on the clipboard when the app
            // closes. Does nothing if this thread does not own the clipboard.
            let _ = OleFlushClipboard();
        }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.handle) };
    }
}

/// Shows Explorer's full menu at a screen position and runs the choice.
/// True if the menu was shown, also when the user then cancelled it.
pub fn windows_menu(hwnd: HWND, paths: &[PathBuf], x: i32, y: i32) -> bool {
    if OPEN_MENU.with(|open| open.borrow().is_some()) {
        return false;
    }
    let extended = unsafe { GetKeyState(VK_SHIFT as i32) } < 0;
    let Some(menu) = Menu::build(hwnd, paths, extended) else { return false };
    OPEN_MENU.with(|open| *open.borrow_mut() = Some(menu.commands.clone()));
    let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
    let command = unsafe { TrackPopupMenuEx(menu.handle, flags, x, y, hwnd, null()) };
    let closed = OPEN_MENU.with(|open| open.borrow_mut().take());
    drop(closed);
    if command >= FIRST_COMMAND as i32 {
        let folder = paths.first().and_then(|p| p.parent());
        menu.run(hwnd, command as u32, folder, x, y);
    }
    true
}

/// Lets the open menu fill and draw its submenus. `Some` is the answer for the
/// window procedure; `None` means the message is not for the menu.
pub fn menu_message(msg: u32, wp: usize, lp: isize) -> Option<isize> {
    match msg {
        WM_INITMENUPOPUP | WM_MENUCHAR => {}
        // Zero means a menu; anything else is a control.
        WM_DRAWITEM | WM_MEASUREITEM if wp == 0 => {}
        _ => return None,
    }
    let commands = OPEN_MENU.with(|open| open.borrow().clone())?;
    menu_answer(&commands, msg, wp, lp)
}

fn menu_answer(commands: &IContextMenu, msg: u32, wp: usize, lp: isize) -> Option<isize> {
    let (wp, lp) = (WPARAM(wp), LPARAM(lp));
    let handled = if msg == WM_INITMENUPOPUP { 0 } else { 1 };
    unsafe {
        if let Ok(menu) = commands.cast::<IContextMenu3>() {
            let mut result = LRESULT(0);
            menu.HandleMenuMsg2(msg, wp, lp, Some(&mut result)).ok()?;
            return Some(if msg == WM_MENUCHAR { result.0 } else { handled });
        }
        if msg == WM_MENUCHAR {
            return None; // needs IContextMenu3
        }
        commands.cast::<IContextMenu2>().ok()?.HandleMenuMsg(msg, wp, lp).ok()?;
        Some(handled)
    }
}

// -------------------------------------------------------------- shortcuts

/// Where a .lnk points, if that is a folder that exists. Never shows the
/// "searching for the target" window.
pub fn shortcut_folder(lnk: &Path) -> Option<PathBuf> {
    if !lnk.extension()?.eq_ignore_ascii_case("lnk") {
        return None;
    }
    let file = shell_path(lnk);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistFile>().ok()?.Load(PCWSTR(file.as_ptr()), STGM_READ).ok()?;
        let mut text = [0u16; 1024];
        let _ = link.GetPath(&mut text, null_mut(), 0);
        let len = text.iter().position(|c| *c == 0).unwrap_or(0);
        let mut target = PathBuf::from(OsString::from_wide(&text[..len]));
        if len == 0 {
            // Special folders are stored as an item id only.
            let id = link.GetIDList().ok().filter(|id| !id.is_null())?;
            let name = SHGetNameFromIDList(id, SIGDN_FILESYSPATH);
            ILFree(Some(id));
            let name = name.ok()?;
            target = PathBuf::from(OsString::from_wide(name.as_wide()));
            CoTaskMemFree(Some(name.0 as *const _));
        }
        (target.is_absolute() && target.is_dir()).then_some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetMenuItemID, GetSubMenu, HWND_MESSAGE,
    };

    struct Ole;
    impl Ole {
        fn new() -> Ole {
            unsafe { OleInitialize(None).unwrap() };
            Ole
        }
    }
    impl Drop for Ole {
        fn drop(&mut self) {
            unsafe { OleUninitialize() };
        }
    }

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Temp {
            let id = std::process::id();
            let dir = std::env::temp_dir().join(format!("ledge-com-{id}-{name}"));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
        fn file(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            path
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A 24-bit BMP; `color` gives RGB.
    fn bmp(w: u32, h: u32, color: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let row = (w * 3).div_ceil(4) * 4;
        let mut out = b"BM".to_vec();
        for v in [54 + row * h, 0, 54, 40, w, h, 1 | 24 << 16, 0, row * h, 2835, 2835, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        for y in (0..h).rev() {
            for x in 0..w {
                let [r, g, b] = color(x, y);
                out.extend([b, g, r]);
            }
            let used = out.len() - 54;
            out.resize(54 + used.div_ceil(row as usize) * row as usize, 0);
        }
        out
    }

    /// An uncompressed RGBA PNG.
    fn png(w: u32, h: u32, color: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, name: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let body = [name, data].concat();
            let mut crc = !0u32;
            for b in &body {
                crc ^= *b as u32;
                for _ in 0..8 {
                    crc = crc >> 1 ^ if crc & 1 == 1 { 0xEDB8_8320 } else { 0 };
                }
            }
            out.extend(body);
            out.extend((!crc).to_be_bytes());
        }
        let mut raw = Vec::new();
        for y in 0..h {
            raw.push(0);
            (0..w).for_each(|x| raw.extend(color(x, y)));
        }
        let mut z = vec![0x78, 1];
        let blocks = raw.chunks(60000).count();
        for (i, part) in raw.chunks(60000).enumerate() {
            z.push((i + 1 == blocks) as u8);
            z.extend((part.len() as u16).to_le_bytes());
            z.extend((!(part.len() as u16)).to_le_bytes());
            z.extend(part);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for v in &raw {
            a = (a + *v as u32) % 65521;
            b = (b + a) % 65521;
        }
        z.extend((b << 16 | a).to_be_bytes());
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let head = [&w.to_be_bytes()[..], &h.to_be_bytes()[..], &[8, 6, 0, 0, 0]].concat();
        chunk(&mut out, b"IHDR", &head);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn at(p: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * p.w + x) * 4) as usize;
        p.data[i..i + 4].try_into().unwrap()
    }

    fn near(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 6)
    }

    #[test]
    fn thumbnails_are_upright_and_opaque() {
        let (_ole, dir) = (Ole::new(), Temp::new("bmp"));
        let half = |_, y| if y < 100 { [255, 0, 0] } else { [0, 0, 255] };
        let path = dir.file("Größe 图片 🎨.bmp", &bmp(400, 200, half));
        let p = load_image(&path, 96, true).expect("thumbnail");
        assert_eq!((p.w, p.h), (96, 48));
        assert_eq!(p.data.len(), 96 * 48 * 4);
        assert!(near(at(&p, 48, 8), [0, 0, 255, 255]), "{:?}", at(&p, 48, 8));
        assert!(near(at(&p, 48, 40), [255, 0, 0, 255]), "{:?}", at(&p, 48, 40));
    }

    #[test]
    fn transparency_is_premultiplied() {
        let (_ole, dir) = (Ole::new(), Temp::new("png"));
        let bands = |x, _| match x {
            0..=99 => [255, 0, 0, 255],
            100..=199 => [255, 255, 255, 128],
            _ => [0, 255, 0, 0],
        };
        let path = dir.file("clear.png", &png(300, 300, bands));
        let p = load_image(&path, 96, true).expect("thumbnail");
        assert_eq!((p.w, p.h), (96, 96));
        assert!(near(at(&p, 10, 48), [0, 0, 255, 255]), "{:?}", at(&p, 10, 48));
        assert!(near(at(&p, 48, 48), [128, 128, 128, 128]), "{:?}", at(&p, 48, 48));
        assert!(near(at(&p, 88, 48), [0, 0, 0, 0]), "{:?}", at(&p, 88, 48));
        assert!(p.data.chunks_exact(4).all(|p| p[..3].iter().all(|c| *c <= p[3])));
    }

    #[test]
    fn icons_and_failures() {
        let (_ole, dir) = (Ole::new(), Temp::new("icons"));
        let text = dir.file("note.txt", b"hello");
        assert!(load_image(&text, 32, true).is_none(), "a .txt has no thumbnail");
        for px in [16, 32, 96, 256] {
            let p = load_image(&text, px, false).expect("icon");
            assert!(p.w.max(p.h) == px, "{px}: {}x{}", p.w, p.h);
            assert!(p.data.chunks_exact(4).any(|p| p[3] == 0));
            assert!(p.data.chunks_exact(4).any(|p| p[3] == 255));
        }
        let long = PathBuf::from(format!("\\\\?\\{}", text.display()));
        assert!(load_image(&long, 32, false).is_some());
        assert!(load_image(&dir.0.join("missing.png"), 32, true).is_none());
        assert!(load_image(&dir.0.join("missing.txt"), 32, false).is_none());
        assert!(load_image(Path::new(""), 0, false).is_none());
        assert!(load_image(&dir.file("broken.png", b"not a png"), 32, true).is_none());
    }

    #[test]
    fn alpha_repairs() {
        let fixed = |data: &[u8], alpha| {
            let mut data = data.to_vec();
            fix_alpha(&mut data, alpha);
            data
        };
        assert_eq!(fixed(&[1, 2, 3, 0, 0, 0, 0, 0], true), [1, 2, 3, 255, 0, 0, 0, 255]);
        assert_eq!(fixed(&[0; 8], true), [0; 8]); // really transparent
        assert_eq!(fixed(&[0; 4], false), [0, 0, 0, 255]);
        assert_eq!(fixed(&[255, 255, 0, 128], true), [128, 128, 0, 128]);
        assert_eq!(fixed(&[60, 0, 0, 128, 11, 0, 0, 10], true), [60, 0, 0, 128, 10, 0, 0, 10]);
    }

    #[test]
    fn long_path_prefix_is_removed() {
        let plain = |p: &str| {
            let wide = shell_path(Path::new(p));
            String::from_utf16_lossy(&wide[..wide.len() - 1])
        };
        assert_eq!(plain(r"\\?\C:\a"), r"C:\a");
        assert_eq!(plain(r"\\?\UNC\host\share"), r"\\host\share");
        assert_eq!(plain(r"\\host\share/a"), r"\\host\share\a");
    }

    // ---- drop target

    #[derive(Default)]
    struct Log {
        calls: Vec<String>,
        files: Vec<PathBuf>,
        answer: Option<DropAction>,
    }
    static LOG: Mutex<Option<Log>> = Mutex::new(None);
    /// Hooks are plain functions, so these tests share LOG and take turns.
    static TURN: Mutex<()> = Mutex::new(());

    fn note(name: &str, info: &DropInfo) -> DropAction {
        let mut log = LOG.lock().unwrap();
        let log = log.as_mut().unwrap();
        let keys = [(info.ctrl, 'c'), (info.shift, 's'), (info.alt, 'a'), (info.right_button, 'r')];
        let keys: String = keys.iter().filter(|k| k.0).map(|k| k.1).collect();
        log.calls.push(format!("{name} {},{} {keys}", info.x, info.y).trim_end().to_string());
        log.files = info.files.to_vec();
        log.answer.unwrap_or(if info.shift { DropAction::Move } else { DropAction::Copy })
    }
    const HOOKS: DropHooks = DropHooks {
        over: |i| note("over", i),
        leave: || LOG.lock().unwrap().as_mut().unwrap().calls.push("leave".into()),
        drop: |i| note("drop", i),
    };
    fn start(answer: Option<DropAction>) {
        *LOG.lock().unwrap() = Some(Log { answer, ..Default::default() });
    }
    fn calls() -> Vec<String> {
        std::mem::take(&mut LOG.lock().unwrap().as_mut().unwrap().calls)
    }

    fn effect_of(data: &IDataObject, name: &str) -> Option<u32> {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe {
            let format = RegisterClipboardFormatW(name.as_ptr()) as u16;
            let mut medium = data.GetData(&global_format(format)).ok()?;
            let value = *(GlobalLock(medium.u.hGlobal) as *const u32);
            let _ = GlobalUnlock(medium.u.hGlobal);
            ReleaseStgMedium(&mut medium);
            Some(value)
        }
    }

    const ALL: DROPEFFECT = DROPEFFECT(7);
    const POINT_AT: POINTL = POINTL { x: -20, y: 30 };

    fn enter(t: &IDropTarget, data: &IDataObject, keys: u32, allowed: DROPEFFECT) -> DROPEFFECT {
        let mut effect = allowed;
        unsafe { t.DragEnter(data, MODIFIERKEYS_FLAGS(keys), POINT_AT, &mut effect).unwrap() };
        effect
    }
    fn drop_on(t: &IDropTarget, data: &IDataObject, keys: u32, allowed: DROPEFFECT) -> DROPEFFECT {
        let mut effect = allowed;
        unsafe { t.Drop(data, MODIFIERKEYS_FLAGS(keys), POINT_AT, &mut effect).unwrap() };
        effect
    }

    #[test]
    fn a_drop_reports_safe_effects() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (_ole, dir) = (Ole::new(), Temp::new("drop"));
        let files = vec![dir.file("a.txt", b"a"), dir.file("ü 文.txt", b"b"), dir.0.join("sub")];
        fs::create_dir(&files[2]).unwrap();
        let fresh = || data_object(null_mut(), &files).unwrap();
        let performed = |d: &IDataObject| effect_of(d, "Performed DropEffect");
        let logical = |d: &IDataObject| effect_of(d, "Logical Performed DropEffect");
        let target = Target::create(null_mut(), HOOKS);

        // Copy.
        start(None);
        let data = fresh();
        assert_eq!(enter(&target, &data, 1, ALL), DROPEFFECT_COPY);
        assert_eq!(LOG.lock().unwrap().as_ref().unwrap().files, files);
        let mut effect = ALL;
        unsafe { target.DragOver(MODIFIERKEYS_FLAGS(5), POINT_AT, &mut effect).unwrap() };
        assert_eq!(effect, DROPEFFECT_MOVE);
        assert_eq!(drop_on(&target, &data, KEY_CTRL, ALL), DROPEFFECT_COPY);
        assert_eq!(LOG.lock().unwrap().as_ref().unwrap().files, files);
        assert_eq!(
            calls(),
            ["over -20,30", "over -20,30 s", "over -20,30 c", "drop -20,30 c"]
        );
        assert_eq!((performed(&data), logical(&data)), (Some(1), Some(1)));

        // Move: neither channel may say MOVE.
        let data = fresh();
        enter(&target, &data, KEY_SHIFT, ALL);
        assert_eq!(drop_on(&target, &data, KEY_SHIFT, ALL), DROPEFFECT_NONE);
        assert_eq!((performed(&data), logical(&data)), (Some(0), Some(2)));
        calls();

        // The right button is remembered although it is up at the drop.
        let data = fresh();
        enter(&target, &data, KEY_RIGHT, ALL);
        drop_on(&target, &data, 0, ALL);
        assert_eq!(calls().last().unwrap(), "drop -20,30 r");

        // A source that forbids moving never sees one, whatever the keys.
        let data = fresh();
        assert_eq!(enter(&target, &data, KEY_SHIFT, DROPEFFECT_COPY), DROPEFFECT_COPY);
        assert_eq!(drop_on(&target, &data, KEY_SHIFT, DROPEFFECT_COPY), DROPEFFECT_COPY);
        assert_eq!(calls(), ["over -20,30 c", "over -20,30 c", "drop -20,30 c"]);

        // Even an app that insists on moving is refused before it can act.
        start(Some(DropAction::Move));
        let data = fresh();
        assert_eq!(enter(&target, &data, 0, DROPEFFECT_COPY), DROPEFFECT_NONE);
        assert_eq!(drop_on(&target, &data, 0, DROPEFFECT_COPY), DROPEFFECT_NONE);
        assert_eq!(calls(), ["over -20,30 c", "over -20,30 c", "leave"]);
        assert_eq!(performed(&data), Some(0));

        // Links only, refused by the app, and not files at all.
        start(None);
        let data = fresh();
        assert_eq!(enter(&target, &data, 0, DROPEFFECT_LINK), DROPEFFECT_NONE);
        assert!(calls().is_empty());
        start(Some(DropAction::None));
        assert_eq!(enter(&target, &data, 0, ALL), DROPEFFECT_NONE);
        unsafe { target.DragLeave().unwrap() };
        assert_eq!(calls(), ["over -20,30", "leave"]);
        unsafe {
            let mut effect = ALL;
            target.DragEnter(None, MODIFIERKEYS_FLAGS(0), POINT_AT, &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_NONE);
        }
        assert!(files.iter().all(|f| f.exists()));
    }

    #[test]
    fn registering_and_reference_counts() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let (_ole, dir) = (Ole::new(), Temp::new("unregister"));
        start(None);
        unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(
                0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), null_mut(), null(),
            );
            assert!(register_drop(hwnd, HOOKS));
            assert!(!register_drop(hwnd, HOOKS), "twice");
            unregister_drop(hwnd);
            unregister_drop(hwnd);
            assert!(register_drop(hwnd, HOOKS));
            unregister_drop(hwnd);
            DestroyWindow(hwnd);
        }
        // Reference counts: a clone keeps it alive, the last release frees it.
        let target = Target::create(null_mut(), HOOKS);
        let count = |t: &IDropTarget| unsafe {
            (*(t.as_raw() as *const Target)).count.load(Ordering::Relaxed)
        };
        assert_eq!(count(&target), 1);
        let other: IUnknown = target.cast().unwrap();
        assert_eq!(count(&target), 2);
        assert!(target.cast::<IDataObject>().is_err());
        drop(other);
        let data = data_object(null_mut(), &[dir.file("a", b"")]).unwrap();
        enter(&target, &data, 0, ALL);
        drop_on(&target, &data, 0, ALL);
        assert_eq!(count(&target), 1);
    }

    #[test]
    fn data_objects_cover_several_folders() {
        let (_ole, dir) = (Ole::new(), Temp::new("mixed"));
        let mut files = vec![dir.file("a.txt", b""), dir.file("x/b.txt", b""), dir.file("y/ñ", b"")];
        let data = data_object(null_mut(), &files).unwrap();
        assert_eq!(dropped_files(&data), files); // Path ignores / against \
        files.push(dir.0.join("gone.txt"));
        assert_eq!(dropped_files(&data_object(null_mut(), &files).unwrap()), files[..3]);
        assert!(data_object(null_mut(), &files[3..]).is_none());
        assert!(!windows_menu(null_mut(), &[], 0, 0));
    }

    // ---- menu and shortcuts

    /// The language-independent names of all commands.
    fn verbs(menu: &Menu) -> Vec<String> {
        let mut found = Vec::new();
        unsafe {
            for i in 0..GetMenuItemCount(menu.handle) {
                let id = GetMenuItemID(menu.handle, i);
                if !(FIRST_COMMAND..=LAST_COMMAND).contains(&id) {
                    continue;
                }
                let mut text = [0u16; 200];
                let name = windows::core::PSTR(text.as_mut_ptr() as *mut u8);
                const VERB_W: u32 = 4;
                let id = (id - FIRST_COMMAND) as usize;
                if menu.commands.GetCommandString(id, VERB_W, None, name, 199).is_ok() {
                    let len = text.iter().position(|c| *c == 0).unwrap();
                    found.push(String::from_utf16_lossy(&text[..len]).to_lowercase());
                }
            }
        }
        found
    }

    #[test]
    fn menus_have_the_usual_commands() {
        let (_ole, dir) = (Ole::new(), Temp::new("menu"));
        let one = dir.file("a.txt", b"");
        let two = dir.file("sub/b.txt", b"");
        let sub = dir.0.join("sub");
        for paths in [vec![one.clone()], vec![one.clone(), sub.clone()], vec![sub], vec![one, two]] {
            let menu = Menu::build(null_mut(), &paths, false).expect("menu");
            let verbs = verbs(&menu);
            for verb in ["copy", "delete", "properties"] {
                assert!(verbs.iter().any(|v| v == verb), "{verb} not in {verbs:?} for {paths:?}");
            }
            assert!(!verbs.iter().any(|v| v == "rename"), "{verbs:?}");
            // Submenus such as "Send to" are filled through this message.
            unsafe {
                for i in 0..GetMenuItemCount(menu.handle) {
                    let sub = GetSubMenu(menu.handle, i);
                    if !sub.is_null() {
                        menu_answer(&menu.commands, WM_INITMENUPOPUP, sub as usize, i as isize);
                    }
                }
            }
        }
        assert!(Menu::build(null_mut(), &[PathBuf::from(r"C:\")], true).is_some());
        assert!(Menu::build(null_mut(), &[dir.0.join("gone")], false).is_none());
        assert_eq!(menu_message(WM_INITMENUPOPUP, 0, 0), None);
    }

    #[test]
    fn shortcuts_to_folders() {
        let (_ole, dir) = (Ole::new(), Temp::new("lnk"));
        let folder = dir.0.join("Ordner 文件夹");
        fs::create_dir(&folder).unwrap();
        let text = dir.file("a.txt", b"");
        let shortcut = |name: &str, to: &Path| unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.SetPath(PCWSTR(shell_path(to).as_ptr())).unwrap();
            let path = dir.0.join(name);
            let wide = shell_path(&path);
            link.cast::<IPersistFile>().unwrap().Save(PCWSTR(wide.as_ptr()), true).unwrap();
            path
        };
        assert_eq!(shortcut_folder(&shortcut("ä.LNK", &folder)), Some(folder.clone()));
        assert_eq!(shortcut_folder(&shortcut("file.lnk", &text)), None);
        let stale = shortcut("stale.lnk", &folder);
        fs::remove_dir(&folder).unwrap();
        assert_eq!(shortcut_folder(&stale), None);
        assert_eq!(shortcut_folder(&dir.file("junk.lnk", b"junk")), None);
        assert_eq!(shortcut_folder(&dir.0.join("none.lnk")), None);
        assert_eq!(shortcut_folder(&dir.0), None);
    }
}
