//! Colours of the light and dark themes.

/// Straight (not premultiplied) sRGB colour, 0..1 per channel.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    /// 0xRRGGBB, opaque.
    pub const fn hex(rgb: u32) -> Self {
        Color {
            r: ((rgb >> 16) & 255) as f32 / 255.0,
            g: ((rgb >> 8) & 255) as f32 / 255.0,
            b: (rgb & 255) as f32 / 255.0,
            a: 1.0,
        }
    }

    /// The same colour with its alpha replaced.
    pub const fn alpha(self, a: f32) -> Self {
        Color { r: self.r, g: self.g, b: self.b, a }
    }

    pub fn mix(self, other: Color, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Color {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }

    #[cfg(test)]
    /// This colour painted over an opaque one.
    pub fn over(self, below: Color) -> Self {
        below.mix(self.alpha(1.0), self.a).alpha(1.0)
    }

    #[cfg(test)]
    /// WCAG relative luminance, ignoring alpha.
    pub fn luminance(self) -> f32 {
        fn linear(c: f32) -> f32 {
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        }
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }
}

#[cfg(test)]
/// WCAG contrast ratio of two opaque colours, 1..21.
pub fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (a.luminance() + 0.05, b.luminance() + 0.05);
    a.max(b) / a.min(b)
}

pub const WHITE: Color = Color::hex(0xffffff);
pub const BLACK: Color = Color::hex(0x000000);

/// Which well-known place a folder is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mood {
    Home,
    Desktop,
    Documents,
    Downloads,
    Pictures,
    Music,
    Videos,
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub accent: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    /// Tint over the blurred glass.
    pub window: Color,
    /// Two soft neutral lights, top left and bottom right.
    pub glow: [Color; 2],
    pub card: Color,
    pub edge: Color,
    pub hover: Color,
    pub press: Color,
    pub select: Color,
    pub menu: Color,
    pub line: Color,
    pub danger: Color,
}

pub const fn palette(dark: bool) -> Palette {
    if dark {
        let accent = Color::hex(0x62a6ff);
        Palette {
            dark,
            accent,
            text: Color::hex(0xf2f3f5),
            dim: Color::hex(0xb4b8c0),
            faint: Color::hex(0x7f848e),
            window: Color::hex(0x17181b).alpha(0.76),
            glow: [Color::hex(0xb4b9c2).alpha(0.17), Color::hex(0x8a8f99).alpha(0.13)],
            card: Color::hex(0x1d1e22).alpha(0.70),
            edge: WHITE.alpha(0.12),
            hover: WHITE.alpha(0.06),
            press: WHITE.alpha(0.11),
            select: accent.alpha(0.18),
            menu: Color::hex(0x2b2d32).alpha(0.97),
            line: WHITE.alpha(0.08),
            danger: Color::hex(0xff8792),
        }
    } else {
        let accent = Color::hex(0x1565d8);
        Palette {
            dark,
            accent,
            text: Color::hex(0x1b1c1f),
            dim: Color::hex(0x54585f),
            faint: Color::hex(0x858a93),
            window: Color::hex(0xeceef1).alpha(0.76),
            glow: [WHITE.alpha(0.55), WHITE.alpha(0.40)],
            card: WHITE.alpha(0.70),
            edge: BLACK.alpha(0.09),
            hover: BLACK.alpha(0.045),
            press: BLACK.alpha(0.09),
            select: accent.alpha(0.13),
            menu: WHITE.alpha(0.97),
            line: BLACK.alpha(0.08),
            danger: Color::hex(0xb3202f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_over_any_wallpaper() {
        for dark in [true, false] {
            let p = palette(dark);
            for wallpaper in [0xffffff, 0x000000, 0xff0000, 0x00ff00, 0x0000ff, 0xffff00, 0x808080] {
                let tint = p.window.over(Color::hex(wallpaper));
                for base in [tint, p.glow[0].over(tint), p.glow[1].over(tint)] {
                    assert!(contrast(p.text, base) >= 4.0, "sidebar, dark={dark} {wallpaper:x}: {}", contrast(p.text, base));
                    let (card, menu) = (p.card.over(base), p.menu.over(base));
                    for bg in [card, menu, p.hover.over(card), p.press.over(card), p.select.over(card)] {
                        assert!(contrast(p.text, bg) >= 4.5, "text, dark={dark} {wallpaper:x}");
                    }
                    for bg in [card, menu] {
                        assert!(contrast(p.dim, bg) >= 4.5, "dim, dark={dark} {wallpaper:x}: {}", contrast(p.dim, bg));
                        assert!(contrast(p.accent, bg) >= 3.0, "accent, dark={dark} {wallpaper:x}");
                    }
                    assert!(contrast(p.danger, menu) >= 4.5, "danger, dark={dark}");
                }
            }
        }
    }

    #[test]
    fn colour_basics() {
        assert_eq!(Color::hex(0xff0000), Color { r: 1.0, g: 0.0, b: 0.0, a: 1.0 });
        assert_eq!(BLACK.mix(WHITE, 2.0), WHITE);
        assert!((contrast(BLACK, WHITE) - 21.0).abs() < 0.01);
    }
}
