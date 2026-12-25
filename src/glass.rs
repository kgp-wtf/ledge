//! The glass of menus and other things that float: what lies behind shows
//! through blurred, and bends at the edge, where light catches it.
//!
//! A small processor version of rust-glass by Mohammad Amara
//! (github.com/MasterKPG/rust-glass), MIT license, see licenses/rust-glass.txt.
//!
//! Pixels are premultiplied BGRA, as in the window's own buffer.

use crate::theme::{Color, Palette};
use std::arch::x86_64::*;

/// B, G, R and alpha, 0..1.
type Px = __m128;

/// Width of the curved edge, in DIPs.
const BEVEL: f32 = 14.0;
/// How far the edge bends what is behind it, in bevels.
const BEND: f32 = 1.7;
/// How much livelier colours get.
const LIVELY: f32 = 1.5;
/// Text stays at least this far from the edge, in DIPs. Closer to it the glass is clearer.
const TEXT: f32 = 6.0;
/// Most shade the light glass lets through, and most light the dark one does,
/// so that text on it stays readable. A test below checks both.
const MOST: [f32; 2] = [0.155, 0.045];

/// Pixels per side of a cell: the blur works on a picture this much smaller.
pub fn cell(scale: f32) -> usize {
    ((4.0 * scale).round() as usize).clamp(2, 16)
}

/// The average of each cell of a picture. `row(y)` gives its `w` pixels.
pub fn shrink<'a>(row: impl Fn(usize) -> &'a [u32], w: usize, h: usize, cell: usize) -> Vec<u32> {
    let columns = w.div_ceil(cell);
    let mut out = Vec::with_capacity(columns * h.div_ceil(cell));
    // SSE2 is part of every x86-64 processor.
    unsafe {
        let zero = _mm_setzero_si128();
        let mut sums = vec![zero; columns];
        for top in (0..h).step_by(cell) {
            let rows = cell.min(h - top);
            sums.fill(zero);
            for y in top..top + rows {
                for (sum, part) in sums.iter_mut().zip(row(y)[..w].chunks(cell)) {
                    // Two pixels at a time, in 16 bits: enough for 16 x 16 of them.
                    let mut pairs = part.chunks_exact(2);
                    for pair in &mut pairs {
                        let two = _mm_loadl_epi64(pair.as_ptr() as *const __m128i);
                        *sum = _mm_add_epi16(*sum, _mm_unpacklo_epi8(two, zero));
                    }
                    if let [last] = pairs.remainder() {
                        *sum = _mm_add_epi16(*sum, _mm_unpacklo_epi8(_mm_cvtsi32_si128(*last as i32), zero));
                    }
                }
            }
            for (i, sum) in sums.iter().enumerate() {
                let count = rows * cell.min(w - i * cell);
                let sum = _mm_add_epi32(_mm_unpacklo_epi16(*sum, zero), _mm_unpackhi_epi16(*sum, zero));
                let mean = _mm_mul_ps(_mm_cvtepi32_ps(sum), _mm_set1_ps(1.0 / count as f32));
                let mean = _mm_cvtps_epi32(mean);
                out.push(_mm_cvtsi128_si32(_mm_packus_epi16(_mm_packs_epi32(mean, mean), mean)) as u32);
            }
        }
    }
    out
}

/// A sheet of glass of `w` x `h` pixels over what `shrink` made of its backdrop.
pub fn glass(behind: &[u32], w: usize, h: usize, radius: f32, scale: f32, p: &Palette) -> Vec<u32> {
    let cell = cell(scale);
    let (columns, rows) = (w.div_ceil(cell), h.div_ceil(cell));
    let mut out = vec![0u32; w * h];
    if w == 0 || h == 0 || behind.len() != columns * rows {
        return out;
    }
    let (fw, fh) = (w as f32, h as f32);
    let short = fw.min(fh);
    let radius = radius.clamp(0.0, short * 0.5);
    let bevel = (BEVEL * scale).min(short * 0.3);
    let edge = Edge::new(bevel, scale, p.dark);
    let per_cell = 1.0 / cell as f32;
    // Opaque: the picture has the backdrop in it, and a sharp one must not show below.
    let solid = 255.0;
    // Beyond this the edge is straight, and further inside it is flat.
    let corner = (bevel.max(radius).ceil() as usize).min(w.min(h) / 2);
    unsafe {
        let tint = Tint::new(p);
        // Blurred down, then across; each pass also swaps rows and columns.
        let clear = blur(&blur(&tint.clear(behind), columns, rows), rows, columns);
        let flat = Sheet { cells: clear.iter().map(|&c| tint.over(c, 0.0)).collect(), columns, rows, per_cell };
        let rim = Sheet { cells: clear.iter().map(|&c| tint.over(c, 1.0)).collect(), columns, rows, per_cell };

        // Red bends a little more than blue.
        let split = |from: &Sheet, x: f32, y: f32, nx: f32, ny: f32| {
            let see = |much: f32| from.look(x - nx * much, y - ny * much);
            split(see(0.86), see(1.0), see(1.14))
        };
        let bent = |e: &Bend, x: f32, y: f32, nx: f32, ny: f32| {
            let (dx, dy) = (nx * e.shift, ny * e.shift);
            let mut c = split(&flat, x, y, dx, dy);
            if e.clear > 0.0 {
                c = mix(c, split(&rim, x, y, dx, dy), e.clear);
            }
            e.lit(c, light(nx, ny))
        };

        let across: Vec<(usize, Px)> = (0..w).map(|x| flat.column(x as f32 + 0.5)).collect();
        // For the left and right edge: where each colour comes from, by depth.
        let side = |nx: f32| -> Vec<_> {
            let one = |i: usize| {
                let (x, e) = (i as f32 + 0.5, edge.at(i as f32 + 0.5));
                let x = if nx < 0.0 { x } else { fw - x };
                (e, [0.86, 1.0, 1.14].map(|much| flat.column(x - nx * e.shift * much)))
            };
            (0..corner).map(one).collect()
        };
        let sides = [side(-1.0), side(1.0)];
        let lights = [light(-1.0, 0.0), light(1.0, 0.0)];

        let none = _mm_setzero_ps();
        let (mut line, mut rim_line) = (vec![none; columns + 1], vec![none; columns + 1]);
        for (y, row) in out.chunks_exact_mut(w).enumerate() {
            // Less than one step of colour, against bands.
            let dots = BAYER[y % 4].map(|d| _mm_set1_ps((d + 0.5) / 16.0));
            let fy = y as f32 + 0.5;
            let depth = fy.min(fh - fy);
            if y < corner || y >= h - corner {
                let ny = if fy < fh * 0.5 { -1.0 } else { 1.0 };
                for x in (0..corner).chain(w - corner..w) {
                    let fx = x as f32 + 0.5;
                    let (far, nx, ny) = outline(fx, fy, fw, fh, radius);
                    if far < 0.5 {
                        let c = bent(&edge.at((-far).max(0.0)), fx, fy, nx, ny);
                        let cover = _mm_set1_ps(solid * (0.5 - far).min(1.0));
                        row[x] = pack([_mm_add_ps(_mm_mul_ps(c, cover), dots[x % 4]); 4])[0];
                    }
                }
                let e = edge.at(depth);
                for (i, c) in line[..columns].iter_mut().enumerate() {
                    *c = _mm_mul_ps(bent(&e, (i as f32 + 0.5) * cell as f32, fy, 0.0, ny), _mm_set1_ps(solid));
                }
            } else {
                flat.line(fy, &mut line);
                rim.line(fy, &mut rim_line);
                for (n, side) in sides.iter().enumerate() {
                    for (i, (e, [b, g, r])) in side.iter().enumerate() {
                        let x = if n == 0 { i } else { w - 1 - i };
                        let mut c = split_line(&line, b, g, r);
                        if e.clear > 0.0 {
                            c = mix(c, split_line(&rim_line, b, g, r), e.clear);
                        }
                        let c = _mm_mul_ps(e.lit(c, lights[n]), _mm_set1_ps(solid));
                        row[x] = pack([_mm_add_ps(c, dots[x % 4]); 4])[0];
                    }
                }
                for c in &mut line {
                    *c = _mm_mul_ps(*c, _mm_set1_ps(solid));
                }
            }
            line[columns] = line[columns - 1];
            let middle = corner..w - corner;
            for (out, at) in row[middle.clone()].chunks_mut(4).zip(across[middle].chunks(4)) {
                let mut four = [none; 4];
                for (n, at) in at.iter().enumerate() {
                    four[n] = _mm_add_ps(between(&line, *at), dots[(corner + n) % 4]);
                }
                out.copy_from_slice(&pack(four)[..out.len()]);
            }
        }
    }
    out
}

const BAYER: [[f32; 4]; 4] =
    [[0.0, 8.0, 2.0, 10.0], [12.0, 4.0, 14.0, 6.0], [3.0, 11.0, 1.0, 9.0], [15.0, 7.0, 13.0, 5.0]];

/// Distance to the outline, negative inside, and the direction out.
#[inline(always)]
fn outline(x: f32, y: f32, w: f32, h: f32, radius: f32) -> (f32, f32, f32) {
    let (dx, dy) = (x - w * 0.5, y - h * 0.5);
    let (qx, qy) = (dx.abs() - w * 0.5 + radius, dy.abs() - h * 0.5 + radius);
    if qx > 0.0 && qy > 0.0 {
        let l = (qx * qx + qy * qy).sqrt().max(0.0001);
        (l - radius, (qx / l).copysign(dx), (qy / l).copysign(dy))
    } else if qx > qy {
        (qx - radius, 1f32.copysign(dx), 0.0)
    } else {
        (qy - radius, 0.0, 1f32.copysign(dy))
    }
}

/// Light from the top left: strongest there, and fainter where it leaves.
#[inline(always)]
fn light(nx: f32, ny: f32) -> f32 {
    let facing = -0.45 * nx - 0.89 * ny;
    0.30 + if facing > 0.0 { 0.70 * facing * facing.sqrt() } else { -0.35 * facing }
}

/// What the curved edge does at some depth.
#[derive(Clone, Copy)]
struct Bend {
    /// How much further inside it looks, in pixels.
    shift: f32,
    /// 1 at the outline, 0 where text can be.
    clear: f32,
    light: f32,
    shade: f32,
}

impl Bend {
    /// Light over `c`, then a thin shade that ends light glass somewhere.
    #[inline(always)]
    unsafe fn lit(&self, c: Px, light: f32) -> Px {
        let keep = (1.0 - (self.light * light).min(1.0)) * (1.0 - self.shade);
        let add = 1.0 - self.shade - keep;
        _mm_add_ps(_mm_mul_ps(c, _mm_set1_ps(keep)), _mm_setr_ps(add, add, add, 1.0 - keep))
    }
}

struct Edge(Vec<Bend>);

impl Edge {
    const STEPS: f32 = 16.0;

    fn new(bevel: f32, scale: f32, dark: bool) -> Edge {
        let [line, soft, shade] = if dark { [0.55, 0.10, 0.30] } else { [0.95, 0.35, 0.20] };
        let gauss = |x: f32| (-x * x).exp();
        let bend = |i: usize| {
            let depth = i as f32 / Self::STEPS;
            // A quarter circle: steep at the outline, level where the bevel ends.
            let u = 1.0 - (depth / bevel).min(1.0);
            let t = (1.0 - depth / (TEXT * scale)).max(0.0);
            let d = depth / scale;
            Bend {
                shift: (1.0 - (1.0 - u * u).sqrt()) * bevel * BEND,
                clear: t * t * (3.0 - 2.0 * t),
                light: line * gauss((d - 0.7) / 0.62) + soft * (-d / 3.2).exp(),
                shade: shade * gauss(d / 0.55),
            }
        };
        Edge((0..(bevel * Self::STEPS) as usize + 2).map(bend).collect())
    }

    #[inline(always)]
    fn at(&self, depth: f32) -> Bend {
        let i = unsafe { _mm_cvttss_si32(_mm_set_ss(depth * Self::STEPS + 0.5)) };
        self.0[(i as usize).min(self.0.len() - 1)]
    }
}

/// Colours of cells, blended in between.
struct Sheet {
    cells: Vec<Px>,
    columns: usize,
    rows: usize,
    per_cell: f32,
}

impl Sheet {
    /// The cell before a position, and how far it is to the next one.
    #[inline(always)]
    fn place(&self, at: f32, cells: usize) -> (usize, f32) {
        let at = (at * self.per_cell - 0.5).max(0.0).min((cells - 1) as f32);
        // Plain conversions check for numbers that don't fit, which takes longer.
        let i = unsafe { _mm_cvttss_si32(_mm_set_ss(at)) };
        (i as usize, at - i as f32)
    }

    fn column(&self, x: f32) -> (usize, Px) {
        let (i, f) = self.place(x, self.columns);
        (i, unsafe { _mm_set1_ps(f) })
    }

    /// The colours at height `y`, one per column and the last one twice.
    unsafe fn line(&self, y: f32, out: &mut [Px]) {
        let (j, f) = self.place(y, self.rows);
        let above = &self.cells[j * self.columns..][..self.columns];
        let below = &self.cells[(j + 1).min(self.rows - 1) * self.columns..][..self.columns];
        for ((out, a), b) in out.iter_mut().zip(above).zip(below) {
            *out = mix(*a, *b, f);
        }
        out[self.columns] = out[self.columns - 1];
    }

    #[inline(always)]
    unsafe fn look(&self, x: f32, y: f32) -> Px {
        let ((i, fx), (j, fy)) = (self.place(x, self.columns), self.place(y, self.rows));
        let right = (i + 1).min(self.columns - 1);
        let (above, below) = (j * self.columns, (j + 1).min(self.rows - 1) * self.columns);
        let c = &self.cells;
        mix(mix(c[above + i], c[above + right], fx), mix(c[below + i], c[below + right], fx), fy)
    }
}

/// The colour at a place from `Sheet::column`.
#[inline(always)]
unsafe fn between(line: &[Px], (i, f): (usize, Px)) -> Px {
    let (a, b) = (line[i], line[i + 1]);
    _mm_add_ps(a, _mm_mul_ps(_mm_sub_ps(b, a), f))
}

#[inline(always)]
unsafe fn split_line(line: &[Px], b: &(usize, Px), g: &(usize, Px), r: &(usize, Px)) -> Px {
    split(between(line, *b), between(line, *g), between(line, *r))
}

/// Rounds four pixels down to whole numbers.
#[inline(always)]
unsafe fn pack(c: [Px; 4]) -> [u32; 4] {
    let [a, b, c, d] = c.map(|c| _mm_cvttps_epi32(c));
    let mut out = [0u32; 4];
    _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, _mm_packus_epi16(_mm_packs_epi32(a, b), _mm_packs_epi32(c, d)));
    out
}

/// Weighs channels by how bright they look.
struct Tint {
    dark: bool,
    weights: Px,
    base: Px,
    color: Px,
    strength: f32,
}

impl Tint {
    fn new(p: &Palette) -> Tint {
        let px = |c: Color| unsafe { _mm_setr_ps(c.b, c.g, c.r, 1.0) };
        Tint {
            dark: p.dark,
            weights: unsafe { _mm_setr_ps(0.0722, 0.7152, 0.2126, 0.0) },
            base: px(p.window),
            color: px(p.menu),
            strength: if p.dark { 0.50 } else { 0.45 },
        }
    }

    /// Opaque, livelier colours of what is behind. The window's colour stands in
    /// for the desktop where the window is see-through.
    unsafe fn clear(&self, behind: &[u32]) -> Vec<Px> {
        let zero = _mm_setzero_si128();
        let one = |&v: &u32| {
            let v = _mm_unpacklo_epi16(_mm_unpacklo_epi8(_mm_cvtsi32_si128(v as i32), zero), zero);
            let c = _mm_mul_ps(_mm_cvtepi32_ps(v), _mm_set1_ps(1.0 / 255.0));
            let c = _mm_add_ps(c, _mm_mul_ps(self.base, _mm_sub_ps(_mm_set1_ps(1.0), _mm_shuffle_ps::<0xff>(c, c))));
            let grey = _mm_set1_ps(sum(_mm_mul_ps(c, self.weights)));
            opaque(_mm_max_ps(mix(grey, c, LIVELY), _mm_setzero_ps()))
        };
        behind.iter().map(one).collect()
    }

    /// The glass's own colour over `c`, held back as far as text needs it.
    /// Both limits are such that a mix of two allowed colours is allowed too.
    #[inline(always)]
    unsafe fn over(&self, c: Px, clear: f32) -> Px {
        let c = mix(c, self.color, self.strength * (1.0 - 0.5 * clear));
        let one = _mm_set1_ps(1.0);
        let hold = |held: f32| _mm_set1_ps(held + (1.0 - held) * clear);
        if self.dark {
            // c * c * (3 + c) / 4 is very close to the light a value gives.
            let lit = _mm_add_ps(_mm_set1_ps(0.75), _mm_mul_ps(c, _mm_set1_ps(0.25)));
            let e = sum(_mm_mul_ps(_mm_mul_ps(_mm_mul_ps(c, c), lit), self.weights)) / MOST[1];
            let e = e * e;
            opaque(_mm_mul_ps(c, hold(1.0 / (1.0 + e * e).sqrt().sqrt().sqrt())))
        } else {
            let shade = _mm_sub_ps(one, c);
            let e = sum(_mm_mul_ps(shade, self.weights)) / MOST[0];
            let e = e * e;
            _mm_sub_ps(one, _mm_mul_ps(shade, hold(1.0 / (1.0 + e * e).sqrt().sqrt())))
        }
    }
}

#[inline(always)]
unsafe fn mix(a: Px, b: Px, t: f32) -> Px {
    _mm_add_ps(a, _mm_mul_ps(_mm_sub_ps(b, a), _mm_set1_ps(t)))
}

#[inline(always)]
unsafe fn sum(v: Px) -> f32 {
    let v = _mm_add_ps(v, _mm_movehl_ps(v, v));
    _mm_cvtss_f32(_mm_add_ss(v, _mm_shuffle_ps::<1>(v, v)))
}

/// Within 0..1, with an alpha of 1.
#[inline(always)]
unsafe fn opaque(c: Px) -> Px {
    let alpha = _mm_setr_ps(0.0, 0.0, 0.0, 1.0);
    _mm_min_ps(_mm_max_ps(c, alpha), _mm_set1_ps(1.0))
}

/// Blue, green and red each from another colour.
#[inline(always)]
unsafe fn split(b: Px, g: Px, r: Px) -> Px {
    let bg = _mm_unpacklo_ps(b, _mm_shuffle_ps::<1>(g, g));
    _mm_shuffle_ps::<0b11_10_01_00>(bg, r)
}

/// Blurs each column by about 7 DIPs, and returns rows and columns swapped.
unsafe fn blur(cells: &[Px], columns: usize, rows: usize) -> Vec<Px> {
    // A bell curve of 1.75 cells. The ends repeat beyond the edge.
    const REACH: usize = 4;
    const BELL: [f32; REACH + 1] = [0.2304, 0.1957, 0.1199, 0.0530, 0.0162];
    let bell = BELL.map(|b| _mm_set1_ps(b));
    let mut out = Vec::with_capacity(cells.len());
    let mut line = vec![_mm_setzero_ps(); rows + 2 * REACH];
    for x in 0..columns {
        for (i, c) in line.iter_mut().enumerate() {
            *c = cells[i.saturating_sub(REACH).min(rows - 1) * columns + x];
        }
        for near in line.windows(2 * REACH + 1) {
            let mut c = _mm_mul_ps(near[REACH], bell[0]);
            for d in 1..=REACH {
                c = _mm_add_ps(c, _mm_mul_ps(_mm_add_ps(near[REACH - d], near[REACH + d]), bell[d]));
            }
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{contrast, palette, BLACK, WHITE};
    use std::collections::HashSet;

    fn made(p: &Palette, w: usize, h: usize, radius: f32, scale: f32, behind: impl Fn(usize, usize) -> u32) -> Vec<u32> {
        let picture: Vec<u32> = (0..w * h).map(|i| behind(i % w, i / w)).collect();
        let small = shrink(|y| &picture[y * w..], w, h, cell(scale));
        glass(&small, w, h, radius * scale, scale, p)
    }

    #[test]
    fn readable_over_anything() {
        let solid = [
            0xffffffff, 0xff000000, 0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffff00, 0xff00ffff, 0xffff00ff, 0xff808080,
            0xffff8000, 0, 0x80808080, 0x80000000,
        ];
        for dark in [true, false] {
            let p = palette(dark);
            let mut seen = HashSet::new();
            for (w, h, radius, scale) in [(268, 180, 13.0, 1.0), (330, 42, 21.0, 1.0), (180, 60, 14.0, 1.5), (90, 28, 9.0, 1.0)] {
                let mut look = |behind: &dyn Fn(usize, usize) -> u32| {
                    for (i, &v) in made(&p, w, h, radius, scale, behind).iter().enumerate() {
                        let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                        if outline(x, y, w as f32, h as f32, radius * scale).0 <= -TEXT * scale {
                            assert_eq!(v >> 24, 255);
                            seen.insert(v);
                        }
                    }
                };
                for (i, &a) in solid.iter().enumerate() {
                    look(&|_, _| a);
                    // Sharp edges too, where the colours split.
                    let b = solid[(i + 1) % solid.len()];
                    look(&|x, y| if (x / 23 + y / 17) % 2 == 0 { a } else { b });
                    look(&|x, _| if x < w - 24 { a } else { b });
                }
            }
            let mut least = [f32::MAX; 6];
            for v in seen {
                let part = |shift: u32| (v >> shift & 255) as f32 / 255.0;
                let bg = Color { r: part(16), g: part(8), b: part(0), a: 1.0 };
                let on = |c: Color| c.over(bg);
                let all = [
                    contrast(p.text, bg).min(contrast(p.text, on(p.select))),
                    contrast(p.text, on(p.press)).min(contrast(p.text, on(p.hover))),
                    contrast(p.dim, bg),
                    contrast(p.danger, bg),
                    contrast(p.accent, bg) * 1.5,
                    contrast(p.accent, on(p.select)).min(contrast(p.danger, on(p.hover))) * 1.5,
                ];
                for (least, c) in least.iter_mut().zip(all) {
                    *least = least.min(c);
                }
            }
            println!("dark={dark}: {least:?}");
            // Symbols need 3 rather than 4.5, hence the 1.5 above.
            assert!(least.iter().all(|&c| c >= 4.5), "dark={dark}: {least:?}");
        }
    }

    #[test]
    fn clearly_glass() {
        for dark in [true, false] {
            let p = palette(dark);
            let middle = |c: Color| {
                let v = u32::from_be_bytes([255, (c.r * 255.0) as u8, (c.g * 255.0) as u8, (c.b * 255.0) as u8]);
                let out = made(&p, 268, 420, 13.0, 1.0, |_, _| v);
                // Round corners, and never more colour than alpha.
                assert_eq!((out[0], out[267], out[268 * 419]), (0, 0, 0));
                assert!(out.iter().all(|v| (0..24).step_by(8).all(|s| v >> s & 255 <= v >> 24)));
                (0..24).step_by(8).map(|s| (out[268 * 210 + 134] >> s & 255) as i32).collect::<Vec<_>>()
            };
            let apart = |a: Color, b: Color| middle(a).iter().zip(middle(b)).map(|(a, b)| (a - b).abs()).max().unwrap();
            assert!(apart(WHITE, BLACK) >= 25, "dark={dark}: {}", apart(WHITE, BLACK));
            assert!(apart(Color::hex(0xff8000), Color::hex(0x0080ff)) >= 40, "dark={dark}");
        }
    }

    #[test]
    fn odd_sizes() {
        let p = palette(true);
        for (w, h) in [(1, 1), (4, 4), (5, 90), (91, 7), (33, 34)] {
            assert_eq!(made(&p, w, h, 13.0, 1.25, |_, _| 0xff204060).len(), w * h);
        }
        let small = shrink(|_| &[0xff102030; 7], 7, 5, 4);
        assert_eq!(small, [0xff102030; 4]);
    }
}
