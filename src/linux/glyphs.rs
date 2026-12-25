//! The symbols of buttons and menus, drawn as thin round lines.
//!
//! They go by the code points of the Windows icon font, which the rest of the
//! app uses, but every shape here is our own. All share one grid: the middle
//! is (0, 0), y points down, and one step is one unit at 15 units of size, so a
//! symbol reaches from -7 to 7. Whole numbers land on whole pixels at every
//! scale, which keeps straight lines crisp.

use cairo::{Context, LineCap, LineJoin};
use std::f64::consts::{PI, TAU};

type P = (f64, f64);

struct Pen<'a> {
    c: &'a Context,
    /// The middle, in pixels.
    at: f64,
    /// Pixels per step of the grid.
    unit: f64,
    line: f64,
}

impl Pen<'_> {
    /// Grid to pixels. What lies between whole steps moves along with them.
    /// Both sides of the middle round alike, so shapes stay symmetric.
    fn px(&self, v: f64) -> f64 {
        let snap = |v: f64| (v * self.unit).round();
        let low = v.floor();
        let (a, b) = (snap(low), snap(low + 1.0));
        self.at + a + (b - a) * (v - low)
    }

    fn point(&self, p: P) -> P {
        (self.px(p.0), self.px(p.1))
    }

    fn stroke(&self) {
        let _ = self.c.stroke();
    }

    /// Straight lines from point to point, with corners of radius `r`.
    fn trace(&self, points: &[P], r: f64, closed: bool) {
        let p: Vec<P> = points.iter().map(|&p| self.point(p)).collect();
        let n = p.len();
        self.c.new_path();
        for i in 0..n {
            let (x, y) = p[i];
            if !closed && (i == 0 || i == n - 1) {
                self.c.line_to(x, y);
                continue;
            }
            let toward = |q: P| {
                let (dx, dy) = (q.0 - x, q.1 - y);
                let t = (r * self.unit / dx.hypot(dy).max(0.001)).min(0.5);
                (x + dx * t, y + dy * t)
            };
            let (a, b) = (toward(p[(i + n - 1) % n]), toward(p[(i + 1) % n]));
            let pull = |q: P| (q.0 + (x - q.0) * 0.55, q.1 + (y - q.1) * 0.55);
            let (a2, b2) = (pull(a), pull(b));
            self.c.line_to(a.0, a.1);
            self.c.curve_to(a2.0, a2.1, b2.0, b2.1, b.0, b.1);
        }
        if closed {
            self.c.close_path();
        }
    }

    fn lines(&self, points: &[P]) {
        self.trace(points, 0.0, false);
        self.stroke();
    }

    fn bent(&self, points: &[P], r: f64) {
        self.trace(points, r, false);
        self.stroke();
    }

    fn shape(&self, points: &[P], r: f64) {
        self.trace(points, r, true);
        self.stroke();
    }

    fn frame(&self, x0: f64, y0: f64, x1: f64, y1: f64, r: f64) {
        self.shape(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)], r);
    }

    /// Part of a circle, clockwise, in turns from the right.
    fn arc(&self, x: f64, y: f64, r: f64, from: f64, to: f64) {
        // Ends on whole pixels on both sides, and stays round.
        let r = (self.px(x + r) - self.px(x - r)) * 0.5;
        let (x, y) = self.point((x, y));
        self.c.new_path();
        self.c.arc(x, y, r, from * TAU, to * TAU);
        self.stroke();
    }

    fn ring(&self, x: f64, y: f64, r: f64) {
        self.arc(x, y, r, 0.0, 1.0);
    }

    fn dot(&self, x: f64, y: f64, r: f64) {
        let (x, y) = self.point((x, y));
        self.c.new_path();
        self.c.arc(x, y, (r * self.unit).max(1.0), 0.0, TAU);
        let _ = self.c.fill();
    }

    fn page(&self) {
        self.shape(&[(-5.0, -7.0), (1.0, -7.0), (5.0, -3.0), (5.0, 7.0), (-5.0, 7.0)], 1.4);
        self.bent(&[(1.0, -7.0), (1.0, -3.0), (5.0, -3.0)], 1.0);
    }

    fn star(&self) {
        let points: Vec<P> = (0..10)
            .map(|i| {
                let (a, r) = (i as f64 * PI / 5.0, if i % 2 == 0 { 7.6 } else { 3.6 });
                (a.sin() * r, 0.6 - a.cos() * r)
            })
            .collect();
        self.shape(&points, 1.1);
    }

    /// An arrow going round; `side` is 1 for clockwise, -1 for back.
    fn turn(&self, side: f64) {
        let corner = 0.085;
        if side > 0.0 {
            self.arc(0.0, 0.0, 6.0, 0.0, 1.0 - corner);
        } else {
            self.arc(0.0, 0.0, 6.0, 0.5 + corner, 1.5);
        }
        self.lines(&[(5.0 * side, -7.0), (5.0 * side, -3.0), (1.0 * side, -3.0)]);
    }
}

/// Draws a symbol of `size` pixels around (`at`, `at`) in the current colour.
/// `line` is the width of its lines in pixels; `small` picks simpler shapes.
/// Returns false, drawing nothing, for a code point there is no symbol for.
pub fn draw(c: &Context, code: char, at: f64, size: f64, line: f64, small: bool) -> bool {
    c.set_line_width(line);
    c.set_line_cap(LineCap::Round);
    c.set_line_join(LineJoin::Round);
    let g = Pen { c, at, unit: size / 15.0, line };
    match code as u32 {
        // Chevrons: down, up, right.
        0xE70D => g.lines(&[(-6.0, -3.0), (0.0, 3.0), (6.0, -3.0)]),
        0xE70E => g.lines(&[(-6.0, 3.0), (0.0, -3.0), (6.0, 3.0)]),
        0xE76C => g.lines(&[(-3.0, -6.0), (3.0, 0.0), (-3.0, 6.0)]),
        // Plus.
        0xE710 => {
            g.lines(&[(-6.0, 0.0), (6.0, 0.0)]);
            g.lines(&[(0.0, -6.0), (0.0, 6.0)]);
        }
        // Close, cancel.
        0xE8BB | 0xE711 => {
            let d = if small { 7.0 } else { 5.0 };
            g.lines(&[(-d, -d), (d, d)]);
            g.lines(&[(-d, d), (d, -d)]);
        }
        // More.
        0xE712 => [-5.0, 0.0, 5.0].iter().for_each(|&x| g.dot(x, 0.0, 1.2)),
        // Search.
        0xE721 => {
            g.ring(1.0, -1.0, 5.0);
            g.lines(&[(-2.6, 2.6), (-7.0, 7.0)]);
        }
        // Arrows: forward, back, up.
        0xE72A => {
            g.lines(&[(-7.0, 0.0), (7.0, 0.0)]);
            g.lines(&[(1.0, -6.0), (7.0, 0.0), (1.0, 6.0)]);
        }
        0xE72B => {
            g.lines(&[(7.0, 0.0), (-7.0, 0.0)]);
            g.lines(&[(-1.0, -6.0), (-7.0, 0.0), (-1.0, 6.0)]);
        }
        0xE74A => {
            g.lines(&[(0.0, 7.0), (0.0, -7.0)]);
            g.lines(&[(-6.0, -1.0), (0.0, -7.0), (6.0, -1.0)]);
        }
        // Refresh.
        0xE72C => g.turn(1.0),
        // Back to the defaults.
        0xE777 => {
            g.turn(-1.0);
            g.dot(0.0, 0.0, 1.3);
        }
        // Recent.
        0xE81C => {
            g.turn(-1.0);
            g.lines(&[(0.0, -3.0), (0.0, 1.0), (3.0, 1.0)]);
        }
        // Lock.
        0xE72E => {
            g.frame(-5.0, -1.0, 5.0, 7.0, 1.5);
            g.bent(&[(-3.0, -1.0), (-3.0, -7.0), (3.0, -7.0), (3.0, -1.0)], 3.0);
            g.dot(0.0, 3.0, 1.1);
        }
        // Favorite, and no favorite any more.
        0xE734 => g.star(),
        0xE8D9 => {
            g.star();
            // A gap on both sides keeps the line apart from the star.
            c.save().ok();
            c.set_operator(cairo::Operator::Clear);
            c.set_line_width(g.line * 3.4);
            g.lines(&[(-7.0, -7.0), (7.0, 7.0)]);
            c.restore().ok();
            g.lines(&[(-7.0, -7.0), (7.0, 7.0)]);
        }
        // Check mark.
        0xE73E => g.lines(&[(-6.0, 0.0), (-2.0, 4.0), (6.0, -4.0)]),
        // Delete.
        0xE74D => {
            g.lines(&[(-7.0, -5.0), (7.0, -5.0)]);
            g.bent(&[(-2.0, -5.0), (-2.0, -7.0), (2.0, -7.0), (2.0, -5.0)], 1.5);
            g.bent(&[(-5.0, -5.0), (-4.0, 7.0), (4.0, 7.0), (5.0, -5.0)], 1.6);
            g.lines(&[(-1.0, -2.0), (-1.0, 4.0)]);
            g.lines(&[(1.0, -2.0), (1.0, 4.0)]);
        }
        // Terminal.
        0xE756 => {
            g.frame(-7.0, -6.0, 7.0, 6.0, 2.0);
            g.lines(&[(-4.0, -3.0), (-1.0, 0.0), (-4.0, 3.0)]);
            g.lines(&[(1.0, 3.0), (4.0, 3.0)]);
        }
        // Paste.
        0xE77F => {
            g.frame(-3.0, -7.0, 3.0, -4.0, 1.0);
            g.bent(&[(-3.0, -6.0), (-6.0, -6.0), (-6.0, 7.0), (6.0, 7.0), (6.0, -6.0), (3.0, -6.0)], 1.5);
            g.lines(&[(-3.0, 0.0), (3.0, 0.0)]);
            g.lines(&[(-3.0, 3.0), (1.0, 3.0)]);
        }
        // Theme: half light, half dark.
        0xE790 => {
            g.ring(0.0, 0.0, 7.0);
            let (x, y) = g.point((0.0, 0.0));
            c.new_path();
            c.arc(x, y, g.px(4.0) - x, -PI * 0.5, PI * 0.5);
            c.close_path();
            let _ = c.fill();
        }
        // Undo.
        0xE7A7 => {
            g.lines(&[(-3.0, -7.0), (-7.0, -3.0), (-3.0, 1.0)]);
            g.bent(&[(-7.0, -3.0), (6.0, -3.0), (6.0, 6.0), (-2.0, 6.0)], 4.5);
        }
        // Open with: some programs, and a pointer to one.
        0xE7AC => {
            g.frame(-7.0, -7.0, -2.0, -2.0, 1.0);
            g.frame(2.0, -7.0, 7.0, -2.0, 1.0);
            g.frame(-7.0, 2.0, -2.0, 7.0, 1.0);
            g.lines(&[(2.0, 2.0), (7.0, 7.0)]);
            g.lines(&[(2.0, 6.0), (2.0, 2.0), (6.0, 2.0)]);
        }
        // Problem.
        0xE7BA => {
            g.shape(&[(0.0, -7.0), (7.0, 6.0), (-7.0, 6.0)], 1.6);
            g.lines(&[(0.0, -2.0), (0.0, 1.0)]);
            g.dot(0.0, 3.6, 0.9);
        }
        // Document; the other one, with text, is any file.
        0xE8A5 => g.page(),
        0xE7C3 => {
            g.page();
            g.lines(&[(-2.0, 1.0), (2.0, 1.0)]);
            g.lines(&[(-2.0, 4.0), (2.0, 4.0)]);
        }
        // Desktop.
        0xE7F4 => {
            g.frame(-7.0, -6.0, 7.0, 4.0, 1.5);
            g.lines(&[(-4.0, 7.0), (4.0, 7.0)]);
            g.lines(&[(-2.0, 4.0), (-2.0, 7.0)]);
            g.lines(&[(2.0, 4.0), (2.0, 7.0)]);
        }
        // Home.
        0xE80F => g.shape(
            &[
                (0.0, -7.0),
                (6.0, -2.0),
                (6.0, 7.0),
                (2.0, 7.0),
                (2.0, 2.0),
                (-2.0, 2.0),
                (-2.0, 7.0),
                (-6.0, 7.0),
                (-6.0, -2.0),
            ],
            1.0,
        ),
        // An open folder.
        0xE838 => {
            g.bent(&[(-7.0, 5.0), (-7.0, -6.0), (-2.0, -6.0), (0.0, -4.0), (5.0, -4.0), (5.0, -1.0)], 1.5);
            g.shape(&[(-4.0, -1.0), (7.0, -1.0), (5.0, 6.0), (-7.0, 6.0)], 1.3);
        }
        // Downloads.
        0xE896 => {
            g.lines(&[(0.0, -7.0), (0.0, 3.0)]);
            g.lines(&[(-4.0, -1.0), (0.0, 3.0), (4.0, -1.0)]);
            g.lines(&[(-6.0, 7.0), (6.0, 7.0)]);
        }
        // Preview pane at the right.
        0xE8A0 => {
            g.frame(-7.0, -5.0, 7.0, 5.0, 2.0);
            g.lines(&[(1.0, -5.0), (1.0, 5.0)]);
            g.lines(&[(3.6, -2.0), (4.4, -2.0)]);
            g.lines(&[(3.6, 1.0), (4.4, 1.0)]);
        }
        // Open somewhere new.
        0xE8A7 => {
            g.bent(&[(-1.0, -6.0), (-6.0, -6.0), (-6.0, 6.0), (6.0, 6.0), (6.0, 1.0)], 2.0);
            g.lines(&[(2.0, -7.0), (7.0, -7.0), (7.0, -2.0)]);
            g.lines(&[(7.0, -7.0), (0.0, 0.0)]);
        }
        // Tabs, one before the other.
        0xE8A9 => {
            g.frame(-7.0, -3.0, 4.0, 6.0, 2.0);
            g.bent(&[(-4.0, -6.0), (7.0, -6.0), (7.0, 3.0)], 2.0);
        }
        // Rename: a text cursor in a box.
        0xE8AC => {
            g.bent(&[(1.0, -4.0), (-7.0, -4.0), (-7.0, 4.0), (1.0, 4.0)], 1.5);
            g.bent(&[(5.0, -4.0), (7.0, -4.0), (7.0, 4.0), (5.0, 4.0)], 1.5);
            g.lines(&[(3.0, -7.0), (3.0, 7.0)]);
            g.lines(&[(1.0, -7.0), (5.0, -7.0)]);
            g.lines(&[(1.0, 7.0), (5.0, 7.0)]);
            g.lines(&[(-4.0, 0.0), (0.0, 0.0)]);
        }
        // Select all.
        0xE8B3 => {
            g.frame(-6.0, -6.0, 6.0, 6.0, 2.0);
            g.lines(&[(-3.0, 0.0), (-1.0, 2.0), (3.0, -2.0)]);
        }
        // Folder.
        0xE8B7 => {
            g.shape(&[(-7.0, -6.0), (-2.0, -6.0), (0.0, -4.0), (7.0, -4.0), (7.0, 6.0), (-7.0, 6.0)], 1.5);
            if small {
                g.lines(&[(-7.0, -2.0), (0.0, -2.0)]);
            } else {
                g.bent(&[(-7.0, -1.0), (-2.0, -1.0), (0.0, -4.0)], 1.5);
            }
        }
        // Pictures.
        0xE8B9 => {
            g.frame(-7.0, -6.0, 7.0, 6.0, 2.0);
            g.ring(3.0, -2.0, 1.0);
            g.bent(&[(-6.0, 5.0), (-1.0, 0.0), (5.0, 6.0)], 1.5);
        }
        // Cut.
        0xE8C6 => {
            g.ring(-4.0, 5.0, 2.0);
            g.ring(4.0, 5.0, 2.0);
            g.lines(&[(-2.9, 3.3), (4.0, -7.0)]);
            g.lines(&[(2.9, 3.3), (-4.0, -7.0)]);
        }
        // Copy.
        0xE8C8 => {
            g.frame(-3.0, -7.0, 6.0, 4.0, 1.5);
            g.bent(&[(-3.0, -4.0), (-6.0, -4.0), (-6.0, 7.0), (3.0, 7.0), (3.0, 4.0)], 1.5);
        }
        // Sort.
        0xE8CB => {
            g.lines(&[(-4.0, 6.0), (-4.0, -6.0)]);
            g.lines(&[(-7.0, -3.0), (-4.0, -6.0), (-1.0, -3.0)]);
            g.lines(&[(4.0, -6.0), (4.0, 6.0)]);
            g.lines(&[(1.0, 3.0), (4.0, 6.0), (7.0, 3.0)]);
        }
        // Music.
        0xE8D6 => {
            g.ring(-4.0, 5.0, 2.0);
            g.ring(4.0, 3.0, 2.0);
            g.bent(&[(-2.0, 5.0), (-2.0, -5.0), (6.0, -7.0), (6.0, 3.0)], 0.6);
            g.lines(&[(-2.0, -1.0), (6.0, -3.0)]);
        }
        // Open: a file, and an arrow out of it.
        0xE8E5 => {
            g.bent(&[(-5.0, -1.0), (-5.0, -7.0), (1.0, -7.0), (5.0, -3.0), (5.0, 7.0), (1.0, 7.0)], 1.4);
            g.bent(&[(1.0, -7.0), (1.0, -3.0), (5.0, -3.0)], 1.0);
            g.lines(&[(-7.0, 7.0), (0.0, 0.0)]);
            g.lines(&[(-4.0, 0.0), (0.0, 0.0), (0.0, 4.0)]);
        }
        // New folder.
        0xE8F4 => {
            g.bent(
                &[(-1.0, 5.0), (-7.0, 5.0), (-7.0, -6.0), (-2.0, -6.0), (0.0, -4.0), (7.0, -4.0), (7.0, -1.0)],
                1.5,
            );
            g.lines(&[(1.0, 4.0), (7.0, 4.0)]);
            g.lines(&[(4.0, 1.0), (4.0, 7.0)]);
        }
        // List.
        0xE8FD => {
            for y in [-5.0, 0.0, 5.0] {
                g.dot(-6.0, y, 0.9);
                g.lines(&[(-3.0, y), (7.0, y)]);
            }
        }
        // Columns.
        0xE90D => {
            g.frame(-7.0, -6.0, 7.0, 6.0, 2.0);
            g.lines(&[(-2.0, -6.0), (-2.0, 6.0)]);
            g.lines(&[(2.0, -6.0), (2.0, 6.0)]);
        }
        // The window's own buttons: minimize, maximize, restore.
        0xE921 => g.lines(&[(-7.0, 0.0), (7.0, 0.0)]),
        0xE922 => g.frame(-7.0, -7.0, 7.0, 7.0, 1.6),
        0xE923 => {
            g.frame(-7.0, -4.0, 4.0, 7.0, 1.6);
            g.bent(&[(-4.0, -7.0), (7.0, -7.0), (7.0, 4.0)], 2.6);
        }
        // Properties.
        0xE946 => {
            g.ring(0.0, 0.0, 7.0);
            g.lines(&[(0.0, 0.0), (0.0, 4.0)]);
            g.dot(0.0, -3.0, 1.0);
        }
        // Videos.
        0xE714 => {
            g.frame(-7.0, -5.0, 3.0, 5.0, 2.0);
            g.bent(&[(3.0, -1.0), (7.0, -4.0), (7.0, 4.0), (3.0, 1.0)], 0.8);
        }
        // Copy path: a link.
        0xE71B => {
            g.bent(&[(-1.0, -4.0), (-7.0, -4.0), (-7.0, 4.0), (-1.0, 4.0)], 4.0);
            g.bent(&[(1.0, -4.0), (7.0, -4.0), (7.0, 4.0), (1.0, 4.0)], 4.0);
            g.lines(&[(-3.0, 0.0), (3.0, 0.0)]);
        }
        // Drive.
        0xEDA2 => {
            g.frame(-7.0, -3.0, 7.0, 3.0, 2.0);
            g.dot(4.0, 0.0, 0.9);
        }
        // This computer.
        0xE977 => {
            g.frame(-5.0, -5.0, 5.0, 3.0, 1.5);
            g.lines(&[(-7.0, 6.0), (7.0, 6.0)]);
        }
        // ZIP file.
        0xF012 => {
            g.frame(-6.0, -7.0, 6.0, 7.0, 2.0);
            for (x, y) in [(-1.0, -5.0), (0.0, -3.0), (-1.0, -1.0), (0.0, 1.0)] {
                g.lines(&[(x, y), (x + 1.0, y)]);
            }
            g.frame(-1.0, 3.0, 1.0, 5.0, 0.6);
        }
        // Grid.
        0xF0E2 => {
            for (x, y) in [(-6.0, -6.0), (1.0, -6.0), (-6.0, 1.0), (1.0, 1.0)] {
                g.frame(x, y, x + 5.0, y + 5.0, 1.0);
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairo::{Format, ImageSurface};

    /// The pixels a symbol makes, as alpha.
    fn alpha(code: char, size: f64, line: f64) -> Option<Vec<u8>> {
        let mut s = ImageSurface::create(Format::A8, 64, 64).unwrap();
        let c = Context::new(&s).unwrap();
        let known = draw(&c, code, 32.0 + line * 0.5, size, line, false);
        drop(c);
        s.flush();
        let data = s.data().unwrap().to_vec();
        known.then_some(data)
    }

    /// Every symbol named anywhere in the program can be drawn.
    #[test]
    fn all_there() {
        let mut found = 0;
        let mut look = |dir: &std::path::Path| {
            for file in std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()) {
                if file.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&file).unwrap();
                for part in text.split("\\u{").skip(1) {
                    let Some(code) = part.split('}').next().and_then(|c| u32::from_str_radix(c, 16).ok()) else { continue };
                    if !(0xE000..0xF900).contains(&code) {
                        continue;
                    }
                    let ink = alpha(char::from_u32(code).unwrap(), 15.0, 1.0);
                    assert!(ink.is_some_and(|i| i.iter().any(|&v| v > 100)), "{code:X} in {}", file.display());
                    found += 1;
                }
            }
        };
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        look(&src);
        look(&src.join("linux"));
        assert!(found > 50, "{found}");
        assert!(alpha(char::from_u32(0xE001).unwrap(), 15.0, 1.0).is_none());
    }

    /// Straight lines fill whole pixels, at every usual scale.
    #[test]
    fn crisp() {
        for (scale, line) in [(1.0, 1.0), (1.25, 1.0), (1.5, 1.0), (2.0, 2.0)] {
            let ink = alpha('\u{E8FD}', 15.0 * scale, line).unwrap();
            // The column through all three lines of the list.
            let column: Vec<u8> = (0..64).map(|y| ink[y * 64 + 34]).collect();
            assert!(column.iter().all(|&v| v < 8 || v > 247), "{scale}: {column:?}");
        }
    }
}
