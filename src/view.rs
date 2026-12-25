//! Draws the window. While drawing, records what is where in `App::hits`, so
//! the mouse always agrees with the screen.

use std::path::PathBuf;
use std::time::Instant;

use crate::app::*;
use crate::gfx::{Align, Font, Gfx, Rect};
use crate::images::ImageKey;
use crate::model::{self, SortKey};
use crate::shell;
use crate::theme::{self, Color, Palette};
use crate::window;

const WHITE: Color = Color::hex(0xFFFFFF);
const BLACK: Color = Color::hex(0x000000);

impl App {
    pub fn paint(&mut self) {
        let (w, h) = self.size;
        if w < 1.0 || h < 1.0 {
            return;
        }
        let g = self.gfx.clone();
        let p = theme::palette(self.dark);
        let px = |v: f32| (v * self.scale).round() as i32;
        g.resize(px(w), px(h), self.scale);
        g.begin();
        self.hits.clear();
        self.fading_images = false;

        g.background(Rect::new(0.0, 0.0, w, h), &p, self.glass);
        self.paint_sidebar(&g, &p);
        self.paint_tabs(&g, &p);
        self.paint_toolbar(&g, &p);
        self.paint_card(&g, &p);
        self.paint_preview(&g, &p);
        self.paint_dock(&g, &p);
        self.paint_job(&g, &p);
        self.paint_toast(&g, &p);
        self.paint_menu(&g, &p);
        self.paint_tip(&g, &p);
        #[cfg(target_os = "linux")]
        self.paint_sheet(&g, &p);
        #[cfg(windows)]
        g.end(window::canvas());
        #[cfg(not(windows))]
        g.end(|w, h, pixels| window::present(self.hwnd, w, h, pixels));
    }

    pub fn add_hit(&mut self, r: Rect, hit: Hit) {
        self.hits.push((r, hit));
    }

    /// Hover and press glow behind anything clickable.
    pub fn glow(&self, g: &Gfx, p: &Palette, r: Rect, radius: f32, hit: &Hit) {
        let (over, down) = (self.hovers.get(hit), self.presses.get(hit));
        if over > 0.0 {
            g.fill(r, radius, faded(p.hover, over));
        }
        if down > 0.0 {
            g.fill(r, radius, faded(p.press, down));
        }
    }

    fn icon_button(&mut self, g: &Gfx, p: &Palette, r: Rect, glyph: &str, hit: Hit, on: bool, lit: bool) {
        if lit {
            g.fill(r, 9.0, p.accent.alpha(0.18));
        }
        let mut color = if lit { p.accent } else { p.text };
        let mut at = r;
        if on {
            self.glow(g, p, r, 9.0, &hit);
            // The symbol sinks a little while pressed.
            at = r.offset(0.0, self.presses.get(&hit));
            color = color.mix(p.accent, self.hovers.get(&hit) * 0.6);
        } else {
            color = p.faint;
        }
        g.text(glyph, at, Font::Icon, color, Align::Center);
        // Disabled buttons still take the click, so it can't move the window.
        self.add_hit(r, if on { hit } else { Hit::Shield });
    }

    // ---- tabs --------------------------------------------------------------

    fn paint_tabs(&mut self, g: &Gfx, p: &Palette) {
        // Tabs that don't fit scroll below the edges.
        let (left, room) = (self.tab_scroll.value(), self.tab_room());
        let strip = Rect::new(GAP, 0.0, room, TITLE);
        g.push_clip(strip, 0.0);
        let pill = Rect::new(self.tab_pill.0.value() - left, 8.0, self.tab_pill.1.value(), TITLE - 12.0).inset_xy(2.0, 0.0);
        g.fill(pill, 10.0, p.card);
        g.stroke(pill, 10.0, p.edge, 1.0);
        g.fill(Rect::new(pill.x + 14.0, pill.bottom() - 2.5, pill.w - 28.0, 2.5), 1.2, p.accent.alpha(0.9));

        let mut end = GAP;
        for i in 0..self.tabs.len() {
            let t = &self.tabs[i];
            let (id, active) = (t.id, i == self.active);
            let r = Rect::new(t.x.value() - left, 8.0, t.w.value(), TITLE - 12.0).inset_xy(2.0, 0.0);
            end = f32::max(end, r.right());
            if r.w < 24.0 || r.right() < strip.x || r.x > strip.right() {
                continue;
            }
            let title = t.title();
            let hit = Hit::Tab(id);
            let over = self.hovers.get(&hit).max(self.hovers.get(&Hit::TabClose(id)));
            if !active && over > 0.0 {
                g.fill(r, 10.0, faded(p.hover, over));
            }
            if self.drop_hit.as_ref() == Some(&hit) {
                g.stroke(r, 10.0, p.accent, 1.5);
            }
            g.folder(Rect::new(r.x + 10.0, r.y + 7.0, 18.0, 18.0), p, p.accent, over);
            let color = if active { p.text } else { p.dim };
            let font = if active { Font::Strong } else { Font::Body };
            g.text(&title, Rect::new(r.x + 34.0, r.y, r.w - 62.0, r.h), font, color, Align::Left);
            let visible = |r: Rect| {
                let x = r.x.max(strip.x);
                Rect::new(x, r.y, (r.right().min(strip.right()) - x).max(0.0), r.h)
            };
            self.add_hit(visible(r), hit);
            if r.w > 70.0 && (active || over > 0.0) {
                let c = Rect::new(r.right() - 27.0, r.y + 5.0, 22.0, 22.0);
                let close = Hit::TabClose(id);
                self.glow(g, p, c, 7.0, &close);
                let show = if active { 1.0 } else { over };
                g.text("\u{E8BB}", c, Font::IconSmall, faded(p.dim, show), Align::Center);
                self.add_hit(visible(c), close);
            }
        }
        g.pop_clip();
        let add = Rect::new(end.min(strip.right()) + 6.0, 9.0, 32.0, 30.0);
        self.icon_button(g, p, add, "\u{E710}", Hit::Button(Cmd::NewTab), true, false);

        let max = if self.settings.maximized { "\u{E923}" } else { "\u{E922}" };
        let buttons = [("\u{E921}", Cmd::Minimize), (max, Cmd::Maximize), ("\u{E8BB}", Cmd::CloseWindow)];
        for (i, (glyph, cmd)) in buttons.into_iter().enumerate() {
            let r = Rect::new(self.size.0 - 46.0 * (3 - i) as f32, 0.0, 46.0, 32.0);
            let hit = Hit::Button(cmd);
            let over = self.hovers.get(&hit);
            let mut color = p.text;
            if cmd == Cmd::CloseWindow {
                g.fill(r, 0.0, Color::hex(0xC42B1C).alpha(over));
                color = color.mix(WHITE, over);
            } else {
                g.fill(r, 0.0, faded(p.hover, over));
            }
            g.text(glyph, r, Font::IconSmall, color, Align::Center);
            self.add_hit(r, hit);
        }
    }


    // ---- toolbar -----------------------------------------------------------

    fn paint_toolbar(&mut self, g: &Gfx, p: &Palette) {
        let y = TITLE + 5.0;
        let (width, h) = (self.size.0, 34.0);
        let tab = self.tab();
        let nav = [
            ("\u{E72B}", Cmd::Back, !tab.back.is_empty()),
            ("\u{E72A}", Cmd::Forward, !tab.forward.is_empty()),
            ("\u{E74A}", Cmd::Up, !tab.is_pc()),
            ("\u{E72C}", Cmd::Refresh, true),
        ];
        let pc = tab.is_pc();
        let mut x = GAP;
        for (glyph, cmd, on) in nav {
            self.icon_button(g, p, Rect::new(x, y, 36.0, h), glyph, Hit::Button(cmd), on, false);
            x += 38.0;
        }

        // Right-hand side, from the edge inwards.
        let mut right = width - GAP;
        let grid = self.tab().grid;
        let buttons = [
            ("\u{E712}", Cmd::MoreMenu, true, false),
            ("\u{E8A0}", Cmd::Preview, true, self.settings.preview),
            (if grid { "\u{E8FD}" } else { "\u{F0E2}" }, Cmd::ToggleView, !pc, false),
            ("\u{E710}", Cmd::NewMenu, !pc, false),
        ];
        for (glyph, cmd, on, lit) in buttons {
            right -= 36.0;
            self.icon_button(g, p, Rect::new(right, y, 36.0, h), glyph, Hit::Button(cmd), on, lit);
            right -= 2.0;
        }
        right -= 4.0;

        // The search box grows while it is being used.
        let wide = self.shows.get(&"search");
        let search_w = (190.0 + 70.0 * wide).min(width * 0.26);
        let search = Rect::new(right - search_w, y, search_w, h);
        self.paint_field_box(g, p, search, SEARCH, wide);
        g.text("\u{E721}", Rect::new(search.x + 4.0, search.y, 30.0, h), Font::Icon, p.dim.mix(p.accent, wide), Align::Center);
        let text = Rect::new(search.x + 34.0, search.y, search.w - 62.0, h);
        self.add_hit(search, Hit::Field(SEARCH));
        self.paint_field(g, p, text, SEARCH, "Search");
        if !self.fields[SEARCH].is_empty() {
            let c = Rect::new(search.right() - 28.0, search.y + 6.0, 22.0, 22.0);
            self.glow(g, p, c, 7.0, &Hit::Button(Cmd::ClearSearch));
            g.text("\u{E8BB}", c, Font::IconSmall, p.dim, Align::Center);
            self.add_hit(c, Hit::Button(Cmd::ClearSearch));
        }

        let bar = Rect::new(x + 4.0, y, search.x - x - 12.0, h);
        let editing = self.shows.get(&"address");
        self.paint_field_box(g, p, bar, ADDRESS, editing);
        self.add_hit(bar, Hit::Field(ADDRESS));
        if self.focus == Focus::Field(ADDRESS) {
            self.paint_field(g, p, bar.inset_xy(14.0, 0.0), ADDRESS, "Type a folder path");
        } else {
            self.paint_crumbs(g, p, bar);
        }
    }

    fn paint_field_box(&self, g: &Gfx, p: &Palette, r: Rect, field: usize, active: f32) {
        g.fill(r, 11.0, p.card);
        g.fill(r, 11.0, faded(p.hover, self.hovers.get(&Hit::Field(field)) * 0.6));
        g.stroke(r, 11.0, p.edge.mix(p.accent, active), 1.0 + active * 0.5);
    }

    fn paint_crumbs(&mut self, g: &Gfx, p: &Palette, bar: Rect) {
        let path = self.tab().path.clone();
        let mut parts: Vec<(String, PathBuf)> = path
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .map(|a| {
                let label = match a.file_name() {
                    Some(n) => n.to_string_lossy().into_owned(),
                    None => a.to_string_lossy().trim_end_matches('\\').to_string(),
                };
                (label, a.to_path_buf())
            })
            .collect();
        parts.push((PC.into(), PathBuf::new()));
        // `parts` runs from the open folder outwards: keep as many as fit.
        let mut room = bar.w - 44.0;
        let mut shown = Vec::new();
        for (i, (label, path)) in parts.into_iter().enumerate() {
            let w = (g.measure(&label, if i == 0 { Font::Strong } else { Font::Body }) + 16.0).min(220.0);
            if i > 0 && w + 14.0 > room {
                // One last step for everything that didn't fit.
                shown.push(("\u{2026}".to_string(), path, 26.0));
                break;
            }
            room -= w + 14.0;
            shown.push((label, path, w));
        }
        let mut x = bar.x + 7.0;
        let n = shown.len();
        for (i, (label, path, w)) in shown.into_iter().rev().enumerate() {
            let last = i == n - 1;
            let r = Rect::new(x, bar.y + 4.0, w.min(bar.right() - x - 6.0), bar.h - 8.0);
            let hit = Hit::Crumb(path);
            self.glow(g, p, r, 8.0, &hit);
            if self.drop_hit.as_ref() == Some(&hit) {
                g.stroke(r, 8.0, p.accent, 1.5);
            }
            let (font, color) = if last { (Font::Strong, p.text) } else { (Font::Body, p.dim) };
            g.text(&label, r, font, color, Align::Center);
            self.add_hit(r, hit);
            x += w;
            if !last {
                g.text("\u{E76C}", Rect::new(x, bar.y, 14.0, bar.h), Font::IconSmall, p.faint, Align::Center);
                x += 14.0;
            }
        }
    }

    /// The text, selection and caret of a text field.
    fn paint_field(&mut self, g: &Gfx, p: &Palette, r: Rect, i: usize, hint: &str) {
        self.field_rects[i] = r;
        let input = &self.fields[i];
        let focused = self.focus == Focus::Field(i);
        if input.is_empty() {
            g.text(hint, r, Font::Body, p.dim, Align::Left);
        }
        let text = input.text();
        let at = |n: usize| g.measure(&input.prefix(n), Font::Body);
        let caret = at(input.caret());
        let full = g.measure(&text, Font::Body);
        // Keep the caret in sight when the text is longer than the box.
        let mut scroll = if focused { self.field_scroll[i] } else { 0.0 };
        scroll = scroll.min((full + 2.0 - r.w).max(0.0)).min(caret).max(caret + 2.0 - r.w).max(0.0);
        if !focused {
            scroll = 0.0;
        }
        g.push_clip(Rect::new(r.x - 1.0, r.y, r.w + 2.0, r.h), 0.0);
        let mid = r.y + r.h / 2.0;
        if focused {
            let (a, b) = input.selection();
            if a != b {
                let (a, b) = (at(a), at(b));
                g.fill(Rect::new(r.x + a - scroll, mid - 9.0, b - a, 18.0), 3.0, p.accent.alpha(0.35));
            }
        }
        g.text(&text, Rect::new(r.x - scroll, r.y, full + 40.0, r.h), Font::Body, p.text, Align::Left);
        if focused && self.caret_on {
            g.fill(Rect::new(r.x + caret - scroll, mid - 8.5, 1.5, 17.0), 0.0, p.accent);
        }
        g.pop_clip();
        self.field_scroll[i] = scroll;
    }

    // ---- sidebar -----------------------------------------------------------

    /// One of the folders leading to the open one. `branch` clips it while the
    /// list opens or closes.
    fn paint_branch(&mut self, g: &Gfx, p: &Palette, i: usize, r: Rect, branch: Rect, area: Rect) {
        let hit = Hit::Side(i);
        let over = self.hovers.get(&hit);
        g.push_clip(branch, 0.0);
        self.glow(g, p, r, 8.0, &hit);
        if self.side_focused() == Some(i) || self.drop_hit.as_ref() == Some(&hit) {
            g.stroke(r.inset(0.5), 8.0, p.accent, 1.5);
        }
        let s = &self.side[i];
        let active = s.path == self.tab().path;
        let tint = p.dim.mix(p.accent, if active { 1.0 } else { over });
        g.text(s.glyph, Rect::new(r.x + 4.0, r.y, 20.0, r.h), Font::IconSmall, tint, Align::Center);
        let font = if active { Font::Strong } else { Font::Body };
        let color = if active { p.text } else { p.text.mix(p.dim, 0.35) };
        g.text(&s.label, Rect::new(r.x + 29.0, r.y, r.w - 35.0, r.h), font, color, Align::Left);
        g.pop_clip();
        // Only what is visible can be clicked.
        let bottom = r.bottom().min(branch.bottom());
        let r = Rect::new(r.x, r.y, r.w, bottom - r.y);
        if area.intersects(&r) {
            self.add_hit(r, hit);
        }
    }

    fn paint_sidebar(&mut self, g: &Gfx, p: &Palette) {
        let top = TITLE + TOOLBAR;
        let area = Rect::new(0.0, top, SIDEBAR + 2.0, self.size.1 - top - 4.0);
        g.push_clip(area, 0.0);
        let shift = -self.side_scroll.value();
        let shown = self.shows.get(&"side");
        if shown > 0.0 {
            let r = Rect::new(GAP, self.side_pill.value() + shift, SIDEBAR - GAP, self.side_pill_h.value());
            g.fill(r, 10.0, faded(p.card, shown));
            g.stroke(r, 10.0, faded(p.edge, shown), 1.0);
            g.fill(Rect::new(r.x + 1.0, r.center().1 - 8.0, 3.0, 16.0), 1.5, p.accent.alpha(shown));
        }
        let open = self.tab().path.clone();
        let rects = self.side_rects(self.tree.value());
        let mut branch = Rect::new(0.0, 0.0, 0.0, 0.0);
        for (i, r) in rects.into_iter().enumerate() {
            let r = r.offset(0.0, shift);
            let s = &self.side[i];
            if s.depth > 0 {
                if s.depth == 1 {
                    branch = Rect::new(0.0, r.y, SIDEBAR + 2.0, self.tree.value());
                }
                if r.y < branch.bottom() - 1.0 {
                    self.paint_branch(g, p, i, r, branch, area);
                }
                continue;
            }
            if s.gap {
                let up = if s.title.is_empty() { 9.0 } else { 9.0 + SIDE_TITLE };
                g.fill(Rect::new(r.x + 12.0, r.y - up, r.w - 24.0, 1.0), 0.0, p.line);
                let title = Rect::new(r.x + 14.0, r.y - SIDE_TITLE - 2.0, r.w - 28.0, SIDE_TITLE);
                g.text(s.title, title, Font::Small, p.dim, Align::Left);
            }
            let hit = Hit::Side(i);
            self.glow(g, p, r, 10.0, &hit);
            if self.side_focused() == Some(i) || self.drop_hit.as_ref() == Some(&hit) {
                g.stroke(r.inset(0.5), 10.0, p.accent, 1.5);
            }
            let active = s.path == open && s.kind != SideKind::Quick;
            let tint = p.dim.mix(p.accent, if active { 1.0 } else { self.hovers.get(&hit) });
            let lean = self.hovers.get(&hit) * 1.5;
            g.text(s.glyph, Rect::new(r.x + 8.0 + lean, r.y, 30.0, r.h.min(40.0)), Font::Icon, tint, Align::Center);
            let font = if active { Font::Strong } else { Font::Body };
            let color = if active { p.text } else { p.text.mix(p.dim, 0.35) };
            let mut text = Rect::new(r.x + 44.0, r.y, r.w - 52.0, r.h);
            let arrow = self.side.get(i + 1).is_some_and(|n| n.depth > 0);
            if arrow {
                text.w -= 18.0;
            }
            if let Some((total, free)) = s.space {
                text = Rect::new(text.x, r.y + 5.0, text.w, 20.0);
                let size = format!("{} free of {}", model::short_size(free), model::short_size(total));
                g.text(&size, Rect::new(text.x, r.y + 24.0, r.right() - text.x - 2.0, 16.0), Font::Small, p.dim, Align::Left);
                let used = 1.0 - free as f32 / total as f32;
                let bar = Rect::new(text.x, r.bottom() - 9.0, r.w - 58.0, 3.0);
                g.fill(bar, 1.5, p.line);
                let fill = if used > 0.92 { p.danger } else { p.accent };
                g.fill(Rect::new(bar.x, bar.y, (bar.w * used).max(3.0), 3.0), 1.5, fill.alpha(0.85));
            }
            g.text(&s.label, text, font, color, Align::Left);
            if area.intersects(&r) {
                self.add_hit(r, hit);
                if arrow {
                    let hit = Hit::SideTree;
                    let r = Rect::new(r.right() - 28.0, text.center().1 - 12.0, 24.0, 24.0);
                    self.glow(g, p, r, 7.0, &hit);
                    let glyph = if self.settings.tree { "\u{E70D}" } else { "\u{E76C}" };
                    g.text(glyph, r, Font::IconSmall, p.dim, Align::Center);
                    self.add_hit(r, hit);
                }
            }
        }
        g.pop_clip();
        // Rows scrolled under the toolbar must not take its clicks.
        self.hits.push((Rect::new(0.0, TITLE, SIDEBAR, TOOLBAR), Hit::Shield));
    }

    // ---- the files ---------------------------------------------------------

    fn paint_card(&mut self, g: &Gfx, p: &Palette) {
        let card = self.card();
        if card.w < 40.0 {
            return;
        }
        g.shadow(card, 14.0, 10.0, BLACK.alpha(if p.dark { 0.20 } else { 0.07 }));
        g.fill(card, 14.0, p.card);
        g.stroke(card, 14.0, p.edge, 1.0);
        if self.drop_hit == Some(Hit::Blank) {
            g.stroke(card.inset(1.0), 13.0, p.accent, 2.0);
        }
        let geo = self.geometry();
        self.add_hit(card, Hit::Blank);
        if geo.list {
            self.paint_header(g, p, card);
        }

        g.push_clip(geo.view, 0.0);
        // A freshly opened folder glides in.
        let t = self.enter.value();
        let moving = t < 1.0;
        if moving {
            let (dx, dy) = self.enter_from;
            g.push_fade(t, dx * (1.0 - t), dy * (1.0 - t), 1.0, geo.view.center());
        }
        let scroll = self.tab().scroll.value();
        let count = self.tab().shown.len();
        let (folding, slide) = (self.fold.0, self.fold.1.value());
        let near = slide.abs();
        let heads = geo.heads();
        // Files of an opening group appear from under the next heading.
        let below = heads.get(folding + 1).map_or(geo.cell_at(count).y, |r| r.y) - scroll + slide;
        for row in geo.rows_between(geo.view.y + scroll - near, geo.view.bottom() + scroll + near, count) {
            let group = geo.groups.iter().position(|g| g.rows.contains(&row)).unwrap_or(0);
            let moved = if group > folding { slide } else { 0.0 };
            let cell = geo.cell_at(row).offset(0.0, moved - scroll);
            let opening = slide < 0.0 && group == folding;
            let end = if opening { below.min(geo.view.bottom()) } else { geo.view.bottom() };
            // Only the part inside the list can be clicked.
            let top = cell.y.max(geo.view.y);
            let bottom = cell.bottom().min(end);
            if bottom <= top {
                continue;
            }
            self.add_hit(Rect::new(cell.x, top, cell.w, bottom - top), Hit::Row(row));
            if opening {
                g.push_clip(Rect::new(geo.view.x, geo.view.y, geo.view.w, end - geo.view.y), 0.0);
            }
            self.paint_row(g, p, &geo, row, cell);
            if opening {
                g.pop_clip();
            }
        }
        for (i, r) in heads.into_iter().enumerate() {
            let r = r.offset(0.0, if i > folding { slide } else { 0.0 } - scroll);
            if r.intersects(&geo.view) {
                self.paint_group(g, p, &geo, i, r);
            }
        }
        if count == 0 && geo.groups.is_empty() {
            self.paint_empty(g, p, geo.view);
        }
        if let Some(band) = &self.band {
            let r = band.rect().offset(0.0, -scroll);
            g.fill(r, 5.0, p.accent.alpha(0.16));
            g.stroke(r, 5.0, p.accent.alpha(0.7), 1.0);
        }
        if moving {
            g.pop_fade();
        }
        g.pop_clip();

        self.paint_scrollbar(g, p, geo.view);
        self.paint_footer(g, p, card);
        self.paint_progress(g, p, card);
    }

    fn paint_header(&mut self, g: &Gfx, p: &Palette, card: Rect) {
        let (sort, down) = self.sort_of(self.active);
        let results = self.tab().results;
        for (key, x, w) in self.columns() {
            let hit = Hit::Header(key);
            let r = Rect::new(x, card.y, w, HEADER);
            let glow = if key == SortKey::Name { r.inset_xy(5.0, 4.0) } else { r.inset_xy(2.0, 4.0) };
            self.glow(g, p, glow, 7.0, &hit);
            let label = if key == SortKey::Type && results { "Folder" } else { key.label() };
            let color = if key == sort { p.text } else { p.dim };
            let pad = if key == SortKey::Name { 50.0 } else { 10.0 };
            let align = if key.is_number() { Align::Right } else { Align::Left };
            let text = Rect::new(x + pad, card.y, w - pad - 10.0, HEADER);
            g.text(label, text, Font::Small, color, align);
            if key == sort {
                let glyph = if down { "\u{E70D}" } else { "\u{E70E}" };
                let tw = g.measure(label, Font::Small);
                let gx = if align == Align::Right { text.right() - tw - 18.0 } else { text.x + tw + 4.0 };
                g.text(glyph, Rect::new(gx, card.y, 14.0, HEADER), Font::IconSmall, p.accent, Align::Center);
            }
            self.add_hit(r, hit);
        }
        for (key, x, _) in self.columns() {
            if key == SortKey::Name {
                continue;
            }
            let hit = Hit::Resize(key);
            let over = self.hovers.get(&hit);
            let line = Rect::new(x - 0.5, card.y + 10.0, 1.0 + over, HEADER - 20.0);
            g.fill(line, 0.0, p.line.mix(p.accent, over));
            self.add_hit(Rect::new(x - 4.0, card.y, 8.0, HEADER), hit);
        }
        g.fill(Rect::new(card.x + 12.0, card.y + HEADER - 1.0, card.w - 24.0, 1.0), 0.0, p.line);
    }

    fn paint_row(&mut self, g: &Gfx, p: &Palette, geo: &Geometry, row: usize, cell: Rect) {
        let active = self.active;
        let index = self.tab().shown[row];
        let label = self.label_of(active, index);
        let hit = Hit::Row(row);
        let (name, dir, hidden, selected, size, modified, ext, folder, cloud, song) = {
            let t = self.tab();
            let e = &t.entries[index];
            let name = e.wide().clone();
            let selected = t.selected.contains(&name);
            (name, e.is_dir(), e.is_hidden(), selected, e.size, e.modified, e.extension(), e.folder_part(), e.is_cloud_only(), e.song.clone())
        };
        self.selects.set(name.clone(), selected);
        let pick = self.selects.get(&name);
        let over = self.hovers.get(&hit);
        let path = self.tab().path_at(row).unwrap_or_default();

        let (tile, radius) = if geo.list {
            (cell.inset_xy(6.0, 1.0), 8.0)
        } else {
            (cell.inset(4.0), 12.0)
        };
        if self.tab().is_pc() {
            g.fill(tile, 12.0, p.card);
            g.stroke(tile, 12.0, p.edge, 1.0);
        }
        if over > 0.0 {
            g.fill(tile, radius, faded(p.hover, over));
        }
        if pick > 0.0 {
            g.fill(tile, radius, faded(p.select, pick));
            g.stroke(tile, radius, p.accent.alpha(0.45 * pick), 1.0);
        }
        if self.drop_hit.as_ref() == Some(&hit) {
            g.fill(tile, radius, p.accent.alpha(0.18));
            g.stroke(tile, radius, p.accent, 1.5);
        }
        if self.focus == Focus::List && self.tab().focus == Some(row) && !selected {
            g.stroke(tile, radius, p.faint, 1.0);
        }

        let dimmed = if hidden || self.cut.contains(&path) { 0.5 } else { 1.0 };
        let text = p.text.alpha(p.text.a * dimmed);
        let renaming = self.rename.as_ref().is_some_and(|r| r.name == name);

        if self.tab().is_pc() {
            return self.paint_drive(g, p, tile, index, &label, over);
        }
        if geo.list {
            let icon = Rect::new(cell.x + 18.0, cell.y + (cell.h - 20.0) / 2.0, 20.0, 20.0);
            self.paint_icon(g, p, icon, &path, dir, &ext, modified, cloud, dimmed, over);
            for (key, x, w) in self.columns() {
                let value = match key {
                    SortKey::Name if renaming => {
                        self.paint_rename(g, p, Rect::new(x + 44.0, cell.y + 3.0, w - 54.0, cell.h - 6.0));
                        continue;
                    }
                    SortKey::Name => {
                        let r = Rect::new(x + 50.0, cell.y, w - 60.0, cell.h);
                        g.text(&label, r, Font::Body, text, Align::Left);
                        continue;
                    }
                    SortKey::Modified => model::format_time(modified),
                    SortKey::Type if self.tab().results => {
                        if folder.is_empty() { "This folder".into() } else { folder.clone() }
                    }
                    SortKey::Type => self.kind(&ext, dir).label.clone(),
                    SortKey::Size if dir => continue,
                    SortKey::Size => model::format_size(size),
                    _ => match (&song, key) {
                        (Some(s), SortKey::Track) if s.track > 0 => s.track.to_string(),
                        (Some(s), SortKey::Title) => s.title.clone(),
                        (Some(s), SortKey::Artist) => s.artist.clone(),
                        (Some(s), SortKey::Album) => s.album.clone(),
                        (Some(s), SortKey::Length) => s.length(),
                        _ => continue,
                    },
                };
                let (r, align) = if key.is_number() {
                    (Rect::new(x, cell.y, w - 10.0, cell.h), Align::Right)
                } else {
                    (Rect::new(x + 10.0, cell.y, w - 16.0, cell.h), Align::Left)
                };
                g.text(&value, r, Font::Small, p.dim.alpha(p.dim.a * dimmed), align);
            }
            return;
        }
        let zoom = self.settings.zoom as f32;
        // Tiles lift slightly under the pointer.
        let lift = over * 2.0;
        let icon = Rect::new(cell.x + (cell.w - zoom) / 2.0, cell.y + 10.0 - lift, zoom, zoom);
        self.paint_icon(g, p, icon, &path, dir, &ext, modified, cloud, dimmed, over);
        let name = Rect::new(cell.x + 10.0, icon.bottom() + lift + 6.0, cell.w - 20.0, 34.0);
        if renaming {
            self.paint_rename(g, p, Rect::new(cell.x + 6.0, name.y - 2.0, cell.w - 12.0, 28.0));
        } else if g.measure(&label, Font::Body) <= name.w {
            g.text(&label, Rect { h: 18.0, ..name }, Font::Body, text, Align::Center);
        } else {
            g.text(&label, name, Font::Wrap, text, Align::Center);
        }
    }

    fn paint_rename(&mut self, g: &Gfx, p: &Palette, r: Rect) {
        g.fill(r, 7.0, p.menu);
        g.stroke(r, 7.0, p.accent, 1.5);
        self.add_hit(r, Hit::Field(RENAME));
        self.paint_field(g, p, r.inset_xy(7.0, 0.0), RENAME, "Name");
    }

    fn paint_drive(&mut self, g: &Gfx, p: &Palette, r: Rect, index: usize, label: &str, over: f32) {
        let Some(d) = self.tab().entries[index].drive.as_ref().map(|d| (d.total, d.free)) else { return };
        let tint = p.accent;
        let glyph = Rect::new(r.x + 10.0, r.y + 12.0 - over * 1.5, 48.0, r.h - 24.0);
        g.text("\u{EDA2}", glyph, Font::IconBig, tint, Align::Center);
        let x = r.x + 66.0;
        let w = r.w - 82.0;
        g.text(label, Rect::new(x, r.y + 14.0, w, 20.0), Font::Strong, p.text, Align::Left);
        let (total, free) = d;
        if total == 0 {
            g.text("Not ready", Rect::new(x, r.y + 38.0, w, 18.0), Font::Small, p.dim, Align::Left);
            return;
        }
        let used = 1.0 - free as f32 / total as f32;
        let bar = Rect::new(x, r.y + 42.0, w, 6.0);
        g.fill(bar, 3.0, p.line);
        let c = if used > 0.92 { p.danger } else { tint };
        // The bar fills up as the page opens.
        let grown = (bar.w * used * self.enter.value()).max(6.0);
        g.gradient(Rect::new(bar.x, bar.y, grown, 6.0), 3.0, c.alpha(0.7), c, false);
        let text = format!("{} free of {}", model::format_size(free), model::format_size(total));
        g.text(&text, Rect::new(x, r.y + 54.0, w, 18.0), Font::Small, p.dim, Align::Left);
    }

    /// A thumbnail if there is one, else the file's icon, else a plain sheet.
    #[allow(clippy::too_many_arguments)]
    fn paint_icon(&mut self, g: &Gfx, p: &Palette, r: Rect, path: &PathBuf, dir: bool, ext: &str, modified: u64, cloud: bool, dimmed: f32, over: f32) {
        if dir {
            return g.folder(r, p, p.accent.alpha(dimmed), over);
        }
        let px = (r.w * self.scale).round() as u32;
        // Asking for a thumbnail would download files that live only online.
        let mut done = false;
        if r.w >= 48.0 && !cloud {
            let key = ImageKey::Thumb { path: path.clone(), modified, px };
            if let Some((image, age)) = self.images.get(&key, path) {
                let fit = fit(r, image.width() as f32, image.height() as f32);
                let alpha = (age / 0.2).min(1.0);
                self.fading_images |= alpha < 1.0;
                g.shadow(fit, 6.0, 5.0, BLACK.alpha(0.18 * alpha));
                g.image(image, fit, 6.0, alpha * dimmed);
                done = true;
            } else if !self.images.failed(&key) {
                return paint_sheet(g, p, r, 0.5);
            }
        }
        if done {
            return;
        }
        // Programs and shortcuts have their own icon; the rest share by type.
        #[cfg(target_os = "linux")]
        let own = matches!(ext, "desktop" | "") && shell::is_local(path);
        #[cfg(windows)]
        let own = matches!(ext, "exe" | "lnk" | "ico" | "url" | "scr" | "msi" | "appref-ms") && shell::is_local(path);
        let key = if own {
            ImageKey::Icon { path: path.clone(), px }
        } else {
            ImageKey::Kind { ext: ext.to_string(), px }
        };
        match self.images.get(&key, path) {
            Some((image, age)) => {
                let alpha = (age / 0.15).min(1.0);
                self.fading_images |= alpha < 1.0;
                let fit = fit(r, image.width() as f32, image.height() as f32);
                g.image(image, fit, 0.0, alpha * dimmed);
            }
            None => paint_sheet(g, p, r, dimmed),
        }
    }

    fn paint_empty(&mut self, g: &Gfx, p: &Palette, v: Rect) {
        let t = self.tab();
        if t.loading.is_some() || t.searching.is_some() {
            return;
        }
        let (glyph, title, text) = if let Some(e) = &t.error {
            ("\u{E72E}", "This folder can't be opened".to_string(), e.clone())
        } else if t.results {
            ("\u{E721}", format!("Nothing found for \u{201C}{}\u{201D}", t.filter), "Try part of the name, or search from a higher folder.".into())
        } else if !t.filter.is_empty() {
            ("\u{E721}", "No match in this folder".to_string(), "Press Enter to search the folders inside it too.".into())
        } else {
            ("\u{E8B7}", "This folder is empty".to_string(), "Drop files here, or use + to create something.".into())
        };
        let (cx, cy) = v.center();
        let halo = Rect::new(cx - 36.0, cy - 86.0, 72.0, 72.0);
        g.fill(halo, 24.0, p.accent.alpha(0.12));
        g.text(glyph, halo, Font::IconBig, p.accent, Align::Center);
        g.text(&title, Rect::new(v.x + 20.0, cy, v.w - 40.0, 30.0), Font::Title, p.text, Align::Center);
        g.text(&text, Rect::new(v.x + 20.0, cy + 32.0, v.w - 40.0, 22.0), Font::Body, p.dim, Align::Center);
    }

    fn paint_scrollbar(&mut self, g: &Gfx, p: &Palette, v: Rect) {
        let Some(t) = self.scroll_thumb() else { return };
        let track = Rect::new(v.right() - 14.0, v.y, 14.0, v.h);
        self.add_hit(track, Hit::Track);
        self.add_hit(Rect::new(track.x, t.y, 14.0, t.h), Hit::Thumb);
        // Slim until the pointer is near.
        let over = self.hovers.get(&Hit::Thumb).max(self.hovers.get(&Hit::Track));
        let w = 3.0 + 4.0 * over;
        let r = Rect::new(v.right() - 5.0 - w, t.y, w, t.h);
        g.fill(r, w / 2.0, p.dim.alpha(0.35 + 0.3 * over));
    }

    /// A group's heading: click it to collapse or open the group.
    fn paint_group(&mut self, g: &Gfx, p: &Palette, geo: &Geometry, i: usize, r: Rect) {
        let group = &geo.groups[i];
        let hit = Hit::Group(i);
        let row = r.inset_xy(6.0, 2.0);
        self.glow(g, p, row, 8.0, &hit);
        let open = !group.rows.is_empty();
        let tint = p.dim.mix(p.accent, self.hovers.get(&hit));
        let glyph = if open { "\u{E70D}" } else { "\u{E76C}" };
        g.text(glyph, Rect::new(row.x + 6.0, row.y, 20.0, row.h), Font::IconSmall, tint, Align::Center);
        let x = row.x + 32.0;
        let room = row.right() - x - 60.0;
        g.text(&group.label, Rect::new(x, row.y, room, row.h), Font::Strong, p.text, Align::Left);
        let w = g.measure(&group.label, Font::Strong).min(room);
        g.text(&group.total.to_string(), Rect::new(x + w + 8.0, row.y, 50.0, row.h), Font::Small, p.dim, Align::Left);
        let line = x + w + 62.0;
        g.fill(Rect::new(line, row.center().1, (row.right() - 14.0 - line).max(0.0), 1.0), 0.0, p.line);
        let top = r.y.max(geo.view.y);
        self.add_hit(Rect::new(r.x, top, r.w, r.bottom().min(geo.view.bottom()) - top), hit);
    }

    fn paint_footer(&mut self, g: &Gfx, p: &Palette, card: Rect) {
        let y = card.bottom() - FOOTER;
        g.fill(Rect::new(card.x + 12.0, y, card.w - 24.0, 1.0), 0.0, p.line);
        let t = self.tab();
        let mut text = if t.results {
            let more = if t.searching.is_some() { "Searching\u{2026} " } else { "" };
            format!("{more}{} found", count(t.count()))
        } else if t.is_pc() && t.shown.len() == 1 {
            "1 drive".into()
        } else if t.is_pc() {
            format!("{} drives", t.shown.len())
        } else {
            count(t.count())
        };
        if !t.selected.is_empty() {
            text += &format!("   \u{2022}   {} selected", t.selected.len());
            if self.selection_info.0 > 0 {
                text += &format!(", {}", model::format_size(self.selection_info.1));
            }
        }
        let r = Rect::new(card.x + 18.0, y, card.w - 36.0, FOOTER);
        g.text(&text, r, Font::Small, p.dim, Align::Left);
        let free = t.free.map_or(String::new(), |f| format!("{} free", model::format_size(f)));
        g.text(&free, r, Font::Small, p.dim, Align::Right);
        self.footer = (g.measure(&text, Font::Small), g.measure(&free, Font::Small));
    }

    /// A light that sweeps along the top while loading or searching.
    fn paint_progress(&mut self, g: &Gfx, p: &Palette, card: Rect) {
        let t = self.tab();
        let slow = t.loading.is_some_and(|s| s.elapsed().as_millis() > 150);
        if !slow && t.searching.is_none() {
            return;
        }
        thread_local!(static START: Instant = Instant::now());
        let phase = START.with(|s| (s.elapsed().as_secs_f32() * 0.8).fract());
        let w = card.w * 0.3;
        let x = card.x - w + (card.w + w) * phase;
        g.push_clip(card.inset_xy(14.0, 0.0), 0.0);
        g.gradient(Rect::new(x, card.y, w / 2.0, 2.5), 0.0, p.accent.alpha(0.0), p.accent, false);
        g.gradient(Rect::new(x + w / 2.0, card.y, w / 2.0, 2.5), 0.0, p.accent, p.accent.alpha(0.0), false);
        g.pop_clip();
    }

    // ---- preview -----------------------------------------------------------

    fn paint_preview(&mut self, g: &Gfx, p: &Palette) {
        let open = self.preview_width();
        if open < 2.0 {
            return;
        }
        let shown = (open / (PREVIEW + GAP)).clamp(0.0, 1.0);
        let card = self.card();
        let r = Rect::new(card.right() + GAP, card.y, PREVIEW, card.h);
        self.add_hit(r, Hit::Shield);
        if shown < 1.0 {
            g.push_fade(shown, 0.0, 0.0, 1.0, r.center());
        }
        g.fill(r, 14.0, p.card);
        g.stroke(r, 14.0, p.edge, 1.0);
        self.paint_details(g, p, r);
        if shown < 1.0 {
            g.pop_fade();
        }
    }

    fn paint_details(&mut self, g: &Gfx, p: &Palette, r: Rect) {
        let rows = self.tab().selected.len();
        let one = if rows == 1 {
            let t = self.tab();
            // The focused row is nearly always the selected one.
            let focused = t.focus.filter(|&f| t.entry(f).is_some_and(|e| t.selected.contains(e.wide())));
            focused.or_else(|| self.selected_rows().first().copied())
        } else {
            None
        };
        let art = Rect::new(r.x + 32.0, r.y + 24.0, 200.0, 200.0);
        let mut lines: Vec<(&str, String)> = Vec::new();
        let title;
        if let Some(row) = one {
            let active = self.active;
            let index = self.tab().shown[row];
            title = self.label_of(active, index);
            let (dir, ext, size, modified, drive, folder, cloud) = {
                let e = &self.tab().entries[index];
                (e.is_dir(), e.extension(), e.size, e.modified, e.drive.as_ref().map(|d| (d.total, d.free)), e.folder_part(), e.is_cloud_only())
            };
            let path = self.tab().path_at(row).unwrap_or_default();
            if let Some((total, free)) = drive {
                g.text("\u{EDA2}", art, Font::IconBig, p.accent, Align::Center);
                lines.push(("Size", model::format_size(total)));
                lines.push(("Free", model::format_size(free)));
            } else {
                let art = if dir { art.inset(24.0) } else { art };
                self.paint_icon(g, p, art, &path, dir, &ext, modified, cloud, 1.0, 0.0);
                lines.push(("Type", self.kind(&ext, dir).label.clone()));
                if !dir {
                    lines.push(("Size", model::format_size(size)));
                }
                lines.push(("Modified", model::format_time(modified)));
                if !folder.is_empty() {
                    lines.push(("Folder", folder));
                }
            }
        } else {
            g.folder(art.inset(24.0), p, p.accent, if rows > 1 { 1.0 } else { 0.0 });
            if rows > 1 {
                title = format!("{} selected", count(rows));
                lines.push(("Files", self.selection_info.0.to_string()));
                lines.push(("Size", model::format_size(self.selection_info.1)));
            } else {
                title = self.tab().title();
                lines.push(("Contains", count(self.tab().count())));
                if let Some(free) = self.tab().free {
                    lines.push(("Free space", model::format_size(free)));
                }
            }
        }
        let text = Rect::new(r.x + 20.0, art.bottom() + 16.0, r.w - 40.0, 36.0);
        g.text(&title, text, Font::Wrap, p.text, Align::Center);
        let mut y = text.bottom() + 12.0;
        g.fill(Rect::new(r.x + 20.0, y, r.w - 40.0, 1.0), 0.0, p.line);
        y += 10.0;
        for (label, value) in lines {
            if y + 26.0 > r.bottom() - 8.0 {
                break;
            }
            g.text(label, Rect::new(r.x + 20.0, y, 76.0, 26.0), Font::Small, p.dim, Align::Left);
            g.text(&value, Rect::new(r.x + 96.0, y, r.w - 116.0, 26.0), Font::Small, p.text, Align::Right);
            y += 26.0;
        }
    }

    // ---- things that float above -------------------------------------------

    /// What can be done with the selection, in the bottom line.
    fn paint_dock(&mut self, g: &Gfx, p: &Palette) {
        let t = self.tab();
        let picked = t.selected.len();
        let busy = self.band.is_some() || self.rename.is_some();
        let paste = picked == 0 && !t.is_pc() && !t.results && shell::clipboard_has_files();
        let on = !t.is_pc() && !busy && (picked > 0 || paste);
        self.shows.set("dock", on);
        let shown = self.shows.get(&"dock");
        if shown <= 0.0 {
            return;
        }
        let card = self.card();
        // While fading out it stays as it was.
        if on {
            let mut buttons = vec![];
            if picked > 0 {
                buttons.push(("\u{E8E5}", "Open", Cmd::Open));
                buttons.push(("\u{E8C6}", "Cut", Cmd::Cut));
                buttons.push(("\u{E8C8}", "Copy", Cmd::Copy));
                if picked == 1 {
                    buttons.push(("\u{E8AC}", "Rename", Cmd::Rename));
                }
                buttons.push(("\u{E74D}", "Delete", Cmd::Delete));
            } else {
                buttons.push(("\u{E77F}", "Paste here", Cmd::Paste));
            }
            let widths = buttons.iter().map(|b| g.measure(b.1, Font::Small) + 40.0).collect();
            // Between the texts on both sides.
            let (left, right) = (self.footer.0 + 32.0, card.w - self.footer.1 - 32.0);
            self.dock = Dock::new(buttons, widths, card.w, left, right);
        }
        let Dock { buttons, x, labels } = self.dock.clone();
        let mut x = card.x + x;
        if shown < 1.0 {
            g.push_fade(shown, 0.0, 0.0, 1.0, card.center());
        }
        for (glyph, label, cmd, w) in buttons {
            let b = Rect::new(x, card.bottom() - FOOTER + 4.0, w, FOOTER - 8.0);
            x += w;
            let hit = Hit::Dock(cmd);
            self.glow(g, p, b, 8.0, &hit);
            let over = self.hovers.get(&hit);
            let accent = if cmd == Cmd::Delete { p.danger } else { p.accent };
            g.text(glyph, Rect::new(b.x + 5.0, b.y, 24.0, b.h), Font::Icon, p.text.mix(accent, over), Align::Center);
            if labels {
                g.text(label, Rect::new(b.x + 31.0, b.y, b.w - 33.0, b.h), Font::Small, p.text, Align::Left);
            }
            if on {
                self.add_hit(b, hit);
            }
        }
        if shown < 1.0 {
            g.pop_fade();
        }
    }

    /// How far a ZIP file is, with a button to stop.
    fn paint_job(&mut self, g: &Gfx, p: &Palette) {
        let Some((text, part)) = self.job.as_ref().and_then(|j| Some((j.text.clone(), j.part?))) else { return };
        let w = 380.0f32.min(self.size.0 - 40.0);
        let r = Rect::new((self.size.0 - w) / 2.0, TITLE + TOOLBAR + 10.0, w, 52.0);
        g.shadow(r, 14.0, 14.0, BLACK.alpha(if p.dark { 0.35 } else { 0.16 }));
        g.pane(g.glass(r, 14.0, p).as_ref(), r, 14.0, p);
        self.add_hit(r, Hit::Shield);
        g.text(&text, Rect::new(r.x + 16.0, r.y + 6.0, r.w - 116.0, 26.0), Font::Body, p.text, Align::Left);
        let done = format!("{}%", part / 10);
        g.text(&done, Rect::new(r.right() - 96.0, r.y + 6.0, 44.0, 26.0), Font::Small, p.dim, Align::Right);
        let bar = Rect::new(r.x + 16.0, r.bottom() - 14.0, r.w - 68.0, 4.0);
        g.fill(bar, 2.0, p.line);
        g.fill(Rect::new(bar.x, bar.y, (bar.w * part as f32 / 1000.0).max(4.0), 4.0), 2.0, p.accent);
        let b = Rect::new(r.right() - 42.0, r.y + 10.0, 32.0, 32.0);
        let hit = Hit::Dock(Cmd::StopZip);
        self.glow(g, p, b, 16.0, &hit);
        g.text("\u{E711}", b, Font::IconSmall, p.text, Align::Center);
        self.add_hit(b, hit);
    }

    fn paint_toast(&mut self, g: &Gfx, p: &Palette) {
        let shown = self.shows.get(&"toast");
        let Some((text, problem)) = self.toast.clone().filter(|_| shown > 0.0) else { return };
        let w = (g.measure(&text, Font::Body) + 58.0).min(self.size.0 - 40.0);
        let below = if self.job.as_ref().is_some_and(|j| j.part.is_some()) { 60.0 } else { 0.0 };
        let r = Rect::new((self.size.0 - w) / 2.0, TITLE + TOOLBAR + 10.0 + below, w, 40.0);
        let glass = g.glass(r, 14.0, p);
        if shown < 1.0 {
            g.push_fade(shown, 0.0, -12.0 * (1.0 - shown), 1.0, r.center());
        }
        g.shadow(r, 14.0, 14.0, BLACK.alpha(if p.dark { 0.35 } else { 0.16 }));
        g.pane(glass.as_ref(), r, 14.0, p);
        let (glyph, c) = if problem { ("\u{E7BA}", p.danger) } else { ("\u{E73E}", p.accent) };
        g.stroke(r, 14.0, c.alpha(0.5), 1.0);
        g.text(glyph, Rect::new(r.x + 10.0, r.y, 28.0, r.h), Font::Icon, c, Align::Center);
        g.text(&text, Rect::new(r.x + 42.0, r.y, r.w - 54.0, r.h), Font::Body, p.text, Align::Left);
        if shown < 1.0 {
            g.pop_fade();
        }
    }

    fn paint_menu(&mut self, g: &Gfx, p: &Palette) {
        let Some(menu) = self.menu.take() else { return };
        let t = self.menu_in.value();
        let r = menu.rect;
        let glass = g.glass(r, 13.0, p);
        if t < 1.0 {
            g.push_fade(t, 0.0, -8.0 * (1.0 - t), 0.97 + 0.03 * t, (r.x, r.y));
        }
        g.shadow(r, 13.0, 18.0, BLACK.alpha(if p.dark { 0.40 } else { 0.20 }));
        g.pane(glass.as_ref(), r, 13.0, p);
        self.add_hit(r, Hit::Shield);
        let mut y = r.y + 6.0;
        for (i, entry) in menu.items.iter().enumerate() {
            let MenuItem::Item { glyph, label, keys, on, checked, .. } = entry else {
                g.fill(Rect::new(r.x + 14.0, y + 4.0, r.w - 28.0, 1.0), 0.0, p.line);
                y += 9.0;
                continue;
            };
            let row = Rect::new(r.x + 6.0, y, r.w - 12.0, 32.0);
            y += 32.0;
            if *on {
                if menu.hover == Some(i) {
                    g.fill(row, 8.0, p.select);
                }
                self.add_hit(row, Hit::Menu(i));
            }
            let (text, soft) = if *on { (p.text, p.dim) } else { (p.faint, p.faint) };
            let mark = if *checked { "\u{E73E}" } else { glyph };
            let tint = if *checked || menu.hover == Some(i) { p.accent } else { soft };
            g.text(mark, Rect::new(row.x + 4.0, row.y, 30.0, row.h), Font::Icon, tint, Align::Center);
            g.text(label, Rect::new(row.x + 40.0, row.y, row.w - 50.0, row.h), Font::Body, text, Align::Left);
            g.text(keys, Rect::new(row.x + 100.0, row.y, row.w - 112.0, row.h), Font::Small, soft, Align::Right);
        }
        if t < 1.0 {
            g.pop_fade();
        }
        self.menu = Some(menu);
    }

    fn paint_tip(&mut self, g: &Gfx, p: &Palette) {
        let shown = self.shows.get(&"tip");
        let Some(hit) = self.tip.clone().filter(|_| shown > 0.0) else { return };
        let Some(text) = self.tip_text(&hit) else { return };
        let Some(over) = self.hits.iter().rev().find(|(_, h)| *h == hit).map(|(r, _)| *r) else { return };
        let w = (g.measure(&text, Font::Small) + 22.0).min(self.size.0 - 16.0);
        let x = (over.x + over.w / 2.0 - w / 2.0).clamp(8.0, (self.size.0 - w - 8.0).max(8.0));
        let y = if over.bottom() + 36.0 < self.size.1 { over.bottom() + 6.0 } else { over.y - 34.0 };
        let r = Rect::new(x, y, w, 28.0);
        let glass = g.glass(r, 9.0, p);
        if shown < 1.0 {
            g.push_fade(shown, 0.0, 4.0 * (1.0 - shown), 1.0, r.center());
        }
        g.shadow(r, 9.0, 8.0, BLACK.alpha(0.25));
        g.pane(glass.as_ref(), r, 9.0, p);
        g.text(&text, r, Font::Small, p.text, Align::Center);
        if shown < 1.0 {
            g.pop_fade();
        }
    }

    fn tip_text(&self, hit: &Hit) -> Option<String> {
        let text = match hit {
            Hit::Button(cmd) => match cmd {
                Cmd::Back => "Back  (Alt+Left)",
                Cmd::Forward => "Forward  (Alt+Right)",
                Cmd::Up => "Up one folder  (Backspace)",
                Cmd::Refresh => "Refresh  (F5)",
                Cmd::NewTab => "New tab  (Ctrl+T)",
                Cmd::NewMenu => "New folder or file",
                Cmd::ToggleView if self.tab().grid => "Show as a list  (Ctrl+1)",
                Cmd::ToggleView => "Show as a grid  (Ctrl+2)",
                Cmd::Preview => "Preview pane  (Alt+P)",
                Cmd::MoreMenu => "View and settings",
                Cmd::ClearSearch => "Clear search",
                _ => return None,
            },
            // Only where there is no room for its name.
            Hit::Dock(cmd) if !self.dock.labels => self.dock.buttons.iter().find(|b| b.2 == *cmd)?.1,
            Hit::Side(i) => {
                let path = &self.side.get(*i)?.path;
                return (!path.as_os_str().is_empty()).then(|| path.display().to_string());
            }
            Hit::Tab(id) => {
                let t = self.tabs.iter().find(|t| t.id == *id)?;
                return (!t.is_pc()).then(|| t.path.display().to_string());
            }
            // Full details for names that don't fit.
            Hit::Row(row) if !self.tab().is_pc() => {
                let e = self.tab().entry(*row)?;
                let g = self.geometry();
                let name = e.file_name();
                let room = if g.list { self.columns().last()?.2 - 60.0 } else { g.cell.0 - 20.0 };
                return (self.gfx.measure(&name, Font::Body) > room).then_some(name);
            }
            _ => return None,
        };
        Some(text.to_string())
    }
}

fn faded(c: Color, by: f32) -> Color {
    c.alpha(c.a * by)
}

/// The largest rectangle of the image's shape that fits in `r`.
fn fit(r: Rect, w: f32, h: f32) -> Rect {
    let s = (r.w / w.max(1.0)).min(r.h / h.max(1.0));
    let (w, h) = (w * s, h * s);
    Rect::new(r.x + (r.w - w) / 2.0, r.y + (r.h - h) / 2.0, w, h)
}

/// Stands in for a file's picture until it has loaded.
fn paint_sheet(g: &Gfx, p: &Palette, r: Rect, strength: f32) {
    let sheet = Rect::new(r.x + r.w * 0.16, r.y + r.h * 0.06, r.w * 0.68, r.h * 0.88);
    let radius = (r.w * 0.08).max(2.0);
    g.fill(sheet, radius, WHITE.alpha(if p.dark { 0.14 } else { 0.7 } * strength));
    g.stroke(sheet, radius, p.faint.alpha(p.faint.a * strength), 1.0);
}

