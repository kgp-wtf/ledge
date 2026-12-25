//! Drawing. Cairo paints into a 32-bit premultiplied buffer, which is then
//! handed to the window with its alpha, so whatever is left transparent shows
//! the blurred desktop behind the window. Pango chooses fonts and lays out text.
//!
//! Everything below works in whole pixels: positions come in as DIPs and are
//! multiplied by the scale here, so cairo's own transform stays at one to one.

#[path = "glyphs.rs"]
mod glyphs;

use crate::glass;
use crate::theme::{Color, Palette, BLACK, WHITE};
use cairo::{Antialias, Context, Extend, FillRule, Filter, Format, ImageSurface, LinearGradient, Matrix, Operator, ScaledFont, SurfacePattern};
use pango::prelude::*;
use pangocairo::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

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

/// A picture ready for drawing.
pub struct Bitmap {
    surface: ImageSurface,
    size: (u32, u32),
    /// The last good-quality reduction, so it is only worked out once per size.
    reduced: RefCell<Option<((u32, u32), ImageSurface)>>,
}

impl Bitmap {
    pub fn width(&self) -> u32 {
        self.size.0
    }
    pub fn height(&self) -> u32 {
        self.size.1
    }
}

/// A sheet of glass, good for the frame it was made in.
pub struct Glass(ImageSurface);

/// The painted background, as large as the window.
struct Backdrop {
    surface: ImageSurface,
    drawn: (u32, u32, [Color; 3]),
}

#[derive(PartialEq, Clone, Copy)]
struct ShadowKey {
    w: i32,
    h: i32,
    radius: i32,
    spread: i32,
    color: u32,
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
    dark: bool,
    /// What is behind it, made smaller.
    behind: Vec<u32>,
}

/// A text as it was asked for.
struct Line {
    text: Box<str>,
    font: Font,
    width: u32,
    height: u32,
    align: Align,
    laid: Rc<Laid>,
    used: u32,
}

/// A text ready for drawing. Positions are in pixels from its top left.
struct Laid {
    /// In DIPs, with trailing spaces.
    width: f32,
    runs: Vec<(ScaledFont, Vec<cairo::Glyph>)>,
    /// Places of characters that no font has: x, y, w, h.
    missing: Vec<[f64; 4]>,
}

/// Something to paint into: the window, or a group that is faded as a whole.
struct Layer {
    surface: ImageSurface,
    c: Context,
    /// What has been painted, in pixels: left, top, right, bottom.
    touched: Cell<[f64; 4]>,
}

const NOTHING: [f64; 4] = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];

impl Layer {
    fn new(surface: ImageSurface) -> Option<Layer> {
        let c = Context::new(&surface).ok()?;
        Some(Layer { surface, c, touched: Cell::new(NOTHING) })
    }
}

enum Pushed {
    Clip,
    Fade {
        before: (f32, f32),
        /// Opacity, zoom, and what stays in place, for a group with its own layer.
        layer: Option<(f64, f64, (f64, f64))>,
        hidden: bool,
    },
}

type Cache<K, V> = RefCell<Vec<(u32, K, V)>>;

pub struct Gfx {
    pango: pango::Context,
    fonts: Vec<pango::FontDescription>,
    surface: RefCell<Option<ImageSurface>>,
    size: Cell<(i32, i32)>,
    /// The window and the groups being painted. Empty between frames.
    layers: RefCell<Vec<Layer>>,
    scale: Cell<f32>,
    /// Where drawing is moved to, in DIPs but always whole pixels.
    place: Cell<(f32, f32)>,
    stack: RefCell<Vec<Pushed>>,
    /// Number of enclosing groups that are fully transparent.
    hidden: Cell<u32>,
    frame: Cell<u32>,
    lines: RefCell<HashMap<u64, Line>>,
    room: Cell<usize>,
    backdrop: RefCell<Option<Backdrop>>,
    shadows: Cache<ShadowKey, ImageSurface>,
    folders: Cache<FolderKey, ImageSurface>,
    panes: Cache<PaneKey, ImageSurface>,
    icons: Cache<(char, Font), Option<ImageSurface>>,
}

const LINES: usize = 512;
/// Pango counts in parts of a unit.
const PART: f64 = pango::SCALE as f64;

fn packed(c: Color) -> u32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    b(c.a) << 24 | b(c.r) << 16 | b(c.g) << 8 | b(c.b)
}

fn ink(c: &Context, color: Color) {
    c.set_source_rgba(color.r as f64, color.g as f64, color.b as f64, color.a as f64);
}

/// Adds a rectangle with round corners to the path. Lengths are in pixels.
fn rounded(c: &Context, [x, y, w, h]: [f64; 4], radius: f64) {
    let r = radius.min(w * 0.5).min(h * 0.5);
    if r <= 0.0 {
        return c.rectangle(x, y, w, h);
    }
    let (right, bottom, k) = (x + w, y + h, r * 0.4477);
    c.move_to(x + r, y);
    c.line_to(right - r, y);
    c.curve_to(right - k, y, right, y + k, right, y + r);
    c.line_to(right, bottom - r);
    c.curve_to(right, bottom - k, right - k, bottom, right - r, bottom);
    c.line_to(x + r, bottom);
    c.curve_to(x + k, bottom, x, bottom - k, x, bottom - r);
    c.line_to(x, y + r);
    c.curve_to(x, y + k, x + k, y, x + r, y);
    c.close_path();
}

/// Finds a cached item, marking it as just used.
fn recall<K: PartialEq, V: Clone>(cache: &Cache<K, V>, key: &K, now: u32) -> Option<V> {
    let mut cache = cache.borrow_mut();
    let item = cache.iter_mut().find(|i| i.1 == *key)?;
    item.0 = now;
    Some(item.2.clone())
}

/// Adds an item, dropping the least recently used one when full.
fn keep<K, V>(cache: &Cache<K, V>, key: K, value: V, now: u32, most: usize) {
    let mut cache = cache.borrow_mut();
    if cache.len() >= most {
        if let Some(i) = (0..cache.len()).max_by_key(|&i| now.wrapping_sub(cache[i].0)) {
            cache.swap_remove(i);
        }
    }
    cache.push((now, key, value));
}

/// A new picture, filled in by `paint`, which gets its pixels row after row.
fn picture(w: u32, h: u32, paint: impl FnOnce(&mut [u32])) -> Option<ImageSurface> {
    let mut surface = ImageSurface::create(Format::ARgb32, w as i32, h as i32).ok()?;
    {
        let mut data = surface.data().ok()?;
        // Cairo keeps rows of 32-bit pixels together, aligned as such.
        let (_, pixels, _) = unsafe { data.align_to_mut::<u32>() };
        if pixels.len() != w as usize * h as usize {
            return None;
        }
        paint(pixels);
    }
    Some(surface)
}

/// Hands `f` the pixels painted so far.
fn read<T>(surface: &ImageSurface, f: impl FnOnce(&[u32]) -> T) -> Option<T> {
    let mut out = None;
    let look = |data: &[u8]| {
        let (_, pixels, _) = unsafe { data.align_to::<u32>() };
        out = Some(f(pixels));
    };
    surface.with_data(look).ok()?;
    out
}

impl Gfx {
    pub fn new() -> Option<Gfx> {
        let pango = pangocairo::FontMap::new().create_context();
        pango.set_base_dir(pango::Direction::Ltr);
        // Letters sit between pixels sideways, as wide as they were designed, but
        // their feet and tops are on whole ones. So widths don't depend on the
        // scale, and small text is still sharp.
        pango.set_round_glyph_positions(false);
        let mut options = cairo::FontOptions::new().ok()?;
        options.set_antialias(Antialias::Gray); // coloured edges need an opaque window
        options.set_hint_style(cairo::HintStyle::Slight);
        options.set_hint_metrics(cairo::HintMetrics::Off);
        pangocairo::functions::context_set_font_options(&pango, Some(&options));
        let describe = |font: Font| {
            let mut d = pango::FontDescription::new();
            d.set_family("Inter, Inter Variable, system-ui, sans-serif");
            let bold = matches!(font, Font::Strong | Font::Title);
            d.set_weight(if bold { pango::Weight::Semibold } else { pango::Weight::Normal });
            d.set_absolute_size(font.size() as f64 * PART);
            d
        };
        Some(Gfx {
            pango,
            fonts: FONTS.map(describe).into(),
            surface: RefCell::default(),
            size: Cell::default(),
            layers: RefCell::default(),
            scale: Cell::new(1.0),
            place: Cell::default(),
            stack: RefCell::default(),
            hidden: Cell::new(0),
            frame: Cell::new(1),
            lines: RefCell::default(),
            room: Cell::new(LINES),
            backdrop: RefCell::default(),
            shadows: RefCell::default(),
            folders: RefCell::default(),
            panes: RefCell::default(),
            icons: RefCell::default(),
        })
    }

    fn drawing(&self) -> bool {
        !self.layers.borrow().is_empty()
    }

    /// Size in pixels; `scale` is pixels per DIP. Cheap when unchanged.
    pub fn resize(&self, width_px: i32, height_px: i32, scale: f32) {
        if self.drawing() {
            return;
        }
        let size = (width_px.clamp(1, 16384), height_px.clamp(1, 16384));
        let scale = if scale.is_finite() { scale.clamp(0.25, 16.0) } else { 1.0 };
        if self.scale.replace(scale) != scale {
            // These are in pixels.
            self.lines.borrow_mut().clear();
            self.icons.borrow_mut().clear();
            self.shadows.borrow_mut().clear();
            self.folders.borrow_mut().clear();
            self.panes.borrow_mut().clear();
        }
        if self.size.replace(size) != size {
            *self.surface.borrow_mut() = None;
        }
    }

    /// Starts a frame, fully transparent.
    pub fn begin(&self) {
        if self.drawing() {
            return;
        }
        let (w, h) = self.size.get();
        let mut slot = self.surface.borrow_mut();
        let surface = match slot.take() {
            Some(s) => s,
            None => {
                let Ok(s) = ImageSurface::create(Format::ARgb32, w, h) else { return };
                s
            }
        };
        let Some(layer) = Layer::new(surface) else { return };
        layer.c.set_operator(Operator::Clear);
        let _ = layer.c.paint();
        layer.c.set_operator(Operator::Over);
        self.layers.borrow_mut().push(layer);
        self.place.set((0.0, 0.0));
        self.hidden.set(0);
        let now = self.frame.get().wrapping_add(1);
        self.frame.set(now);
        // Glass that wasn't on screen in the last frame is not kept.
        self.panes.borrow_mut().retain(|p| now.wrapping_sub(p.0) <= 1);
    }

    /// Finishes the frame and hands its size and premultiplied BGRA pixels to `show`.
    pub fn end(&self, show: impl FnOnce(i32, i32, &[u32])) {
        while !self.stack.borrow().is_empty() {
            self.pop();
        }
        let Some(Layer { surface, c, .. }) = self.layers.borrow_mut().pop() else { return };
        drop(c);
        let (w, h) = (surface.width(), surface.height());
        read(&surface, |pixels| show(w, h, pixels));
        *self.surface.borrow_mut() = Some(surface);
    }

    /// Changes when every Bitmap made so far has become unusable: never here.
    pub fn generation(&self) -> u32 {
        1
    }

    fn off(&self) -> bool {
        self.hidden.get() > 0 || !self.drawing()
    }

    /// Paints with `f` in the current layer. `area` is all it can change, in pixels.
    fn paint(&self, [x, y, w, h]: [f64; 4], f: impl FnOnce(&Context)) {
        let layers = self.layers.borrow();
        let Some(layer) = layers.last() else { return };
        let [l, t, r, b] = layer.touched.get();
        layer.touched.set([l.min(x), t.min(y), r.max(x + w), b.max(y + h)]);
        f(&layer.c);
    }

    /// In pixels: x, y, w, h.
    fn px(&self, r: Rect) -> [f64; 4] {
        let (k, (dx, dy)) = (self.scale.get(), self.place.get());
        [(r.x + dx) * k, (r.y + dy) * k, r.w * k, r.h * k].map(f64::from)
    }

    /// The nearest whole pixel. The nudge settles exact halves always the same way.
    fn snap(&self, x: f32, y: f32) -> (f64, f64) {
        let (k, (dx, dy)) = (self.scale.get(), self.place.get());
        let f = |v: f32, d: f32| (((v + d) * k + 0.02).round()) as f64;
        (f(x, dx), f(y, dy))
    }

    /// In pixels, where thin bars become a whole number of them and stay crisp.
    fn crisp(&self, r: Rect) -> [f64; 4] {
        let k = self.scale.get();
        let (x, y) = self.snap(r.x, r.y);
        let mut out = self.px(r);
        if r.w <= 2.0 {
            out[0] = x;
            out[2] = (r.w * k).round().max(1.0) as f64;
        }
        if r.h <= 2.0 {
            out[1] = y;
            out[3] = (r.h * k).round().max(1.0) as f64;
        }
        out
    }

    /// Copies a picture to a whole pixel, one to one.
    fn stamp(&self, s: &ImageSurface, x: f64, y: f64, opacity: f64) {
        self.paint([x, y, s.width() as f64, s.height() as f64], |c| {
            if c.set_source_surface(s, x, y).is_err() {
                return;
            }
            c.source().set_filter(Filter::Nearest);
            if opacity < 1.0 {
                let _ = c.paint_with_alpha(opacity);
            } else {
                let _ = c.paint();
            }
        });
    }

    /// The window's tint and two soft glows, kept while nothing changes.
    /// `glass` is false when what is behind the window can't be blurred.
    pub fn background(&self, size: Rect, p: &Palette, glass: bool) {
        if self.off() || !size.drawable() {
            return;
        }
        let k = self.scale.get();
        let w = ((size.w * k).round() as u32).clamp(1, 16384);
        let h = ((size.h * k).round() as u32).clamp(1, 16384);
        let colors = [if glass { p.window } else { p.window.alpha(1.0) }, p.glow[0], p.glow[1]];
        let mut slot = self.backdrop.borrow_mut();
        if !slot.as_ref().is_some_and(|b| b.drawn == (w, h, colors)) {
            *slot = None; // free the old one first
            let stride = w.next_multiple_of(CELL as u32);
            let painted = picture(stride, h, |pixels| paint_backdrop(pixels, w as usize, h as usize, colors));
            *slot = painted.map(|surface| Backdrop { surface, drawn: (w, h, colors) });
        }
        let Some(back) = slot.as_ref() else { return };
        let (x, y) = self.snap(size.x, size.y);
        let to = [x, y, w as f64, h as f64];
        self.paint(to, |c| {
            if c.set_source_surface(&back.surface, x, y).is_ok() {
                c.rectangle(x, y, w as f64, h as f64);
                let _ = c.fill();
            }
        });
    }

    pub fn fill(&self, r: Rect, radius: f32, c: Color) {
        if self.off() || !r.drawable() || c.a <= 0.001 {
            return;
        }
        let round = radius > 0.0;
        let to = if round { self.px(r) } else { self.crisp(r) };
        let radius = (radius * self.scale.get()) as f64;
        self.paint(to, |x| {
            ink(x, c);
            rounded(x, to, radius);
            let _ = x.fill();
        });
    }

    /// An outline drawn just inside `r`.
    pub fn stroke(&self, r: Rect, radius: f32, c: Color, width: f32) {
        if self.off() || !r.drawable() || c.a <= 0.001 || !(width > 0.0) {
            return;
        }
        let k = self.scale.get();
        let (to, radius, width) = (self.px(r), (radius * k) as f64, (width * k) as f64);
        self.paint(to, |x| {
            ink(x, c);
            let [l, t, w, h] = to;
            // One shape with a hole in it, which is quicker than a line.
            rounded(x, to, radius);
            if w > 2.0 * width && h > 2.0 * width {
                rounded(x, [l + width, t + width, w - 2.0 * width, h - 2.0 * width], (radius - width).max(0.0));
            }
            x.set_fill_rule(FillRule::EvenOdd);
            let _ = x.fill();
            x.set_fill_rule(FillRule::Winding);
        });
    }

    pub fn gradient(&self, r: Rect, radius: f32, a: Color, b: Color, vertical: bool) {
        if self.off() || !r.drawable() {
            return;
        }
        let to = if radius > 0.0 { self.px(r) } else { self.crisp(r) };
        let [x, y, w, h] = to;
        let end = if vertical { (x, y + h) } else { (x + w, y) };
        let paint = linear(&[(0.0, a), (1.0, b)], (x, y), end);
        self.paint(to, |c| {
            if c.set_source(&paint).is_ok() {
                rounded(c, to, (radius * self.scale.get()) as f64);
                let _ = c.fill();
            }
        });
    }

    /// Glass for `pane` to draw at `r`, made of what has been painted there so
    /// far. Call it before `push_fade`: a group that fades can't be read.
    pub fn glass(&self, r: Rect, radius: f32, p: &Palette) -> Option<Glass> {
        if self.off() || !r.drawable() || !self.stack.borrow().is_empty() {
            return None;
        }
        let k = self.scale.get();
        let (w, h) = ((r.w * k).round() as i32, (r.h * k).round() as i32);
        let (x, y) = self.snap(r.x, r.y);
        let (x, y) = (x as i32, y as i32);
        let (aw, ah) = self.size.get();
        let (left, top, right, bottom) = (x.max(0), y.max(0), (x + w).min(aw), (y + h).min(ah));
        if w < 4 || h < 4 || w > 4096 || h > 4096 || left >= right || top >= bottom {
            return None;
        }
        let behind = read(&self.layers.borrow().last()?.surface, |pixels| {
            let (across, down) = ((right - left) as usize, (bottom - top) as usize);
            let line = |y: usize| &pixels[(top as usize + y) * aw as usize + left as usize..][..across];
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
        let key = PaneKey { w: w as u32, h: h as u32, radius: radius.to_bits(), dark: p.dark, behind };
        let now = self.frame.get();
        if let Some(sheet) = recall(&self.panes, &key, now) {
            return Some(Glass(sheet));
        }
        let made = glass::glass(&key.behind, w as usize, h as usize, radius * k, k, p);
        let sheet = picture(key.w, key.h, |pixels| pixels.copy_from_slice(&made))?;
        keep(&self.panes, key, sheet.clone(), now, 8);
        Some(Glass(sheet))
    }

    /// Draws a sheet of glass, or a plain one if there is none.
    pub fn pane(&self, glass: Option<&Glass>, r: Rect, radius: f32, p: &Palette) {
        let Some(Glass(sheet)) = glass else {
            self.fill(r, radius, p.menu);
            return self.stroke(r, radius, p.edge, 1.0);
        };
        if !self.off() {
            let (x, y) = self.snap(r.x, r.y);
            self.stamp(sheet, x, y, 1.0);
        }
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
        let now = self.frame.get();
        let tile = recall(&self.shadows, &key, now).or_else(|| {
            let tile = shadow_tile(key, margin, c)?;
            keep(&self.shadows, key, tile.clone(), now, 16);
            Some(tile)
        });
        let Some(tile) = tile else { return };
        let (x, y) = self.snap(r.x, r.y);
        let (x, y) = (x - margin as f64, y - margin as f64);
        // Cut positions in the picture and in the output.
        let cuts = |tile: i32, full: i32| -> ([i32; 4], [i32; 4]) {
            if full > tile {
                let c = (tile - 1) / 2;
                ([0, c, c + 1, tile], [0, c, full - c, full])
            } else {
                ([0, tile, tile, tile], [0, tile, tile, tile])
            }
        };
        let (tw, th) = (tile.width(), tile.height());
        let (full_w, full_h) = (w + 2 * margin, h + 2 * margin);
        let ((sx, dx), (sy, dy)) = (cuts(tw, full_w), cuts(th, full_h));
        let both = sx[1] < tw && sy[1] < th;
        self.paint([x, y, full_w as f64, full_h as f64], |c| {
            for j in 0..3 {
                for i in 0..3 {
                    if sx[i] == sx[i + 1] || sy[j] == sy[j + 1] || (both && i == 1 && j == 1) {
                        continue;
                    }
                    let (left, top) = (x + dx[i] as f64, y + dy[j] as f64);
                    let (w, h) = ((dx[i + 1] - dx[i]) as f64, (dy[j + 1] - dy[j]) as f64);
                    let (across, down) = ((sx[i + 1] - sx[i]) as f64 / w, (sy[j + 1] - sy[j]) as f64 / h);
                    let from = SurfacePattern::create(&tile);
                    from.set_filter(Filter::Nearest);
                    from.set_matrix(Matrix::new(
                        across,
                        0.0,
                        0.0,
                        down,
                        sx[i] as f64 - left * across,
                        sy[j] as f64 - top * down,
                    ));
                    if c.set_source(&from).is_ok() {
                        c.rectangle(left, top, w, h);
                        let _ = c.fill();
                    }
                }
            }
        });
    }

    /// Text, vertically centred on one line with an ellipsis when it does not
    /// fit. Font::Wrap starts at the top and uses as many lines as fit.
    pub fn text(&self, s: &str, r: Rect, font: Font, c: Color, align: Align) {
        if self.off() || s.is_empty() || !r.drawable() || c.a <= 0.001 {
            return;
        }
        if font.is_icon() {
            return self.icon(s, r, font, c, align);
        }
        let wraps = font == Font::Wrap;
        let laid = if wraps {
            self.line(s, font, Some((r.w, r.h, align)))
        } else {
            // Text that fits shares one layout whatever the width of its box.
            let laid = self.line(s, font, None);
            if laid.width > r.w + 0.01 { self.line(s, font, Some((r.w, 0.0, Align::Left))) } else { laid }
        };
        let (x, y) = if wraps {
            (r.x, r.y)
        } else {
            let x = match align {
                Align::Left => r.x,
                Align::Center => r.x + (r.w - laid.width) * 0.5,
                Align::Right => r.right() - laid.width,
            };
            (x, r.y + (r.h - font.line_height()) * 0.5)
        };
        let k = self.scale.get();
        let first = (font.baseline() * k).round() as f64;
        let (x, y) = ((x + self.place.get().0) * k, self.snap(x, y + font.baseline()).1 - first);
        let x = x as f64;
        let room = (font.size() * k) as f64;
        let high = if wraps { r.h.max(font.line_height()) } else { font.line_height() };
        let area = [x - room, y - room, ((laid.width.max(r.w)) * k) as f64 + 2.0 * room, (high * k) as f64 + 2.0 * room];
        self.paint(area, |t| {
            ink(t, c);
            t.translate(x, y);
            for (font, glyphs) in &laid.runs {
                t.set_scaled_font(font);
                let _ = t.show_glyphs(glyphs);
            }
            for &[x, y, w, h] in &laid.missing {
                t.set_line_width(1.0);
                t.rectangle(x + 1.0, y, w - 2.0, h);
                let _ = t.stroke();
            }
            t.identity_matrix();
        });
    }

    fn icon(&self, s: &str, r: Rect, font: Font, c: Color, align: Align) {
        let Some(code) = s.chars().next() else { return };
        let (k, now) = (self.scale.get(), self.frame.get());
        let line = icon_line(font, k);
        // The middle of the picture is the middle of a line, `half` into a pixel.
        let half = line * 0.5;
        let reach = (font.size() * k * 0.6).ceil() as i32 + 2;
        let key = (code, font);
        let mask = recall(&self.icons, &key, now).unwrap_or_else(|| {
            let make = || {
                let s = ImageSurface::create(Format::A8, 2 * reach + 1, 2 * reach + 1).ok()?;
                let c = Context::new(&s).ok()?;
                glyphs::draw(&c, code, reach as f64 + half, (font.size() * k) as f64, line, font == Font::IconSmall).then_some(s)
            };
            let made = make();
            keep(&self.icons, key, made.clone(), now, 128);
            made
        });
        let Some(mask) = mask else { return };
        let x = match align {
            Align::Left => r.x + font.size() * 0.5,
            Align::Center => r.center().0,
            Align::Right => r.right() - font.size() * 0.5,
        };
        let (dx, dy) = self.place.get();
        let at = |v: f32| ((v * k) as f64 - half - 0.02).round() - reach as f64;
        let (x, y) = (at(x + dx), at(r.center().1 + dy));
        let size = (2 * reach + 1) as f64;
        self.paint([x, y, size, size], |t| {
            ink(t, c);
            let _ = t.mask_surface(&mask, x, y);
        });
    }

    /// Width in DIPs, including trailing spaces.
    pub fn measure(&self, s: &str, font: Font) -> f32 {
        if s.is_empty() {
            0.0
        } else if font.is_icon() {
            font.size()
        } else {
            self.line(s, font, None).width
        }
    }

    /// A cached layout. `fit` is the box to trim or wrap to.
    fn line(&self, s: &str, font: Font, fit: Option<(f32, f32, Align)>) -> Rc<Laid> {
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
                return l.laid.clone();
            }
        }
        let laid = Rc::new(self.lay_out(s, font, fit));
        if lines.len() >= self.room.get() {
            lines.retain(|_, l| now.wrapping_sub(l.used) <= 2);
            self.room.set(LINES.max(lines.len() * 2));
        }
        lines.insert(key, Line { text: s.into(), font, width, height, align, laid: laid.clone(), used: now });
        laid
    }

    fn lay_out(&self, s: &str, font: Font, fit: Option<(f32, f32, Align)>) -> Laid {
        let wraps = font == Font::Wrap && fit.is_some();
        // Nobody can see more than this, and layout time grows with length.
        let mut text: String = s
            .chars()
            .take(4000)
            .map(|c| if c.is_control() && !(wraps && c == '\n') { ' ' } else { c })
            .collect();
        let layout = pango::Layout::new(&self.pango);
        layout.set_font_description(FONTS.iter().position(|f| *f == font).map(|i| &self.fonts[i]));
        layout.set_auto_dir(false);
        layout.set_single_paragraph_mode(!wraps);
        if let Some((width, height, align)) = fit {
            layout.set_width((width as f64 * PART) as i32);
            layout.set_ellipsize(pango::EllipsizeMode::End);
            if wraps {
                let most = ((height + 1.0) / font.line_height()).floor().max(1.0) as i32;
                layout.set_wrap(pango::WrapMode::WordChar);
                // A hyphen would look like a part of the name.
                let plain = pango::AttrList::new();
                plain.insert(pango::AttrInt::new_insert_hyphens(false));
                layout.set_attributes(Some(&plain));
                layout.set_alignment(match align {
                    Align::Left => pango::Alignment::Left,
                    Align::Center => pango::Alignment::Center,
                    Align::Right => pango::Alignment::Right,
                });
                layout.set_height(-most);
                layout.set_text(&text);
                // Pango counts lines from each line break on; cut what is too much.
                if layout.line_count() > most {
                    if let Some(next) = layout.line_readonly(most) {
                        let end = text[..next.start_index() as usize].trim_end().len();
                        text.truncate(end);
                        text.push('\u{2026}');
                        layout.set_height(-1);
                        let spare = most - text.matches('\n').count() as i32;
                        layout.set_height(-spare.max(1));
                    }
                }
            }
        }
        layout.set_text(&text);

        let k = self.scale.get() as f64;
        let mut out = Laid { width: (layout.extents().1.width() as f64 / PART) as f32, runs: vec![], missing: vec![] };
        let mut iter = layout.iter();
        let mut row = 0;
        loop {
            if let Some(run) = iter.run_readonly() {
                let base = ((row as f32 * font.line_height() + font.baseline()) as f64 * k).round();
                let mut x = iter.run_extents().1.x() as f64;
                let mut glyphs = vec![];
                let string = run.glyph_string();
                for g in string.glyph_info() {
                    let (id, place) = (g.glyph(), g.geometry());
                    let left = (x + place.x_offset() as f64) / PART * k;
                    if id & UNKNOWN != 0 {
                        let (w, h) = (place.width() as f64 / PART * k, font.size() as f64 * 0.73 * k);
                        out.missing.push([left, base - h, w, h]);
                    } else if id != EMPTY {
                        glyphs.push(cairo::Glyph::new(id as _, left, base + place.y_offset() as f64 / PART * k));
                    }
                    x += place.width() as f64;
                }
                let font = run.item().analysis().font().downcast::<pangocairo::Font>().ok();
                if let Some(font) = font.and_then(|f| f.scaled_font()).and_then(|f| enlarged(&f, k)) {
                    if !glyphs.is_empty() {
                        out.runs.push((font, glyphs));
                    }
                }
            } else {
                row += 1; // every line ends with an empty run
            }
            if !iter.next_run() {
                break;
            }
        }
        out
    }

    pub fn push_clip(&self, r: Rect, radius: f32) {
        let layers = self.layers.borrow();
        let Some(Layer { c, .. }) = layers.last() else { return };
        let r = Rect::new(r.x, r.y, r.w.max(0.0), r.h.max(0.0));
        let _ = c.save();
        if radius > 0.0 && r.drawable() {
            rounded(c, self.px(r), (radius * self.scale.get()) as f64);
        } else {
            let ((x, y), (right, bottom)) = (self.snap(r.x, r.y), self.snap(r.right(), r.bottom()));
            c.rectangle(x, y, right - x, bottom - y);
        }
        c.clip();
        self.stack.borrow_mut().push(Pushed::Clip);
    }

    pub fn pop_clip(&self) {
        if matches!(self.stack.borrow().last(), Some(Pushed::Clip)) {
            self.pop();
        }
    }

    /// Draws what follows as one group: moved by (dx, dy), zoomed around
    /// `about`, and faded as a whole.
    pub fn push_fade(&self, opacity: f32, dx: f32, dy: f32, zoom: f32, about: (f32, f32)) {
        if !self.drawing() {
            return;
        }
        let before = self.place.get();
        let zoom = if zoom.is_finite() { zoom.clamp(0.001, 100.0) } else { 1.0 };
        let hidden = !(opacity > 0.003);
        let mut layer = None;
        if !hidden && (opacity < 0.997 || zoom != 1.0) && self.hidden.get() == 0 {
            // The memory is only really taken where something is painted.
            let (w, h) = self.size.get();
            let made = ImageSurface::create(Format::ARgb32, w, h).ok().and_then(Layer::new);
            if let Some(made) = made {
                self.layers.borrow_mut().push(made);
                let [x, y, ..] = self.px(Rect::new(about.0 + dx, about.1 + dy, 0.0, 0.0));
                layer = Some((opacity.min(1.0) as f64, zoom as f64, (x, y)));
            }
        }
        // Moving by whole pixels keeps everything in the group as sharp as it was.
        let k = self.scale.get();
        let whole = |v: f32| if v.is_finite() { (v * k).round() / k } else { 0.0 };
        self.place.set((before.0 + whole(dx), before.1 + whole(dy)));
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
        match top {
            Pushed::Clip => {
                if let Some(l) = self.layers.borrow().last() {
                    let _ = l.c.restore();
                }
            }
            Pushed::Fade { before, layer, hidden } => {
                if hidden {
                    self.hidden.set(self.hidden.get().saturating_sub(1));
                }
                self.place.set(before);
                if let Some(how) = layer {
                    let top = self.layers.borrow_mut().pop();
                    if let Some(top) = top {
                        self.merge(top, how);
                    }
                }
            }
        }
    }

    /// Puts a finished group into the layer below.
    fn merge(&self, group: Layer, (opacity, zoom, (ax, ay)): (f64, f64, (f64, f64))) {
        let (w, h) = self.size.get();
        let [l, t, r, b] = group.touched.get();
        let (l, t) = (l.floor().max(0.0), t.floor().max(0.0));
        let (r, b) = (r.ceil().min(w as f64), b.ceil().min(h as f64));
        if l >= r || t >= b {
            return;
        }
        let from = SurfacePattern::create(&group.surface);
        let mut to = [l, t, r - l, b - t];
        if zoom == 1.0 {
            from.set_filter(Filter::Nearest);
        } else {
            from.set_filter(Filter::Bilinear);
            from.set_matrix(Matrix::new(1.0 / zoom, 0.0, 0.0, 1.0 / zoom, ax - ax / zoom, ay - ay / zoom));
            let (x, y) = ((ax + (l - ax) * zoom).floor(), (ay + (t - ay) * zoom).floor());
            to = [x, y, ((r - l) * zoom).ceil() + 1.0, ((b - t) * zoom).ceil() + 1.0];
        }
        self.paint(to, |c| {
            let _ = c.save();
            c.rectangle(to[0], to[1], to[2], to[3]);
            c.clip();
            if c.set_source(&from).is_ok() {
                let _ = c.paint_with_alpha(opacity);
            }
            let _ = c.restore();
        });
    }

    pub fn bitmap(&self, w: u32, h: u32, premultiplied_bgra: &[u8]) -> Option<Bitmap> {
        let bytes = w as usize * h as usize * 4;
        if w == 0 || h == 0 || w > 16384 || h > 16384 || premultiplied_bgra.len() < bytes {
            return None;
        }
        let surface = picture(w, h, |pixels| {
            for (to, from) in pixels.iter_mut().zip(premultiplied_bgra.chunks_exact(4)) {
                *to = u32::from_le_bytes([from[0], from[1], from[2], from[3]]);
            }
        })?;
        Some(Bitmap { surface, size: (w, h), reduced: RefCell::default() })
    }

    /// Stretches the picture over `r`; the caller keeps the proportions.
    pub fn image(&self, b: &Bitmap, r: Rect, radius: f32, opacity: f32) {
        if self.off() || !r.drawable() || !(opacity > 0.003) {
            return;
        }
        let opacity = opacity.min(1.0) as f64;
        let k = self.scale.get();
        let (bw, bh) = (b.size.0 as f32, b.size.1 as f32);
        let want = ((r.w * k).round().clamp(1.0, 16384.0) as u32, (r.h * k).round().clamp(1.0, 16384.0) as u32);
        // Practically the right size already: copy pixels instead of resampling.
        let native = want.0.abs_diff(b.size.0) <= 1 && want.1.abs_diff(b.size.1) <= 1;
        let shrink = (bw / (r.w * k)).max(bh / (r.h * k));
        let reduced = if !native && shrink > 1.2 { reduce(b, want) } else { None };
        let exact = native || reduced.is_some();
        let source = reduced.as_ref().unwrap_or(&b.surface);
        let (sw, sh) = (source.width() as f64, source.height() as f64);
        let mut to = self.px(r);
        if exact {
            let (x, y) = self.snap(r.x, r.y);
            to = [x, y, sw, sh];
            if radius <= 0.0 {
                return self.stamp(source, x, y, opacity);
            }
        }
        let from = SurfacePattern::create(source);
        from.set_extend(Extend::Pad);
        from.set_filter(if exact { Filter::Nearest } else { Filter::Bilinear });
        let (across, down) = (sw / to[2], sh / to[3]);
        from.set_matrix(Matrix::new(across, 0.0, 0.0, down, -to[0] * across, -to[1] * down));
        self.paint(to, |c| {
            if c.set_source(&from).is_err() {
                return;
            }
            rounded(c, to, (radius * k) as f64);
            if opacity >= 1.0 {
                let _ = c.fill();
            } else {
                let _ = c.save();
                c.clip();
                let _ = c.paint_with_alpha(opacity);
                let _ = c.restore();
            }
        });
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
        let (accent, second) = folder_colors(p.dark, accent, accent);
        // Folders at rest come from a cache; only the few that are moving are
        // drawn as shapes.
        if open > 0.004 && open < 0.996 {
            // The flap leans out at the sides and the bottom by a hair.
            let area = [x - 2.0, y - 2.0, wp as f64 + 4.0, hp as f64 + 4.0];
            return self.paint(area, |c| paint_folder(c, (x, y), wp as f64, k, p.dark, accent, second, open));
        }
        let key = FolderKey {
            w: wp as i32,
            h: hp as i32,
            colors: [packed(accent), packed(second)],
            dark: p.dark,
            open: open > 0.5,
        };
        let now = self.frame.get();
        let made = recall(&self.folders, &key, now).or_else(|| {
            let made = ImageSurface::create(Format::ARgb32, wp as i32, hp as i32).ok()?;
            let c = Context::new(&made).ok()?;
            paint_folder(&c, (0.0, 0.0), wp as f64, k, p.dark, accent, second, open.round());
            keep(&self.folders, key, made.clone(), now, 8);
            Some(made)
        });
        if let Some(made) = made {
            self.stamp(&made, x, y, 1.0);
        }
    }
}

/// Bits pango sets in a glyph that no font has, and a glyph with nothing to draw.
const UNKNOWN: u32 = 0x1000_0000;
const EMPTY: u32 = 0x0fff_ffff;

/// The same font, `k` times as large.
fn enlarged(font: &ScaledFont, k: f64) -> Option<ScaledFont> {
    let m = font.font_matrix();
    let m = Matrix::new(m.xx() * k, m.yx() * k, m.xy() * k, m.yy() * k, 0.0, 0.0);
    ScaledFont::new(&font.font_face(), &m, &Matrix::identity(), &font.font_options().ok()?).ok()
}

/// Width of a symbol's lines in pixels.
fn icon_line(font: Font, k: f32) -> f64 {
    let line = if font == Font::IconBig { 1.6 } else { 1.05 };
    // Next to a whole number, a sharp line looks better than an exact one.
    let w = (line * k) as f64;
    let whole = w.round().max(1.0);
    if (w - whole).abs() < 0.2 { whole } else { w.max(1.0) }
}

/// A smaller copy of `b`, averaged properly rather than skipping pixels.
fn reduce(b: &Bitmap, size: (u32, u32)) -> Option<ImageSurface> {
    let mut slot = b.reduced.borrow_mut();
    if let Some((s, made)) = slot.as_ref() {
        if *s == size {
            return Some(made.clone());
        }
    }
    let made = ImageSurface::create(Format::ARgb32, size.0 as i32, size.1 as i32).ok()?;
    let c = Context::new(&made).ok()?;
    let from = SurfacePattern::create(&b.surface);
    // Its edges must not fade into nothing.
    from.set_extend(Extend::Pad);
    from.set_filter(Filter::Good);
    from.set_matrix(Matrix::new(
        b.size.0 as f64 / size.0 as f64,
        0.0,
        0.0,
        b.size.1 as f64 / size.1 as f64,
        0.0,
        0.0,
    ));
    c.set_operator(Operator::Source);
    c.set_source(&from).ok()?;
    c.paint().ok()?;
    *slot = Some((size, made.clone()));
    Some(made)
}

fn linear(stops: &[(f64, Color)], from: (f64, f64), to: (f64, f64)) -> LinearGradient {
    let g = LinearGradient::new(from.0, from.1, to.0, to.1);
    for (at, c) in stops {
        g.add_color_stop_rgba(*at, c.r as f64, c.g as f64, c.b as f64, c.a as f64);
    }
    g
}

// ---------------------------------------------------------------- background

/// The glows are worked out this many pixels apart.
const CELL: usize = 16;

/// Fills w x h pixels with the tint and both glows. Rows are a whole number of
/// cells long.
///
/// The glows are worked out on a coarse grid in floating point and blended
/// between grid points per pixel. A fixed fine-grained dither before rounding
/// to 8 bits hides the steps such a faint, wide gradient would otherwise show.
fn paint_backdrop(pixels: &mut [u32], w: usize, h: usize, colors: [Color; 3]) {
    use std::arch::x86_64::*;
    const NOISE: usize = 64;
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
    let mut above = grid_row(0);
    let mut below = grid_row(1);
    for (y, row) in pixels.chunks_exact_mut(stride).take(h).enumerate() {
        if y > 0 && y % CELL == 0 {
            above = std::mem::replace(&mut below, grid_row(y / CELL + 1));
        }
        let fy = (y % CELL) as f32 / CELL as f32;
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

fn shadow_tile(key: ShadowKey, margin: i32, c: Color) -> Option<ImageSurface> {
    let (w, h) = (key.w + 2 * margin, key.h + 2 * margin);
    let (m, radius, spread) = (margin as f32, key.radius as f32, key.spread as f32);
    let body = Rect::new(m, m, key.w as f32, key.h as f32);
    let cast = body.offset(0.0, shadow_drop(key.spread) as f32);
    let soft = (radius + spread * 0.35).min(cast.w * 0.5).min(cast.h * 0.5);
    picture(w as u32, h as u32, |pixels| {
        for (i, out) in pixels.iter_mut().enumerate() {
            let (px, py) = ((i as i32 % w) as f32 + 0.5, (i as i32 / w) as f32 + 0.5);
            let t = ((distance(px, py, cast, soft) / spread + 0.35) / 1.35).clamp(0.0, 1.0);
            let left = 1.0 - t;
            let outside = (distance(px, py, body, radius) + 0.5).clamp(0.0, 1.0);
            let a = left * left * left * (1.0 + 0.6 * t) * outside * c.a.min(1.0);
            *out = packed(Color { r: c.r * a, g: c.g * a, b: c.b * a, a });
        }
    })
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

/// Adds a closed shape through `points` (x, y, corner radius) with soft corners.
fn soft_shape(c: &Context, points: &[(f64, f64, f64)]) {
    let n = points.len();
    c.new_path();
    for i in 0..n {
        let (x, y, radius) = points[i];
        let toward = |q: (f64, f64, f64)| {
            let (dx, dy) = (q.0 - x, q.1 - y);
            let t = (radius / dx.hypot(dy).max(0.0001)).min(0.5);
            (x + dx * t, y + dy * t)
        };
        let (a, b) = (toward(points[(i + n - 1) % n]), toward(points[(i + 1) % n]));
        // Between a circular arc and a superellipse.
        let pull = |p: (f64, f64)| (p.0 + (x - p.0) * 0.62, p.1 + (y - p.1) * 0.62);
        let (a2, b2) = (pull(a), pull(b));
        c.line_to(a.0, a.1);
        c.curve_to(a2.0, a2.1, b2.0, b2.1, b.0, b.1);
    }
    c.close_path();
}

/// `u` is the folder's width in pixels; `density` is pixels per DIP, for
/// hairlines and for leaving out detail.
#[allow(clippy::too_many_arguments)]
fn paint_folder(c: &Context, (x, y): (f64, f64), u: f64, density: f32, dark: bool, accent: Color, second: Color, open: f32) {
    let open = open as f64;
    // Shapes are in fractions of the width.
    let at = |dx: f64, dy: f64, radius: f64| (x + dx * u, y + dy * u, radius * u);
    let tall = |dy: f64| (x, y + dy * u);
    let small = u < 30.0;
    let hair = f64::max(1.0, u * 0.008).max(density as f64 * 0.75);
    let deep = if dark { 0.10 } else { 0.0 };
    let fill = |paint: LinearGradient| {
        if c.set_source(&paint).is_ok() {
            let _ = c.fill_preserve();
        }
    };
    let _ = c.save();
    c.set_antialias(Antialias::Best);

    // Back, with its tab.
    soft_shape(
        c,
        &[
            at(0.05, 0.03, 0.09),
            at(0.37, 0.03, 0.07),
            at(0.47, 0.125, 0.07),
            at(0.95, 0.125, 0.09),
            at(0.95, 0.74, 0.09),
            at(0.05, 0.74, 0.09),
        ],
    );
    fill(linear(
        &[(0.0, accent.mix(BLACK, deep)), (1.0, second.mix(BLACK, 0.16 + deep))],
        (x + 0.1 * u, y),
        (x + 0.85 * u, y + 0.74 * u),
    ));

    // Sheet of paper between back and flap.
    let rise = 0.205 - 0.045 * open;
    soft_shape(c, &[at(0.13, rise, 0.05), at(0.87, rise, 0.05), at(0.87, 0.70, 0.05), at(0.13, 0.70, 0.05)]);
    fill(linear(&[(0.0, WHITE.alpha(0.92)), (1.0, WHITE.alpha(0.35))], tall(rise), tall(rise + 0.22)));

    // Flap: hinged at the bottom, its top edge comes forward as it opens.
    let lip = 0.31 + 0.085 * open;
    let side = 0.03 - 0.03 * open;
    soft_shape(
        c,
        &[
            at(side, lip, 0.10),
            at(1.0 - side, lip, 0.10),
            at(0.965 - 0.012 * open, 0.835, 0.11),
            at(0.035 + 0.012 * open, 0.835, 0.11),
        ],
    );
    // Frosted: pale where the back shows through it, richer below.
    fill(linear(
        &[
            (0.0, accent.mix(WHITE, 0.58).alpha(0.93)),
            (0.55, accent.mix(WHITE, 0.30).alpha(0.94)),
            (1.0, accent.mix(second, 0.6).mix(WHITE, 0.10).alpha(0.95)),
        ],
        tall(lip),
        tall(0.835),
    ));
    if !small {
        // Light falling across the glass from the top left.
        fill(linear(
            &[(0.0, WHITE.alpha(0.30)), (0.5, WHITE.alpha(0.06)), (0.52, WHITE.alpha(0.0)), (1.0, WHITE.alpha(0.0))],
            (x, y + lip * u),
            (x + 0.9 * u, y + (lip + 0.5) * u),
        ));
        let rim = linear(
            &[(0.0, WHITE.alpha(0.85)), (0.35, WHITE.alpha(0.25)), (1.0, WHITE.alpha(0.08))],
            tall(lip),
            tall(0.835),
        );
        if c.set_source(&rim).is_ok() {
            c.set_line_width(hair);
            let _ = c.stroke_preserve();
        }
    }
    c.new_path();
    let _ = c.restore();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::palette;

    fn frame(g: &Gfx, draw: impl FnOnce()) -> Vec<u32> {
        g.begin();
        draw();
        let mut out = vec![];
        g.end(|w, h, pixels| {
            assert_eq!(pixels.len(), (w * h) as usize);
            out = pixels.to_vec();
        });
        out
    }

    /// The box around everything painted: left, top, right, bottom.
    fn painted(pixels: &[u32], w: usize) -> [usize; 4] {
        let mut out = [usize::MAX, usize::MAX, 0, 0];
        for (i, _) in pixels.iter().enumerate().filter(|(_, &v)| v >> 24 > 40) {
            let (x, y) = (i % w, i / w);
            out = [out[0].min(x), out[1].min(y), out[2].max(x + 1), out[3].max(y + 1)];
        }
        out
    }

    #[test]
    fn text_is_as_wide_as_measured() {
        let g = Gfx::new().unwrap();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let w = (600.0 * scale) as usize;
            g.resize(w as i32, (60.0 * scale) as i32, scale);
            for font in [Font::Body, Font::Strong, Font::Small, Font::Title] {
                let s = "HAMBURGER fonts 0123 H";
                let wide = g.measure(s, font);
                assert!(wide > 80.0 && g.measure("H  ", font) > g.measure("H", font));
                let r = Rect::new(20.0, 10.0, 500.0, 40.0);
                for (align, x) in [(Align::Left, 20.0), (Align::Center, 270.0 - wide * 0.5), (Align::Right, 520.0 - wide)] {
                    let [left, top, right, bottom] = painted(&frame(&g, || g.text(s, r, font, WHITE, align)), w);
                    assert!((left as f32 / scale - x).abs() < 3.5, "{left} {x} at {scale}");
                    assert!((right as f32 / scale - x - wide).abs() < 3.5, "{right} {} at {scale}", x + wide);
                    assert!(((top + bottom) as f32 / scale * 0.5 - 30.0).abs() < 1.6, "{top} {bottom} at {scale}");
                }
            }
        }
    }

    #[test]
    fn long_text_stays_in_its_box() {
        let g = Gfx::new().unwrap();
        g.resize(400, 200, 1.0);
        let r = Rect::new(50.0, 20.0, 133.0, 34.0);
        let long = "Averylongwordwithoutanyspaces in it and then some more words to fill this up.txt";
        for font in [Font::Body, Font::Wrap] {
            for s in [long, "one\ntwo\nthree\nfour", "one\n\n\n\n", &long.replace(' ', "\n")] {
                let [left, top, right, bottom] = painted(&frame(&g, || g.text(s, r, font, WHITE, Align::Center)), 400);
                assert!(left >= 49 && right <= 184 && top >= 19 && bottom <= 57, "{s}: {left} {top} {right} {bottom}");
            }
        }
        // Two lines, and none of what is beyond them.
        let laid = g.line("one\ntwo\nthree\nfour", Font::Wrap, Some((133.0, 34.0, Align::Left)));
        assert!(laid.runs.iter().all(|(_, glyphs)| glyphs.iter().all(|g| g.y() < 34.0)));
    }

    #[test]
    fn odd_text() {
        let g = Gfx::new().unwrap();
        g.resize(300, 60, 1.0);
        let r = Rect::new(0.0, 0.0, 300.0, 60.0);
        for s in ["", " ", "\0\u{1}\r\n\t", "\u{10FFFE}\u{FFFD}", "\u{202E}abc\u{202C}", "שלום", &"x".repeat(100_000), "\u{2028}\u{2029}"] {
            for font in FONTS {
                assert!(g.measure(s, font).is_finite());
                frame(&g, || g.text(s, r, font, WHITE, Align::Right));
                frame(&g, || g.text(s, Rect::new(0.0, 0.0, 0.5, 0.5), font, WHITE, Align::Left));
            }
        }
        // A name written from right to left still starts at the left.
        let [left, ..] = painted(&frame(&g, || g.text("שלום", r, Font::Body, WHITE, Align::Left)), 300);
        assert!(left < 4, "{left}");
    }

    #[test]
    fn groups_fade_as_one() {
        let g = Gfx::new().unwrap();
        g.resize(100, 100, 1.0);
        let r = Rect::new(20.0, 20.0, 40.0, 40.0);
        let p = frame(&g, || {
            g.push_fade(0.5, 10.0, 0.0, 1.0, (0.0, 0.0));
            g.fill(r, 0.0, WHITE);
            g.fill(r, 0.0, WHITE);
            g.pop_fade();
            g.push_fade(0.0, 0.0, 0.0, 1.0, (0.0, 0.0));
            g.fill(Rect::new(0.0, 80.0, 100.0, 20.0), 0.0, WHITE);
            g.push_clip(r, 4.0); // left open: `end` tidies up
        });
        assert_eq!((p[40 * 100 + 25], p[90 * 100 + 50]), (0, 0));
        assert!((127..=128).contains(&(p[40 * 100 + 65] >> 24)), "{:x}", p[40 * 100 + 65]);
        // Half as large, around its own corner.
        let p = frame(&g, || {
            g.push_fade(1.0, 0.0, 0.0, 0.5, (20.0, 20.0));
            g.fill(r, 0.0, WHITE);
        });
        assert_eq!(painted(&p, 100), [20, 20, 40, 40]);
        assert_eq!(frame(&g, || ()).iter().filter(|&&v| v != 0).count(), 0, "starts empty again");
    }

    #[test]
    fn glass_shows_what_is_behind() {
        let g = Gfx::new().unwrap();
        for (scale, dark) in [(1.0, true), (1.5, false)] {
            let w = (900.0 * scale) as usize;
            g.resize(w as i32, (700.0 * scale) as i32, scale);
            let p = palette(dark);
            let stripes = |r: Rect, fade: f32| {
                let mut made = false;
                let pixels = frame(&g, || {
                    g.background(Rect::new(0.0, 0.0, 900.0, 700.0), &p, true);
                    for i in 0..20 {
                        let c = Color::hex([0xff2020, 0x20a040, 0xe0b020, 0x3050d0][i % 4]);
                        g.fill(Rect::new(i as f32 * 45.0, 0.0, 40.0, 700.0), 0.0, c);
                    }
                    let glass = g.glass(r, 13.0, &p);
                    made = glass.is_some();
                    g.push_fade(fade, 0.0, -8.0 * (1.0 - fade), 0.97 + 0.03 * fade, (r.x, r.y));
                    g.pane(glass.as_ref(), r, 13.0, &p);
                });
                (pixels, made)
            };
            let r = Rect::new(300.0, 100.0, 268.0, 420.0);
            let (full, made) = stripes(r, 1.0);
            assert!(made);
            let at = |x: f32, y: f32| full[(y * scale) as usize * w + (x * scale) as usize];
            assert_ne!(at(335.0, 300.0), at(425.0, 300.0), "not one flat colour");
            assert!(stripes(r, 0.4).1, "fading in");
            assert!(stripes(r.offset(400.0, 300.0), 1.0).1, "partly outside the window");
            // Never more colour than alpha.
            assert!(full.iter().all(|v| (0..24).step_by(8).all(|s| v >> s & 255 <= v >> 24)));
        }
    }

    #[test]
    fn pictures_and_caches() {
        let g = Gfx::new().unwrap();
        g.resize(200, 200, 1.0);
        let p = palette(true);
        assert!(g.bitmap(2, 2, &[0; 15]).is_none() && g.bitmap(0, 2, &[0; 16]).is_none());
        let red: Vec<u8> = [0, 0, 255, 255].repeat(300 * 300);
        let b = g.bitmap(300, 300, &red).unwrap();
        for size in [300.0, 100.0, 299.0, 30.5] {
            for radius in [0.0, 6.0] {
                let out = frame(&g, || g.image(&b, Rect::new(10.0, 10.0, size, size), radius, 1.0));
                assert_eq!(out[25 * 200 + 25], 0xffff0000, "{size} {radius}");
                // No soft edge where the picture was made smaller.
                assert_eq!(out[25 * 200 + 10], 0xffff0000, "{size} {radius}");
            }
        }
        for i in 0..3000 {
            frame(&g, || {
                let r = Rect::new(20.0, 20.0, 40.0 + (i % 90) as f32, 60.0);
                g.shadow(r, 6.0, 1.0 + (i % 40) as f32, BLACK);
                g.folder(r, &p, p.accent, 0.0);
                g.text(&format!("text {i}"), r, Font::Body, WHITE, Align::Left);
                g.pane(g.glass(r, 9.0, &p).as_ref(), r, 9.0, &p);
            });
        }
        assert!(g.lines.borrow().len() <= LINES);
        assert!(g.shadows.borrow().len() <= 16 && g.folders.borrow().len() <= 8 && g.panes.borrow().len() <= 8);
    }
}
