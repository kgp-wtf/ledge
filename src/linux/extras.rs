//! Parts of the app that Windows brings itself: questions, properties, the
//! choice of programs, and how far a file action is.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::app::*;
use crate::events::keys::*;
use crate::gfx::{Align, Font, Gfx, Rect};
use crate::shell::{self, FileOp};
use crate::theme::{Color, Palette};
use crate::window;

const BLACK: Color = Color::hex(0x000000);

/// A panel in the middle of the window that has to be answered first.
pub struct Sheet {
    title: String,
    lines: Vec<(&'static str, String)>,
    /// The button that goes ahead, and what it does.
    yes: Option<(&'static str, Act)>,
}

pub enum Act {
    Delete(Vec<PathBuf>),
    Open(Vec<PathBuf>),
}

impl App {
    fn show_sheet(&mut self, sheet: Sheet) {
        self.close_menu();
        self.sheet = Some(sheet);
        self.shows.set("tip", false);
        self.redraw();
    }

    pub fn ask_delete(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let title = match &paths[..] {
            [one] => format!("Permanently delete \u{201C}{}\u{201D}?", one.file_name().unwrap_or_default().to_string_lossy()),
            all => format!("Permanently delete {}?", count(all.len())),
        };
        let lines = vec![("", "This can't be undone.".into())];
        self.show_sheet(Sheet { title, lines, yes: Some(("Delete", Act::Delete(paths))) });
    }

    pub fn ask_open(&mut self, paths: Vec<PathBuf>) {
        let title = format!("Open all {} files?", paths.len());
        self.show_sheet(Sheet { title, lines: Vec::new(), yes: Some(("Open", Act::Open(paths))) });
    }

    /// Adding up a big folder can take a moment, so it happens on the side.
    pub fn ask_details(&mut self, path: PathBuf) {
        let window = self.hwnd as isize;
        std::thread::spawn(move || {
            let lines = shell::details(&path);
            let name = path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
            post(window, Event::Details(name.into_owned(), lines));
        });
    }

    pub fn show_details(&mut self, title: String, lines: Vec<(&'static str, String)>) {
        if self.sheet.is_none() {
            self.show_sheet(Sheet { title, lines, yes: None });
        }
    }

    pub fn answer(&mut self, yes: bool) {
        let Some(sheet) = self.sheet.take() else { return };
        self.redraw();
        match sheet.yes {
            Some((_, Act::Delete(paths))) if yes => self.start_op(FileOp::Delete, paths, None, false),
            Some((_, Act::Open(paths))) if yes => self.open_files(paths),
            _ => {}
        }
    }

    /// True while a panel is open, which then gets every key.
    pub fn sheet_key(&mut self, key: u16) -> bool {
        if self.sheet.is_none() {
            return false;
        }
        match key {
            VK_ESCAPE => self.answer(false),
            VK_RETURN => self.answer(true),
            _ => {}
        }
        true
    }

    pub fn paint_sheet(&mut self, g: &Gfx, p: &Palette) {
        let Some(sheet) = self.sheet.take() else { return };
        let all = Rect::new(0.0, 0.0, self.size.0, self.size.1);
        g.fill(all, 0.0, BLACK.alpha(if p.dark { 0.35 } else { 0.18 }));
        self.add_hit(all, Hit::Shield);
        let w = 420.0f32.min(self.size.0 - 40.0);
        let h = 48.0 + sheet.lines.len() as f32 * 26.0 + 64.0;
        let r = Rect::new((self.size.0 - w) / 2.0, ((self.size.1 - h) / 2.0).max(8.0), w, h);
        let glass = g.glass(r, 14.0, p);
        g.shadow(r, 14.0, 18.0, BLACK.alpha(if p.dark { 0.40 } else { 0.20 }));
        g.pane(glass.as_ref(), r, 14.0, p);
        g.text(&sheet.title, Rect::new(r.x + 20.0, r.y + 12.0, r.w - 40.0, 28.0), Font::Strong, p.text, Align::Left);
        let mut y = r.y + 46.0;
        for (label, value) in &sheet.lines {
            if label.is_empty() {
                g.text(value, Rect::new(r.x + 20.0, y, r.w - 40.0, 26.0), Font::Body, p.dim, Align::Left);
            } else {
                g.text(label, Rect::new(r.x + 20.0, y, 96.0, 26.0), Font::Small, p.dim, Align::Left);
                g.text(value, Rect::new(r.x + 116.0, y, r.w - 136.0, 26.0), Font::Small, p.text, Align::Left);
            }
            y += 26.0;
        }
        let mut right = r.right() - 16.0;
        let close = if sheet.yes.is_some() { "Cancel" } else { "Close" };
        for (label, cmd) in [Some((close, Cmd::No)), sheet.yes.as_ref().map(|y| (y.0, Cmd::Yes))].into_iter().flatten() {
            let b = Rect::new(right - 96.0, r.bottom() - 48.0, 96.0, 32.0);
            right = b.x - 8.0;
            let hit = Hit::Dock(cmd);
            let danger = matches!(sheet.yes, Some((_, Act::Delete(_)))) && cmd == Cmd::Yes;
            g.fill(b, 8.0, p.hover);
            g.stroke(b, 8.0, if danger { p.danger } else { p.edge }, 1.0);
            self.glow(g, p, b, 8.0, &hit);
            g.text(label, b, Font::Body, if danger { p.danger } else { p.text }, Align::Center);
            self.add_hit(b, hit);
        }
        self.sheet = Some(sheet);
    }

    // ---- choosing a program ------------------------------------------------

    pub fn open_with(&mut self, path: PathBuf) {
        self.apps = shell::apps_for(&path);
        if self.apps.is_empty() {
            return self.say("No installed app opens this kind of file", true);
        }
        self.apps.truncate(12);
        let items = self.apps.iter().enumerate().map(|(i, a)| item("", &a.name, "", Cmd::App(i))).collect();
        self.open_menu(items, self.mouse, Some(path));
    }

    pub fn open_in(&mut self, app: usize, path: PathBuf) {
        let Some(app) = self.apps.get(app) else { return };
        if !shell::open_with(&app.id, &[path]) {
            let text = format!("Couldn't start {}.", app.name);
            self.say(&text, true);
        }
    }

    // ---- progress ----------------------------------------------------------

    /// Shows how far an action is once it has taken a moment.
    pub fn follow_op(&mut self, op: FileOp, files: usize) {
        if self.job.is_some() {
            return;
        }
        let verb = match op {
            FileOp::Copy => "Copying",
            FileOp::Move => "Moving",
            FileOp::Recycle | FileOp::Delete => "Deleting",
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { text: format!("{verb} {}", count(files)), part: None, stop });
        self.following = true;
        window::set_timer(self.hwnd, TIMER_OP, 250);
    }

    pub fn follow_tick(&mut self) {
        if !self.following {
            return window::kill_timer(self.hwnd, TIMER_OP);
        }
        let Some(job) = &mut self.job else { return };
        if job.stop.load(Ordering::Relaxed) {
            shell::cancel();
        }
        let part = shell::progress();
        if part.is_some() && part != job.part {
            job.part = part;
            self.redraw();
        }
    }

    pub fn follow_done(&mut self) {
        if std::mem::take(&mut self.following) {
            window::kill_timer(self.hwnd, TIMER_OP);
            self.job = None;
            self.redraw();
        }
    }
}
