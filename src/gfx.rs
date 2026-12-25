//! Drawing. Direct2D's software renderer paints into a 32-bit premultiplied
//! buffer, which is then copied to the window with its alpha, so whatever is
//! left transparent shows the acrylic behind the window.

use crate::glass;
use crate::theme::{Color, Palette, BLACK, WHITE};
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use windows::core::{w, Interface, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{BOOL, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HDC as ComHdc;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
    pub fn inset(&self, d: f32) -> Rect {
        self.inset_xy(d, d)
    }
    /// Never goes below zero size; negative values grow the rectangle.
    pub fn inset_xy(&self, dx: f32, dy: f32) -> Rect {
        let (dx, dy) = (dx.min(self.w * 0.5), dy.min(self.h * 0.5));
        Rect::new(self.x + dx, self.y + dy, self.w - 2.0 * dx, self.h - 2.0 * dy)
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
    fn drawable(&self) -> bool {
        self.w > 0.0 && self.h > 0.0 && (self.x + self.y + self.w + self.h).is_finite()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Font {
    Body,
    Strong,
    Small,
    Title,
    Wrap,
    Icon,
    IconSmall,
    IconBig,
}

const FONTS: [Font; 8] = [
    Font::Body,
    Font::Strong,
    Font::Small,
    Font::Title,
    Font::Wrap,
    Font::Icon,
    Font::IconSmall,
    Font::IconBig,
];

impl Font {
    /// Size in DIPs.
    pub const fn size(self) -> f32 {
        match self {
            Font::Body | Font::Strong => 13.0,
            Font::Small => 11.5,
            Font::Title => 20.0,
            Font::Wrap => 12.5,
            Font::Icon => 15.0,
            Font::IconSmall => 10.0,
            Font::IconBig => 26.0,
        }
    }
    const fn is_icon(self) -> bool {
        matches!(self, Font::Icon | Font::IconSmall | Font::IconBig)
    }
    /// Where text sits in its line, chosen to centre the capitals.
    fn baseline(self) -> f32 {
        self.line_height() * 0.5 + self.size() * 0.365
    }
    /// Height of one line in DIPs.
    pub fn line_height(self) -> f32 {
        if self.is_icon() { self.size() } else { (self.size() * 1.33).round() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// A picture uploaded for drawing.
pub struct Bitmap {
    bitmap: ID2D1Bitmap,
    size: (u32, u32),
    target: u32,
    /// The last good-quality reduction, so it is only worked out once per size.
    reduced: RefCell<Option<((u32, u32), ID2D1Bitmap)>>,
}

impl Bitmap {
    pub fn width(&self) -> u32 {
        self.size.0
    }
    pub fn height(&self) -> u32 {
        self.size.1
    }
}

/// The memory surface everything is painted into.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> Option<Surface> {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h; // top-down
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap as _);
            Some(Surface { dc, bitmap, old, w, h })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap as _);
            DeleteDC(self.dc);
        }
    }
}

/// A sheet of glass, good for the frame it was made in.
pub struct Glass(ID2D1Bitmap);

/// The painted background, slightly larger than the window.
struct Backdrop {
    bitmap: ID2D1Bitmap,
    room: (u32, u32),
    drawn: Option<(u32, u32, [Color; 3])>,
}

/// Everything that belongs to one Direct2D target and dies with it.
struct Target {
    backdrop: RefCell<Option<Backdrop>>,
    id: u32,
    rt: ID2D1DCRenderTarget,
    solid: ID2D1SolidColorBrush,
    gradients: RefCell<Vec<(u32, [u32; 2], ID2D1LinearGradientBrush)>>,
    shadows: RefCell<Vec<(u32, ShadowKey, ShadowTile)>>,
    folders: RefCell<Vec<(u32, FolderKey, ID2D1Bitmap)>>,
    panes: RefCell<Vec<(u32, PaneKey, ID2D1Bitmap)>>,
}


#[derive(PartialEq, Clone, Copy)]
struct ShadowKey {
    w: i32,
    h: i32,
    radius: i32,
    spread: i32,
    color: u32,
}

#[derive(Clone)]
struct ShadowTile {
    bitmap: ID2D1Bitmap,
    /// Size of a corner, or None where that direction is not stretched.
    size: (i32, i32),
    corner: i32,
}

#[derive(PartialEq, Clone, Copy)]
struct FolderKey {
    w: i32,
    h: i32,
    colors: [u32; 2],
    dark: bool,
    open: bool,
}

/// A sheet of glass stays the same while this does.
#[derive(PartialEq)]
struct PaneKey {
    w: u32,
    h: u32,
    radius: u32,
    scale: u32,
    dark: bool,
    /// What is behind it, made smaller.
    behind: Vec<u32>,
}

struct Line {
    text: Box<str>,
    font: Font,
    width: u32,
    height: u32,
    align: Align,
    layout: IDWriteTextLayout,
    size: LineSize,
    used: u32,
}

#[derive(Clone, Copy)]
struct LineSize {
    width: f32,
    baseline: f32,
}

/// Uniform scale, then move.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    s: f32,
    x: f32,
    y: f32,
}

const HERE: Place = Place { s: 1.0, x: 0.0, y: 0.0 };

enum Pushed {
    Clip,
    MaskClip,
    /// A clip that could not be made; popped without a call.
    NoClip,
    Fade { before: Place, layer: bool, hidden: bool },
}

pub struct Gfx {
    factory: ID2D1Factory,
    write: IDWriteFactory,
    formats: Vec<(IDWriteTextFormat, Option<IDWriteInlineObject>)>,
    smoothing: Option<IDWriteRenderingParams>,
    target: RefCell<Target>,
    surface: RefCell<Option<Surface>>,
    scale: Cell<f32>,
    place: Cell<Place>,
    /// The part of the surface being painted, in pixels: x, y, w, h.
    area: Cell<[i32; 4]>,
    stack: RefCell<Vec<Pushed>>,
    /// Number of enclosing groups that are fully transparent.
    hidden: Cell<u32>,
    drawing: Cell<bool>,
    frame: Cell<u32>,
    lines: RefCell<HashMap<u64, Line>>,
    room: Cell<usize>,
}

const LINES: usize = 512;

const PIXELS: D2D1_PIXEL_FORMAT =
    D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };

fn point(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}

fn rect_f(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

fn color_f(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.r, g: c.g, b: c.b, a: c.a }
}

fn rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    let radius = radius.min(r.w * 0.5).min(r.h * 0.5);
    D2D1_ROUNDED_RECT { rect: rect_f(r), radiusX: radius, radiusY: radius }
}

fn packed(c: Color) -> u32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    b(c.a) << 24 | b(c.r) << 16 | b(c.g) << 8 | b(c.b)
}

fn matrix(p: Place) -> Matrix3x2 {
    Matrix3x2 { M11: p.s, M12: 0.0, M21: 0.0, M22: p.s, M31: p.x, M32: p.y }
}

/// Finds a cached item, marking it as just used.
fn recall<K: PartialEq, V: Clone>(cache: &RefCell<Vec<(u32, K, V)>>, key: &K, now: u32) -> Option<V> {
    let mut cache = cache.borrow_mut();
    let item = cache.iter_mut().find(|i| i.1 == *key)?;
    item.0 = now;
    Some(item.2.clone())
}

/// Adds an item, dropping the least recently used one when full.
fn keep<K, V>(cache: &RefCell<Vec<(u32, K, V)>>, key: K, value: V, now: u32, most: usize) {
    let mut cache = cache.borrow_mut();
    if cache.len() >= most {
        if let Some(i) = (0..cache.len()).max_by_key(|&i| now.wrapping_sub(cache[i].0)) {
            cache.swap_remove(i);
        }
    }
    cache.push((now, key, value));
}

fn new_target(factory: &ID2D1Factory, smoothing: &Option<IDWriteRenderingParams>, id: u32) -> Option<Target> {
    unsafe {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: PIXELS,
            ..Default::default()
        };
        let rt = factory.CreateDCRenderTarget(&props).ok()?;
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        if let Some(s) = smoothing {
            rt.SetTextRenderingParams(s);
        }
        let solid = rt.CreateSolidColorBrush(&color_f(WHITE), None).ok()?;
        Some(Target { backdrop: RefCell::new(None),
            id,
            rt,
            solid,
            gradients: RefCell::default(),
            shadows: RefCell::default(),
            folders: RefCell::default(),
            panes: RefCell::default(),
        })
    }
}

fn first_family(write: &IDWriteFactory, names: [PCWSTR; 2]) -> PCWSTR {
    unsafe {
        let mut fonts: Option<IDWriteFontCollection> = None;
        let _ = write.GetSystemFontCollection(&mut fonts, false);
        let (mut index, mut found) = (0, BOOL(0));
        if let Some(fonts) = fonts {
            let _ = fonts.FindFamilyName(names[0], &mut index, &mut found);
        }
        if found.as_bool() { names[0] } else { names[1] }
    }
}

fn new_formats(write: &IDWriteFactory) -> Option<Vec<(IDWriteTextFormat, Option<IDWriteInlineObject>)>> {
    let text = first_family(write, [w!("Segoe UI Variable Text"), w!("Segoe UI")]);
    let icons = first_family(write, [w!("Segoe Fluent Icons"), w!("Segoe MDL2 Assets")]);
    let mut out = Vec::with_capacity(FONTS.len());
    for font in FONTS {
        let bold = matches!(font, Font::Strong | Font::Title);
        unsafe {
            let format = write
                .CreateTextFormat(
                    if font.is_icon() { icons } else { text },
                    None,
                    if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL },
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font.size(),
                    w!(""),
                )
                .ok()?;
            let _ = format.SetWordWrapping(if font == Font::Wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });
            let mut sign = None;
            if !font.is_icon() {
                // The same line box for every script, with capitals centred in it.
                let line = font.line_height();
                let _ = format.SetLineSpacing(
                    DWRITE_LINE_SPACING_METHOD_UNIFORM,
                    line,
                    font.baseline(),
                );
                sign = write.CreateEllipsisTrimmingSign(&format).ok();
            }
            out.push((format, sign));
        }
    }
    Some(out)
}

impl Gfx {
    pub fn new() -> Option<Gfx> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
            let smoothing = write
                .CreateCustomRenderingParams(
                    1.8,
                    0.5,
                    0.0,
                    DWRITE_PIXEL_GEOMETRY_FLAT,
                    DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                )
                .ok();
            let target = new_target(&factory, &smoothing, 1)?;
            Some(Gfx {
                formats: new_formats(&write)?,
                factory,
                write,
                smoothing,
                target: RefCell::new(target),
                surface: RefCell::new(None),
                scale: Cell::new(1.0),
                place: Cell::new(HERE),
                area: Cell::new([0; 4]),
                stack: RefCell::default(),
                hidden: Cell::new(0),
                drawing: Cell::new(false),
                frame: Cell::new(1),
                lines: RefCell::default(),
                room: Cell::new(LINES),
            })
        }
    }

    /// Size in pixels; `scale` is dpi / 96. Cheap when unchanged.
    pub fn resize(&self, width_px: i32, height_px: i32, scale: f32) {
        if self.drawing.get() {
            return;
        }
        let (w, h) = (width_px.clamp(1, 16384), height_px.clamp(1, 16384));
        let scale = if scale.is_finite() { scale.clamp(0.25, 16.0) } else { 1.0 };
        let mut surface = self.surface.borrow_mut();
        if self.scale.get() == scale && surface.as_ref().is_some_and(|s| s.w == w && s.h == h) {
            return;
        }
        self.scale.set(scale);
        *surface = None; // free the old one first
        *surface = Surface::new(w, h);
    }

    /// Starts a frame, fully transparent.
    pub fn begin(&self) {
        self.begin_in(Rect::new(0.0, 0.0, 1.0e6, 1.0e6));
    }

    /// Like `begin`, but only repaints `dirty`, which costs far less when
    /// little has changed. Coordinates stay those of the whole window, and
    /// `end` copies just that part. Everything overlapping it must be drawn.
    pub fn begin_in(&self, dirty: Rect) {
        if self.drawing.get() {
            return;
        }
        let surface = self.surface.borrow();
        let Some(s) = surface.as_ref() else { return };
        let k = self.scale.get();
        let (left, top) = (((dirty.x * k).floor() as i32).max(0), ((dirty.y * k).floor() as i32).max(0));
        let (right, bottom) = (((dirty.right() * k).ceil() as i32).min(s.w), ((dirty.bottom() * k).ceil() as i32).min(s.h));
        if right <= left || bottom <= top {
            return;
        }
        let place = Place { s: 1.0, x: -left as f32 / k, y: -top as f32 / k };
        let t = self.target.borrow();
        unsafe {
            if t.rt.BindDC(ComHdc(s.dc), &RECT { left, top, right, bottom }).is_err() {
                return;
            }
            let dpi = 96.0 * self.scale.get();
            t.rt.SetDpi(dpi, dpi);
            t.rt.BeginDraw();
            t.rt.SetTransform(&matrix(place));
            t.rt.Clear(Some(&color_f(BLACK.alpha(0.0))));
        }
        self.place.set(place);
        self.area.set([left, top, right - left, bottom - top]);
        self.hidden.set(0);
        let now = self.frame.get().wrapping_add(1);
        self.frame.set(now);
        // Glass that wasn't on screen in the last frame is not kept.
        t.panes.borrow_mut().retain(|p| now.wrapping_sub(p.0) <= 1);
        self.drawing.set(true);
    }

    /// Finishes the frame and copies it, alpha included, to `hdc`.
    pub fn end(&self, hdc: HDC) {
        if !self.drawing.get() {
            return;
        }
        while !self.stack.borrow().is_empty() {
            self.pop();
        }
        self.drawing.set(false);
        let result = unsafe { self.target.borrow().rt.EndDraw(None, None) };
        if result.is_err() {
            // The target is lost. Start again; old Bitmaps are skipped from now on.
            let id = self.target.borrow().id.wrapping_add(1);
            if let Some(t) = new_target(&self.factory, &self.smoothing, id) {
                *self.target.borrow_mut() = t;
            }
            return;
        }
        if let Some(s) = self.surface.borrow().as_ref() {
            let [x, y, w, h] = self.area.get();
            unsafe { BitBlt(hdc, x, y, w, h, s.dc, x, y, SRCCOPY) };
        }
    }

    /// Changes when every Bitmap made so far has become unusable and needs
    /// uploading again (practically never with the software renderer).
    pub fn generation(&self) -> u32 {
        self.target.borrow().id
    }

    fn off(&self) -> bool {
        !self.drawing.get() || self.hidden.get() > 0
    }

    /// Pixels per unit under the current transform.
    fn density(&self) -> f32 {
        self.scale.get() * self.place.get().s
    }

    /// The nearest position that falls on a whole pixel. The nudge settles exact
    /// halves the same way in full and partial repaints.
    fn snap(&self, x: f32, y: f32) -> (f32, f32) {
        let (p, k) = (self.place.get(), self.scale.get());
        let f = |v: f32, t: f32| (((v * p.s + t) * k + 0.02).round() / k - t) / p.s;
        (f(x, p.x), f(y, p.y))
    }

    /// Thin bars become a whole number of pixels, so hairlines stay crisp.
    fn crisp(&self, r: Rect) -> Rect {
        let d = self.density();
        let (x, y) = self.snap(r.x, r.y);
        let mut out = r;
        if r.w <= 2.0 {
            out.x = x;
            out.w = (r.w * d).round().max(1.0) / d;
        }
        if r.h <= 2.0 {
            out.y = y;
            out.h = (r.h * d).round().max(1.0) / d;
        }
        out
    }

    /// The window's tint and two soft glows, kept while nothing changes.
    /// `glass` is false when Windows can't blur what is behind the window.
    pub fn background(&self, size: Rect, p: &Palette, glass: bool) {
        if self.off() || !size.drawable() {
            return;
        }
        let k = self.scale.get();
        let w = ((size.w * k).round() as u32).clamp(1, 16384);
        let h = ((size.h * k).round() as u32).clamp(1, 16384);
        let colors = [if glass { p.window } else { p.window.alpha(1.0) }, p.glow[0], p.glow[1]];
        let t = self.target.borrow();
        let mut slot = t.backdrop.borrow_mut();
        if !slot.as_ref().is_some_and(|b| b.room.0 >= w && b.room.1 >= h && b.room.0 <= w + 256 && b.room.1 <= h + 256) {
            // A little spare room, so dragging the window edge rarely reallocates.
            let room = (w.next_multiple_of(128), h.next_multiple_of(128));
            *slot = None;
            *slot = upload(&t.rt, room.0, room.1, std::ptr::null()).map(|bitmap| Backdrop { bitmap, room, drawn: None });
        }
        let Some(back) = slot.as_mut() else { return };
        if back.drawn != Some((w, h, colors)) {
            back.drawn = paint_backdrop(&back.bitmap, w, h, colors).then_some((w, h, colors));
        }
        let to = rect_f(Rect::new(size.x, size.y, w as f32 / k, h as f32 / k));
        let from = rect_f(Rect::new(0.0, 0.0, w as f32, h as f32));
        let mode = D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
        unsafe { t.rt.DrawBitmap(&back.bitmap, Some(&to), 1.0, mode, Some(&from)) };
    }

    pub fn fill(&self, r: Rect, radius: f32, c: Color) {
        if self.off() || !r.drawable() || c.a <= 0.001 {
            return;
        }
        let t = self.target.borrow();
        unsafe {
            t.solid.SetColor(&color_f(c));
            if radius > 0.0 {
                t.rt.FillRoundedRectangle(&rounded(r, radius), &t.solid);
            } else {
                t.rt.FillRectangle(&rect_f(self.crisp(r)), &t.solid);
            }
        }
    }

    /// An outline drawn just inside `r`.
    pub fn stroke(&self, r: Rect, radius: f32, c: Color, width: f32) {
        if self.off() || !r.drawable() || c.a <= 0.001 || !(width > 0.0) {
            return;
        }
        let t = self.target.borrow();
        let inner = r.inset(width * 0.5);
        unsafe {
            t.solid.SetColor(&color_f(c));
            if radius > 0.0 {
                t.rt.DrawRoundedRectangle(&rounded(inner, (radius - width * 0.5).max(0.0)), &t.solid, width, None);
            } else {
                t.rt.DrawRectangle(&rect_f(inner), &t.solid, width, None);
            }
        }
    }

    pub fn gradient(&self, r: Rect, radius: f32, a: Color, b: Color, vertical: bool) {
        if self.off() || !r.drawable() {
            return;
        }
        let t = self.target.borrow();
        let key = [packed(a), packed(b)];
        let now = self.frame.get();
        let brush = recall(&t.gradients, &key, now).or_else(|| {
            let brush = linear(&t.rt, &[(0.0, a), (1.0, b)], (0.0, 0.0), (1.0, 0.0))?;
            keep(&t.gradients, key, brush.clone(), now, 24);
            Some(brush)
        });
        let Some(brush) = brush else { return };
        let end = if vertical { point(r.x, r.bottom()) } else { point(r.right(), r.y) };
        unsafe {
            brush.SetStartPoint(point(r.x, r.y));
            brush.SetEndPoint(end);
            if radius > 0.0 {
                t.rt.FillRoundedRectangle(&rounded(r, radius), &brush);
            } else {
                t.rt.FillRectangle(&rect_f(self.crisp(r)), &brush);
            }
        }
    }

    /// Glass for `pane` to draw at `r`, made of what has been painted there so
    /// far. Call it before `push_fade`: a group that fades can't be read. If
    /// only part of the window is being repainted, all of `r` must be in it.
    pub fn glass(&self, r: Rect, radius: f32, p: &Palette) -> Option<Glass> {
        if self.off() || !r.drawable() || !self.stack.borrow().is_empty() {
            return None;
        }
        let k = self.scale.get();
        let (w, h) = ((r.w * k).round() as i32, (r.h * k).round() as i32);
        // Where it starts in the target, which may be only a part of the window.
        let (x, y) = self.snap(r.x, r.y);
        let place = self.place.get();
        let (x, y) = (((x + place.x) * k).round() as i32, ((y + place.y) * k).round() as i32);
        let [_, _, aw, ah] = self.area.get();
        let (left, top, right, bottom) = (x.max(0), y.max(0), (x + w).min(aw), (y + h).min(ah));
        if w < 4 || h < 4 || w > 4096 || h > 4096 || left >= right || top >= bottom {
            return None;
        }
        let t = self.target.borrow();
        let behind = read(&t.rt, [left, top, right, bottom], |pixels, stride| {
            let (across, down) = ((right - left) as usize, (bottom - top) as usize);
            let line = |y: usize| &pixels[y * stride..][..across];
            if (across, down) == (w as usize, h as usize) {
                return glass::shrink(line, across, down, glass::cell(k));
            }
            // Partly outside the window: the nearest pixels go on.
            let mut whole = Vec::with_capacity((w * h) as usize);
            for j in 0..h {
                let line = line((j + y - top).clamp(0, down as i32 - 1) as usize);
                whole.extend((0..w).map(|i| line[(i + x - left).clamp(0, across as i32 - 1) as usize]));
            }
            glass::shrink(|y| &whole[y * w as usize..], w as usize, h as usize, glass::cell(k))
        })?;
        let key = PaneKey { w: w as u32, h: h as u32, radius: radius.to_bits(), scale: k.to_bits(), dark: p.dark, behind };
        let now = self.frame.get();
        if let Some(bitmap) = recall(&t.panes, &key, now) {
            return Some(Glass(bitmap));
        }
        let pixels = glass::glass(&key.behind, w as usize, h as usize, radius * k, k, p);
        let bitmap = upload(&t.rt, key.w, key.h, pixels.as_ptr() as *const u8)?;
        keep(&t.panes, key, bitmap.clone(), now, 8);
        Some(Glass(bitmap))
    }

    /// Draws a sheet of glass, or a plain one if there is none.
    pub fn pane(&self, glass: Option<&Glass>, r: Rect, radius: f32, p: &Palette) {
        let Some(Glass(bitmap)) = glass else {
            self.fill(r, radius, p.menu);
            return self.stroke(r, radius, p.edge, 1.0);
        };
        if self.off() {
            return;
        }
        let k = self.scale.get();
        let still = self.place.get().s == 1.0;
        let (x, y) = if still { self.snap(r.x, r.y) } else { (r.x, r.y) };
        let to = Rect::new(x, y, (r.w * k).round() / k, (r.h * k).round() / k);
        let mode = if still {
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
        };
        unsafe { self.target.borrow().rt.DrawBitmap(bitmap, Some(&rect_f(to)), 1.0, mode, None) };
    }

    /// A soft shadow around `r`, falling slightly downwards. Nothing is drawn
    /// under `r` itself, so translucent cards stay clean.
    pub fn shadow(&self, r: Rect, radius: f32, spread: f32, c: Color) {
        if self.off() || !r.drawable() || c.a <= 0.001 || !(spread > 0.0) {
            return;
        }
        let k = self.scale.get();
        let px = |v: f32| (v * k).round() as i32;
        let (w, h) = (px(r.w).clamp(1, 16384), px(r.h).clamp(1, 16384));
        let radius = px(radius.min(r.w * 0.5).min(r.h * 0.5)).max(0);
        let spread = px(spread).clamp(1, 256);
        let drop = shadow_drop(spread);
        let margin = spread + drop;
        let corner = margin + radius + spread + 1;
        // Beyond this size only the straight middle part grows.
        let most = 2 * (corner - margin) + 1;
        let key = ShadowKey { w: w.min(most), h: h.min(most), radius, spread, color: packed(c) };
        let t = self.target.borrow();
        let now = self.frame.get();
        let tile = recall(&t.shadows, &key, now).or_else(|| {
            let tile = shadow_tile(&t.rt, key, margin, corner, c)?;
            keep(&t.shadows, key, tile.clone(), now, 16);
            Some(tile)
        });
        let Some(tile) = tile else { return };
        let (x, y) = self.snap(r.x, r.y);
        let (x, y) = (x - margin as f32 / k, y - margin as f32 / k);
        // Cut positions in the bitmap and in the output, in pixels.
        let cuts = |tile: i32, full: i32| -> ([i32; 4], [i32; 4]) {
            if full > tile {
                let c = (tile - 1) / 2;
                ([0, c, c + 1, tile], [0, c, full - c, full])
            } else {
                ([0, tile, tile, tile], [0, tile, tile, tile])
            }
        };
        let (sx, dx) = cuts(tile.size.0, w + 2 * margin);
        let (sy, dy) = cuts(tile.size.1, h + 2 * margin);
        let both = sx[1] < tile.size.0 && sy[1] < tile.size.1 && tile.corner > 0;
        unsafe {
            // Hard edges, so neighbouring pieces neither overlap nor leave gaps.
            t.rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            for j in 0..3 {
                for i in 0..3 {
                    if sx[i] == sx[i + 1] || sy[j] == sy[j + 1] || (both && i == 1 && j == 1) {
                        continue;
                    }
                    let part = |a: [i32; 4], b: [i32; 4], k: f32, x: f32, y: f32| D2D_RECT_F {
                        left: x + a[i] as f32 / k,
                        top: y + b[j] as f32 / k,
                        right: x + a[i + 1] as f32 / k,
                        bottom: y + b[j + 1] as f32 / k,
                    };
                    let mode = if self.place.get().s == 1.0 {
                        D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
                    } else {
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
                    };
                    let (to, from) = (part(dx, dy, k, x, y), part(sx, sy, 1.0, 0.0, 0.0));
                    t.rt.DrawBitmap(&tile.bitmap, Some(&to), 1.0, mode, Some(&from));
                }
            }
            t.rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    /// Text, vertically centred on one line with an ellipsis when it does not
    /// fit. Font::Wrap starts at the top and uses as many lines as fit.
    pub fn text(&self, s: &str, r: Rect, font: Font, c: Color, align: Align) {
        if self.off() || s.is_empty() || !r.drawable() || c.a <= 0.001 {
            return;
        }
        let wraps = font == Font::Wrap;
        let found = if wraps {
            self.line(s, font, Some((r.w, r.h, align)))
        } else {
            // Text that fits shares one layout whatever the width of its box.
            match self.line(s, font, None) {
                Some((_, m)) if m.width > r.w + 0.01 && !font.is_icon() => self.line(s, font, Some((r.w, 0.0, Align::Left))),
                found => found,
            }
        };
        let Some((layout, LineSize { width, baseline })) = found else { return };
        let (x, y) = if wraps {
            (r.x, r.y)
        } else {
            let x = match align {
                Align::Left => r.x,
                Align::Center => r.x + (r.w - width) * 0.5,
                Align::Right => r.right() - width,
            };
            (x, r.y + (r.h - font.line_height()) * 0.5)
        };
        // Text sits on whole pixels anyway; choosing them here keeps a line from
        // moving between a full and a partial repaint.
        let y = self.snap(x, y + baseline).1 - baseline;
        // Emoji and other symbols start at three-byte characters.
        let colorful = !font.is_icon() && s.bytes().any(|b| b >= 0xe2);
        let options = if colorful { D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT } else { D2D1_DRAW_TEXT_OPTIONS_NONE };
        let t = self.target.borrow();
        unsafe {
            t.solid.SetColor(&color_f(c));
            t.rt.DrawTextLayout(point(x, y), &layout, &t.solid, options);
        }
    }

    /// Width in DIPs, including trailing spaces.
    pub fn measure(&self, s: &str, font: Font) -> f32 {
        if s.is_empty() { 0.0 } else { self.line(s, font, None).map_or(0.0, |l| l.1.width) }
    }

    /// A cached layout and its size. `fit` is the box to trim or wrap to.
    fn line(&self, s: &str, font: Font, fit: Option<(f32, f32, Align)>) -> Option<(IDWriteTextLayout, LineSize)> {
        let (width, height, align) = match fit {
            Some((w, h, a)) => (w.to_bits(), h.to_bits(), a),
            None => (u32::MAX, 0, Align::Left),
        };
        let mut hasher = DefaultHasher::new();
        (s, font, width, height, align as u8).hash(&mut hasher);
        let key = hasher.finish();
        let now = self.frame.get();
        let mut lines = self.lines.borrow_mut();
        if let Some(l) = lines.get_mut(&key) {
            if *l.text == *s && l.font == font && l.width == width && l.height == height && l.align == align {
                l.used = now;
                return Some((l.layout.clone(), l.size));
            }
        }
        let (layout, size) = self.lay_out(s, font, fit)?;
        if lines.len() >= self.room.get() {
            lines.retain(|_, l| now.wrapping_sub(l.used) <= 2);
            self.room.set(LINES.max(lines.len() * 2));
        }
        let line = Line { text: s.into(), font, width, height, align, layout: layout.clone(), size, used: now };
        lines.insert(key, line);
        Some((layout, size))
    }

    fn lay_out(&self, s: &str, font: Font, fit: Option<(f32, f32, Align)>) -> Option<(IDWriteTextLayout, LineSize)> {
        let (format, sign) = &self.formats[FONTS.iter().position(|f| *f == font)?];
        let wraps = font == Font::Wrap && fit.is_some();
        // Nobody can see more than this, and layout time grows with length.
        let mut wide: Vec<u16> = s
            .chars()
            .take(4000)
            .map(|c| if c.is_control() && !(wraps && c == '\n') { ' ' } else { c })
            .collect::<String>()
            .encode_utf16()
            .collect();
        unsafe {
            let make = |text: &[u16]| {
                let (w, h) = fit.map_or((1.0e5, 1.0e5), |f| (f.0, 1.0e5));
                self.write.CreateTextLayout(text, format, w, h).ok()
            };
            let mut layout = make(&wide)?;
            if let Some((_, height, align)) = fit {
                if wraps {
                    let most = ((height + 1.0) / font.line_height()).floor().max(1.0) as usize;
                    let mut lines = vec![DWRITE_LINE_METRICS::default(); most + 1];
                    let mut count = 0;
                    // Fails when there are more lines than room, but still counts them.
                    let _ = layout.GetLineMetrics(Some(&mut lines), &mut count);
                    if count as usize > most {
                        // Ask again with enough room, then cut after the last line that fits.
                        lines.resize(count as usize, DWRITE_LINE_METRICS::default());
                        layout.GetLineMetrics(Some(&mut lines), &mut count).ok()?;
                        let mut end: usize = lines[..most].iter().map(|l| l.length as usize).sum();
                        end = end.min(wide.len());
                        for _ in 0..24 {
                            while end > 0 && (wide[end - 1] == 32 || wide[end - 1] == 10 || wide[end - 1] & 0xfc00 == 0xd800) {
                                end -= 1;
                            }
                            wide.truncate(end);
                            wide.push(0x2026);
                            layout = make(&wide)?;
                            let mut count = 0;
                            let _ = layout.GetLineMetrics(None, &mut count);
                            if count as usize <= most || end == 0 {
                                break;
                            }
                            end -= 1;
                        }
                    }
                    let _ = layout.SetTextAlignment(match align {
                        Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                        Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                        Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
                    });
                } else if let Some(sign) = sign {
                    let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
                    let _ = layout.SetTrimming(&trim, sign);
                }
            } else if font == Font::Wrap {
                let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m).ok()?;
            let mut baseline = font.baseline();
            if font.is_icon() {
                let mut only = [DWRITE_LINE_METRICS::default()];
                let _ = layout.GetLineMetrics(Some(&mut only), &mut 0);
                baseline = only[0].baseline;
            }
            Some((layout, LineSize { width: m.widthIncludingTrailingWhitespace, baseline }))
        }
    }

    pub fn push_clip(&self, r: Rect, radius: f32) {
        if !self.drawing.get() {
            return;
        }
        let r = Rect::new(r.x, r.y, r.w.max(0.0), r.h.max(0.0));
        let t = self.target.borrow();
        let pushed = unsafe {
            if radius > 0.0 && r.drawable() {
                match self.factory.CreateRoundedRectangleGeometry(&rounded(r, radius)) {
                    Ok(shape) => {
                        push_layer(&t.rt, rect_f(r), 1.0, shape.cast().ok());
                        Pushed::MaskClip
                    }
                    Err(_) => Pushed::NoClip,
                }
            } else {
                let (x, y) = self.snap(r.x, r.y);
                let (right, bottom) = self.snap(r.right(), r.bottom());
                let edges = D2D_RECT_F { left: x, top: y, right, bottom };
                t.rt.PushAxisAlignedClip(&edges, D2D1_ANTIALIAS_MODE_ALIASED);
                Pushed::Clip
            }
        };
        self.stack.borrow_mut().push(pushed);
    }

    pub fn pop_clip(&self) {
        if matches!(self.stack.borrow().last(), Some(Pushed::Clip | Pushed::MaskClip | Pushed::NoClip)) {
            self.pop();
        }
    }

    /// Draws what follows as one group: moved by (dx, dy), zoomed around
    /// `about`, and faded as a whole.
    pub fn push_fade(&self, opacity: f32, dx: f32, dy: f32, zoom: f32, about: (f32, f32)) {
        if !self.drawing.get() {
            return;
        }
        let before = self.place.get();
        let zoom = if zoom.is_finite() { zoom.max(0.001) } else { 1.0 };
        let own = Place { s: zoom, x: about.0 * (1.0 - zoom) + dx, y: about.1 * (1.0 - zoom) + dy };
        let place = Place {
            s: before.s * own.s,
            x: before.s * own.x + before.x,
            y: before.s * own.y + before.y,
        };
        self.place.set(place);
        let hidden = !(opacity > 0.003);
        let layer = !hidden && opacity < 0.997 && self.hidden.get() == 0;
        let t = self.target.borrow();
        unsafe {
            t.rt.SetTransform(&matrix(place));
            if layer {
                let all = D2D_RECT_F { left: -1.0e6, top: -1.0e6, right: 1.0e6, bottom: 1.0e6 };
                push_layer(&t.rt, all, opacity, None);
            }
        }
        if hidden {
            self.hidden.set(self.hidden.get() + 1);
        }
        self.stack.borrow_mut().push(Pushed::Fade { before, layer, hidden });
    }

    pub fn pop_fade(&self) {
        if matches!(self.stack.borrow().last(), Some(Pushed::Fade { .. })) {
            self.pop();
        }
    }

    fn pop(&self) {
        let Some(top) = self.stack.borrow_mut().pop() else { return };
        let t = self.target.borrow();
        unsafe {
            match top {
                Pushed::Clip => t.rt.PopAxisAlignedClip(),
                Pushed::MaskClip => t.rt.PopLayer(),
                Pushed::NoClip => {}
                Pushed::Fade { before, layer, hidden } => {
                    if layer {
                        t.rt.PopLayer();
                    }
                    if hidden {
                        self.hidden.set(self.hidden.get().saturating_sub(1));
                    }
                    self.place.set(before);
                    t.rt.SetTransform(&matrix(before));
                }
            }
        }
    }

    pub fn bitmap(&self, w: u32, h: u32, premultiplied_bgra: &[u8]) -> Option<Bitmap> {
        if w == 0 || h == 0 || w > 16384 || h > 16384 || premultiplied_bgra.len() < w as usize * h as usize * 4 {
            return None;
        }
        let t = self.target.borrow();
        let bitmap = upload(&t.rt, w, h, premultiplied_bgra.as_ptr())?;
        Some(Bitmap { bitmap, size: (w, h), target: t.id, reduced: RefCell::default() })
    }

    /// Stretches the picture over `r`; the caller keeps the proportions.
    pub fn image(&self, b: &Bitmap, r: Rect, radius: f32, opacity: f32) {
        let t = self.target.borrow();
        if self.off() || !r.drawable() || !(opacity > 0.003) || b.target != t.id {
            return;
        }
        let opacity = opacity.min(1.0);
        let k = self.scale.get();
        let still = self.place.get().s == 1.0;
        let (bw, bh) = (b.size.0 as f32, b.size.1 as f32);
        let want = ((r.w * k).round().clamp(1.0, 16384.0) as u32, (r.h * k).round().clamp(1.0, 16384.0) as u32);
        // Practically the right size already: copy pixels instead of resampling.
        let native = want.0.abs_diff(b.size.0) <= 1 && want.1.abs_diff(b.size.1) <= 1;
        let shrink = (bw / (r.w * k)).max(bh / (r.h * k));
        let reduced = if !native && shrink > 1.2 { reduce(&t.rt, b, want) } else { None };
        let exact = native || reduced.is_some();
        let (bw, bh) = if reduced.is_some() { (want.0 as f32, want.1 as f32) } else { (bw, bh) };
        let source = reduced.as_ref().unwrap_or(&b.bitmap);
        let r = if exact && still {
            let (x, y) = self.snap(r.x, r.y);
            Rect::new(x, y, bw / k, bh / k)
        } else {
            r
        };
        let mode = if exact && still {
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
        };
        unsafe {
            if radius <= 0.0 {
                t.rt.DrawBitmap(source, Some(&rect_f(r)), opacity, mode, None);
                return;
            }
            let fit = Matrix3x2 { M11: r.w / bw, M12: 0.0, M21: 0.0, M22: r.h / bh, M31: r.x, M32: r.y };
            if let Ok(brush) = t.rt.CreateBitmapBrush(source, None, None) {
                brush.SetInterpolationMode(mode);                brush.SetTransform(&fit);
                brush.SetOpacity(opacity);
                t.rt.FillRoundedRectangle(&rounded(r, radius), &brush);
            }
        }
    }

    /// Our own folder: a solid coloured back with a frosted glass flap.
    /// `open` tips the flap forward a little.
    pub fn folder(&self, r: Rect, p: &Palette, accent: Color, open: f32) {
        if self.off() || !r.drawable() {
            return;
        }
        let open = if open.is_finite() { open.clamp(0.0, 1.0) } else { 0.0 };
        // Largest box with the folder's proportions, on whole pixels.
        let k = self.scale.get();
        let w = r.w.min(r.h / FOLDER_SHAPE);
        let (wp, hp) = ((w * k).round().clamp(4.0, 2048.0), (w * FOLDER_SHAPE * k).round().clamp(4.0, 2048.0));
        let (x, y) = self.snap(r.x + (r.w - wp / k) * 0.5, r.y + (r.h - hp / k) * 0.5);
        let to = Rect::new(x, y, wp / k, hp / k);
        let (accent, second) = folder_colors(p.dark, accent, accent);
        let t = self.target.borrow();
        // Folders at rest come from a cache; only the few that are moving are
        // drawn as shapes.
        if open > 0.004 && open < 0.996 {
            paint_folder(&self.factory, &t.rt, to, k, p.dark, accent, second, open);
            return;
        }
        let key = FolderKey {
            w: wp as i32,
            h: hp as i32,
            colors: [packed(accent), packed(second)],
            dark: p.dark,
            open: open > 0.5,
        };
        let now = self.frame.get();
        let bitmap = recall(&t.folders, &key, now).or_else(|| {
            let bitmap = offscreen(&t.rt, (to.w, to.h), (wp as u32, hp as u32), |small| {
                let own = Rect::new(0.0, 0.0, to.w, to.h);
                paint_folder(&self.factory, small, own, k, p.dark, accent, second, open.round())
            })?;
            keep(&t.folders, key, bitmap.clone(), now, 8);
            Some(bitmap)
        });
        if let Some(bitmap) = bitmap {
            let mode = if self.place.get().s == 1.0 {
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
            } else {
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
            };
            unsafe { t.rt.DrawBitmap(&bitmap, Some(&rect_f(to)), 1.0, mode, None) };
        }
    }
}
/// A smaller copy of `b`, averaged properly rather than skipping pixels.
fn reduce(rt: &ID2D1RenderTarget, b: &Bitmap, size: (u32, u32)) -> Option<ID2D1Bitmap> {
    let mut slot = b.reduced.borrow_mut();
    if let Some((s, bitmap)) = slot.as_ref() {
        if *s == size {
            return Some(bitmap.clone());
        }
    }
    let bitmap = offscreen(rt, (size.0 as f32, size.1 as f32), size, |small| {
        let context: ID2D1DeviceContext = small.cast().ok()?;
        let all = rect_f(Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32));
        unsafe {
            context.DrawBitmap(&b.bitmap, Some(&all), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
        }
        Some(())
    })?;
    *slot = Some((size, bitmap.clone()));
    Some(bitmap)
}

/// Paints into a new transparent bitmap of `pixels`, addressed as `size` units.
fn offscreen(
    rt: &ID2D1RenderTarget,
    size: (f32, f32),
    pixels: (u32, u32),
    paint: impl FnOnce(&ID2D1RenderTarget) -> Option<()>,
) -> Option<ID2D1Bitmap> {
    unsafe {
        let size = D2D_SIZE_F { width: size.0, height: size.1 };
        let pixels = D2D_SIZE_U { width: pixels.0, height: pixels.1 };
        let small = rt
            .CreateCompatibleRenderTarget(Some(&size), Some(&pixels), None, D2D1_COMPATIBLE_RENDER_TARGET_OPTIONS_NONE)
            .ok()?;
        small.BeginDraw();
        small.Clear(Some(&color_f(BLACK.alpha(0.0))));
        let painted = paint(&small);
        small.EndDraw(None, None).ok()?;
        painted?;
        small.GetBitmap().ok()
    }
}

fn upload(rt: &ID2D1RenderTarget, w: u32, h: u32, data: *const u8) -> Option<ID2D1Bitmap> {
    let props = D2D1_BITMAP_PROPERTIES { pixelFormat: PIXELS, dpiX: 96.0, dpiY: 96.0 };
    let data = (!data.is_null()).then_some(data as *const c_void);
    unsafe { rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, data, w * 4, &props).ok() }
}

/// Hands `f` the pixels painted so far between left, top, right and bottom, and
/// the length of a row. The window's buffer only gets them at the end of a
/// frame, so they are copied from the target.
fn read<T>(rt: &ID2D1RenderTarget, [left, top, right, bottom]: [i32; 4], f: impl FnOnce(&[u32], usize) -> T) -> Option<T> {
    let size = D2D_SIZE_U { width: (right - left) as u32, height: (bottom - top) as u32 };
    let from = D2D_RECT_U { left: left as u32, top: top as u32, right: right as u32, bottom: bottom as u32 };
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: PIXELS,
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };
    unsafe {
        let context: ID2D1DeviceContext = rt.cast().ok()?;
        let copy = context.CreateBitmap(size, None, 0, &props).ok()?;
        copy.CopyFromRenderTarget(None, rt, Some(&from)).ok()?;
        let map = copy.Map(D2D1_MAP_OPTIONS_READ).ok()?;
        let stride = map.pitch as usize / 4;
        let used = stride * (size.height as usize - 1) + size.width as usize;
        let out = f(std::slice::from_raw_parts(map.bits as *const u32, used), stride);
        let _ = copy.Unmap();
        Some(out)
    }
}

unsafe fn push_layer(rt: &ID2D1RenderTarget, bounds: D2D_RECT_F, opacity: f32, mask: Option<ID2D1Geometry>) {
    let mut layer = D2D1_LAYER_PARAMETERS {
        contentBounds: bounds,
        geometricMask: ManuallyDrop::new(mask),
        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        maskTransform: matrix(HERE),
        opacity,
        opacityBrush: ManuallyDrop::new(None),
        layerOptions: D2D1_LAYER_OPTIONS_NONE,
    };
    rt.PushLayer(&layer, None);
    ManuallyDrop::drop(&mut layer.geometricMask);
}

fn linear(
    rt: &ID2D1RenderTarget,
    stops: &[(f32, Color)],
    from: (f32, f32),
    to: (f32, f32),
) -> Option<ID2D1LinearGradientBrush> {
    let stops: Vec<D2D1_GRADIENT_STOP> =
        stops.iter().map(|s| D2D1_GRADIENT_STOP { position: s.0, color: color_f(s.1) }).collect();
    let line = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
        startPoint: point(from.0, from.1),
        endPoint: point(to.0, to.1),
    };
    unsafe {
        let stops = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
        rt.CreateLinearGradientBrush(&line, None, &stops).ok()
    }
}

// ---------------------------------------------------------------- background

/// Fills the top left w x h pixels with the tint and both glows.
///
/// The glows are worked out on a coarse grid in floating point and blended
/// between grid points per pixel. A fixed fine-grained dither before rounding
/// to 8 bits hides the steps such a faint, wide gradient would otherwise show.
fn paint_backdrop(bitmap: &ID2D1Bitmap, w: u32, h: u32, colors: [Color; 3]) -> bool {
    use std::arch::x86_64::*;
    const CELL: usize = 16;
    const BAND: usize = 32;
    const NOISE: usize = 64;
    let (w, h) = (w as usize, h as usize);
    let (fw, fh) = (w as f32, h as f32);
    let columns = w.div_ceil(CELL) + 1;

    // One premultiplied BGRA grid point, 0..255.
    let sample = |x: f32, y: f32| -> [f32; 4] {
        let mut c = [0.0f32; 4];
        let mut add = |color: Color, a: f32| {
            for (c, v) in c.iter_mut().zip([color.b, color.g, color.r, 1.0]) {
                *c += (v * 255.0 - *c) * a;
            }
        };
        // Smooth round falloff, flat in the middle and at the rim.
        let spot = |cx: f32, cy: f32, rx: f32, ry: f32| {
            let (dx, dy) = ((x - cx * fw) / (rx * fw), (y - cy * fh) / (ry * fh));
            let t = (1.0 - (dx * dx + dy * dy)).max(0.0);
            t * t
        };
        add(colors[0], colors[0].a);
        add(colors[1], colors[1].a * spot(0.08, 0.0, 0.72, 0.95));
        add(colors[2], colors[2].a * spot(1.0, 0.92, 0.70, 0.95));
        c
    };
    let grid_row = |j: usize| -> Vec<[f32; 4]> {
        (0..columns).map(|i| sample((i * CELL) as f32, (j * CELL) as f32)).collect()
    };
    // Interleaved gradient noise: even, without visible structure.
    let noise: Vec<f32> = (0..NOISE * NOISE)
        .map(|i| {
            let (x, y) = ((i % NOISE) as f32, (i / NOISE) as f32);
            (52.982_918 * (0.067_110_56 * x + 0.005_837_15 * y).fract()).fract()
        })
        .collect();

    let stride = w.next_multiple_of(CELL);
    let mut pixels = vec![0u32; stride * BAND];
    let mut above = grid_row(0);
    let mut below = grid_row(1);
    for top in (0..h).step_by(BAND) {
        let rows = BAND.min(h - top);
        for y in top..top + rows {
            if y > 0 && y % CELL == 0 {
                above = std::mem::replace(&mut below, grid_row(y / CELL + 1));
            }
            let fy = (y % CELL) as f32 / CELL as f32;
            let row = &mut pixels[(y - top) * stride..][..stride];
            let dots = &noise[y % NOISE * NOISE..][..NOISE];
            // SSE2 is part of every x86-64 processor. All pointers stay inside
            // the slices above: 4 floats and 4 pixels at a time.
            unsafe {
                let fy = _mm_set1_ps(fy);
                let node = |i: usize| {
                    let a = _mm_loadu_ps(above[i].as_ptr());
                    let b = _mm_loadu_ps(below[i].as_ptr());
                    _mm_add_ps(a, _mm_mul_ps(_mm_sub_ps(b, a), fy))
                };
                let mut left = node(0);
                for (i, cell) in row.chunks_exact_mut(CELL).enumerate() {
                    let right = node(i + 1);
                    let step = _mm_mul_ps(_mm_sub_ps(right, left), _mm_set1_ps(1.0 / CELL as f32));
                    let dots = &dots[i * CELL % NOISE..][..CELL];
                    let mut v = left;
                    for (out, dots) in cell.chunks_exact_mut(4).zip(dots.chunks_exact(4)) {
                        // The same dither in all four channels keeps colour <= alpha.
                        let mut next = |d: f32| {
                            let p = _mm_cvttps_epi32(_mm_add_ps(v, _mm_set1_ps(d)));
                            v = _mm_add_ps(v, step);
                            p
                        };
                        let (p0, p1, p2, p3) = (next(dots[0]), next(dots[1]), next(dots[2]), next(dots[3]));
                        let packed = _mm_packus_epi16(_mm_packs_epi32(p0, p1), _mm_packs_epi32(p2, p3));
                        _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, packed);
                    }
                    left = right;
                }
            }
        }
        let area = D2D_RECT_U { left: 0, top: top as u32, right: w as u32, bottom: (top + rows) as u32 };
        let copied = unsafe { bitmap.CopyFromMemory(Some(&area), pixels.as_ptr() as *const c_void, stride as u32 * 4) };
        if copied.is_err() {
            return false;
        }
    }
    true
}

// -------------------------------------------------------------------- shadow

fn shadow_drop(spread: i32) -> i32 {
    (spread as f32 * 0.28).round() as i32
}

/// Distance from the edge of a rounded rectangle; negative inside.
fn distance(x: f32, y: f32, r: Rect, radius: f32) -> f32 {
    let (cx, cy) = r.center();
    let qx = (x - cx).abs() - r.w * 0.5 + radius;
    let qy = (y - cy).abs() - r.h * 0.5 + radius;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn shadow_tile(rt: &ID2D1RenderTarget, key: ShadowKey, margin: i32, corner: i32, c: Color) -> Option<ShadowTile> {
    let (w, h) = (key.w + 2 * margin, key.h + 2 * margin);
    let (m, radius, spread) = (margin as f32, key.radius as f32, key.spread as f32);
    let body = Rect::new(m, m, key.w as f32, key.h as f32);
    let cast = body.offset(0.0, shadow_drop(key.spread) as f32);
    let soft = (radius + spread * 0.35).min(cast.w * 0.5).min(cast.h * 0.5);
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let t = ((distance(px, py, cast, soft) / spread + 0.35) / 1.35).clamp(0.0, 1.0);
            let left = 1.0 - t;
            let outside = (distance(px, py, body, radius) + 0.5).clamp(0.0, 1.0);
            let a = left * left * left * (1.0 + 0.6 * t) * outside * c.a.min(1.0);
            for v in [c.b, c.g, c.r, 1.0] {
                data.push((v * a * 255.0 + 0.5) as u8);
            }
        }
    }
    let bitmap = upload(rt, w as u32, h as u32, data.as_ptr())?;
    Some(ShadowTile { bitmap, size: (w, h), corner })
}

// -------------------------------------------------------------------- folder

/// Height over width.
const FOLDER_SHAPE: f32 = 0.84;

/// Accents are darkened for legibility on light cards, which looks muddy on a
/// large shape, so folders get some of the life back.
fn folder_colors(dark: bool, accent: Color, accent2: Color) -> (Color, Color) {
    let second = accent.mix(accent2, 0.55);
    if dark {
        return (accent.alpha(1.0), second.alpha(1.0));
    }
    let lively = |c: Color| {
        let grey = c.r * 0.3 + c.g * 0.59 + c.b * 0.11;
        let f = |v: f32| (grey + (v - grey) * 1.3).clamp(0.0, 1.0);
        Color { r: f(c.r), g: f(c.g), b: f(c.b), a: 1.0 }.mix(WHITE, 0.14)
    };
    (lively(accent), lively(second))
}

/// A closed shape through `points` (x, y, corner radius) with soft corners.
fn soft_shape(factory: &ID2D1Factory, points: &[(f32, f32, f32)]) -> Option<ID2D1PathGeometry> {
    unsafe {
        let shape = factory.CreatePathGeometry().ok()?;
        let sink = shape.Open().ok()?;
        let n = points.len();
        for i in 0..n {
            let (x, y, radius) = points[i];
            let toward = |q: (f32, f32, f32)| {
                let (dx, dy) = (q.0 - x, q.1 - y);
                let len = dx.hypot(dy).max(0.0001);
                let t = (radius / len).min(0.5);
                point(x + dx * t, y + dy * t)
            };
            let (a, b) = (toward(points[(i + n - 1) % n]), toward(points[(i + 1) % n]));
            if i == 0 {
                sink.BeginFigure(a, D2D1_FIGURE_BEGIN_FILLED);
            } else {
                sink.AddLine(a);
            }
            // Between a circular arc and a superellipse.
            let pull = |p: D2D_POINT_2F| point(p.x + (x - p.x) * 0.62, p.y + (y - p.y) * 0.62);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: pull(a), point2: pull(b), point3: b });
        }
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close().ok()?;
        Some(shape)
    }
}

/// `density` is pixels per unit, for hairlines and for leaving out detail.
#[allow(clippy::too_many_arguments)]
fn paint_folder(
    factory: &ID2D1Factory,
    rt: &ID2D1RenderTarget,
    r: Rect,
    density: f32,
    dark: bool,
    accent: Color,
    second: Color,
    open: f32,
) -> Option<()> {
    let u = r.w; // shapes are in fractions of the width
    let at = |x: f32, y: f32, radius: f32| (r.x + x * u, r.y + y * u, radius * u);
    let tall = |y: f32| (r.x, r.y + y * u);
    let small = u * density < 30.0;
    let hair = (1.0 / density).max(u * 0.008);
    let deep = if dark { 0.10 } else { 0.0 };

    // Back, with its tab.
    let back = soft_shape(
        factory,
        &[
            at(0.05, 0.03, 0.09),
            at(0.37, 0.03, 0.07),
            at(0.47, 0.125, 0.07),
            at(0.95, 0.125, 0.09),
            at(0.95, 0.74, 0.09),
            at(0.05, 0.74, 0.09),
        ],
    )?;
    let back_brush = linear(
        rt,
        &[(0.0, accent.mix(BLACK, deep)), (1.0, second.mix(BLACK, 0.16 + deep))],
        (r.x + 0.1 * u, r.y),
        (r.x + 0.85 * u, r.y + 0.74 * u),
    )?;

    // Sheet of paper between back and flap.
    let rise = 0.205 - 0.045 * open;
    let sheet = soft_shape(
        factory,
        &[at(0.13, rise, 0.05), at(0.87, rise, 0.05), at(0.87, 0.70, 0.05), at(0.13, 0.70, 0.05)],
    )?;
    let sheet_brush =
        linear(rt, &[(0.0, WHITE.alpha(0.92)), (1.0, WHITE.alpha(0.35))], tall(rise), tall(rise + 0.22))?;

    // Flap: hinged at the bottom, its top edge comes forward as it opens.
    let lip = 0.31 + 0.085 * open;
    let side = 0.03 - 0.03 * open;
    let flap = soft_shape(
        factory,
        &[
            at(side, lip, 0.10),
            at(1.0 - side, lip, 0.10),
            at(0.965 - 0.012 * open, 0.835, 0.11),
            at(0.035 + 0.012 * open, 0.835, 0.11),
        ],
    )?;
    // Frosted: pale where the back shows through it, richer below.
    let flap_brush = linear(
        rt,
        &[
            (0.0, accent.mix(WHITE, 0.58).alpha(0.93)),
            (0.55, accent.mix(WHITE, 0.30).alpha(0.94)),
            (1.0, accent.mix(second, 0.6).mix(WHITE, 0.10).alpha(0.95)),
        ],
        tall(lip),
        tall(0.835),
    )?;
    let rim = linear(
        rt,
        &[(0.0, WHITE.alpha(0.85)), (0.35, WHITE.alpha(0.25)), (1.0, WHITE.alpha(0.08))],
        tall(lip),
        tall(0.835),
    )?;
    unsafe {
        rt.FillGeometry(&back, &back_brush, None);
        rt.FillGeometry(&sheet, &sheet_brush, None);
        rt.FillGeometry(&flap, &flap_brush, None);
        if !small {
            // Light falling across the glass from the top left.
            let sheen = linear(
                rt,
                &[(0.0, WHITE.alpha(0.30)), (0.5, WHITE.alpha(0.06)), (0.52, WHITE.alpha(0.0)), (1.0, WHITE.alpha(0.0))],
                (r.x, r.y + lip * u),
                (r.x + 0.9 * u, r.y + (lip + 0.5) * u),
            )?;
            rt.FillGeometry(&flap, &sheen, None);
            rt.DrawGeometry(&flap, &rim, hair, None);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::palette;
    use std::time::Instant;
    use windows_sys::Win32::Graphics::Gdi::{GdiFlush, GetObjectW, DIBSECTION};

    /// A sheet of glass over stripes, and whether it was really glass.
    fn stripes(g: &Gfx, p: &Palette, r: Rect, fade: f32, part: Rect) -> (Vec<u32>, bool) {
        g.begin_in(part);
        g.fill(Rect::new(0.0, 0.0, 900.0, 700.0), 0.0, p.window);
        for i in 0..20 {
            let c = Color::hex([0xff2020, 0x20a040, 0xe0b020, 0x3050d0][i % 4]);
            g.fill(Rect::new(i as f32 * 45.0, 0.0, 40.0, 700.0), 0.0, c);
        }
        let glass = g.glass(r, 13.0, p);
        g.push_fade(fade, 0.0, -8.0 * (1.0 - fade), 0.97 + 0.03 * fade, (r.x, r.y));
        g.pane(glass.as_ref(), r, 13.0, p);
        g.end(null_mut());
        let s = g.surface.borrow();
        let s = s.as_ref().unwrap();
        unsafe {
            GdiFlush();
            let mut dib: DIBSECTION = std::mem::zeroed();
            GetObjectW(s.bitmap as _, size_of::<DIBSECTION>() as i32, &mut dib as *mut _ as _);
            (std::slice::from_raw_parts(dib.dsBm.bmBits as *const u32, (s.w * s.h) as usize).to_vec(), glass.is_some())
        }
    }

    #[test]
    fn glass_shows_what_is_behind() {
        let g = Gfx::new().unwrap();
        let all = Rect::new(0.0, 0.0, 900.0, 700.0);
        for (scale, dark) in [(1.0, true), (1.5, false)] {
            g.resize((900.0 * scale) as i32, (700.0 * scale) as i32, scale);
            let p = palette(dark);
            let r = Rect::new(300.0, 100.0, 268.0, 420.0);
            let (full, made) = stripes(&g, &p, r, 1.0, all);
            assert!(made);
            let at = |b: &[u32], x: f32, y: f32| b[(y * scale) as usize * (900.0 * scale) as usize + (x * scale) as usize];
            assert_ne!(at(&full, 335.0, 300.0), at(&full, 425.0, 300.0), "not one flat colour");
            // The same when only that part of the window is painted.
            let (part, made) = stripes(&g, &p, r, 1.0, Rect::new(280.0, 80.0, 320.0, 470.0));
            assert!(made);
            for (x, y) in [(301.0, 300.0), (335.0, 300.0), (425.0, 101.0), (560.0, 510.0)] {
                assert_eq!(at(&full, x, y), at(&part, x, y), "{x} {y}");
            }
            assert!(stripes(&g, &p, r, 0.4, all).1, "fading in");
            assert!(stripes(&g, &p, r.offset(400.0, 300.0), 1.0, all).1, "partly outside the window");
        }
    }

    /// cargo test --release glass_speed -- --ignored --nocapture
    #[test]
    #[ignore]
    fn glass_speed() {
        let g = Gfx::new().unwrap();
        let p = palette(true);
        for (scale, r) in [
            (1.0, Rect::new(300.0, 100.0, 268.0, 420.0)),
            (1.5, Rect::new(300.0, 100.0, 268.0, 420.0)),
            (1.0, Rect::new(200.0, 500.0, 420.0, 42.0)),
            (1.5, Rect::new(200.0, 500.0, 420.0, 42.0)),
        ] {
            g.resize((900.0 * scale) as i32, (700.0 * scale) as i32, scale);
            for (name, moving) in [("new backdrop", 1), ("same backdrop", 0)] {
                let mut times = vec![];
                for i in 0..200 {
                    g.begin();
                    for j in 0..20 {
                        let c = Color::hex(0x305090 + moving * i * 0x010307 + j * 0x101010);
                        g.fill(Rect::new(j as f32 * 45.0, 0.0, 40.0, 700.0), 0.0, c);
                    }
                    // Painting is queued; don't count the backdrop's own time.
                    unsafe { _ = g.target.borrow().rt.Flush(None, None) };
                    let start = Instant::now();
                    let glass = g.glass(r, 13.0, &p);
                    let made = start.elapsed();
                    g.pane(glass.as_ref(), r, 13.0, &p);
                    unsafe { _ = g.target.borrow().rt.Flush(None, None) };
                    times.push((start.elapsed(), made));
                    assert!(glass.is_some());
                    g.end(null_mut());
                }
                times.sort();
                let ((all, made), slow) = (times[100], times[190].0);
                println!("{}x{} at {scale}, {name}: {made:?} to make, {all:?} with drawing, 95%: {slow:?}", r.w, r.h);
            }
        }
        for scale in [1.0, 1.5] {
            let (w, h) = ((268.0 * scale) as usize, (420.0 * scale) as usize);
            let row: Vec<u32> = (0..w as u32).map(|x| 0xff000000 | x * 0x1357).collect();
            let start = Instant::now();
            let small = (0..100).map(|_| glass::shrink(|_| &row, w, h, glass::cell(scale))).last().unwrap();
            let shrunk = start.elapsed() / 100;
            let start = Instant::now();
            let n = (0..100).map(|_| glass::glass(&small, w, h, 13.0 * scale, scale, &p).len()).sum::<usize>();
            println!("at {scale}: shrink {shrunk:?}, glass {:?} ({n})", start.elapsed() / 100);
        }
    }
}
