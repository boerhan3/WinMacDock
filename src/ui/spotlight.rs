//! Spotlight: a centered search bar. It finds apps, files (through the
//! Windows Search index), Windows Settings pages and arithmetic, and offers
//! a web search.

use std::collections::HashMap;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Cmd, Ctx};
use crate::render::anim::{lerp, Spring};
use crate::render::gfx::Surface;
use crate::util::{lp_y, rect, rgba};
use crate::win::apps;
use crate::win::glass::Glass;
use crate::win::icons;
use crate::win::search::{self, FileHit, FileSearch};

pub const ICON_CONSUMER: u8 = 2;
const MAX_ROWS: usize = 8;
/// Icon keys at or above this belong to files (below: app indices).
const FILE_KEYS: usize = 1 << 24;

#[derive(Clone, PartialEq)]
enum Hit {
    App(usize),
    /// The expression's value.
    Calc(f64),
    /// Index into `search::SETTINGS`.
    Setting(usize),
    /// Index into `files`.
    File(usize),
    Web,
}

pub struct Spotlight {
    glass: Glass,
    pub hwnd: HWND,
    surf: Option<Surface>,
    results: Vec<Hit>,
    icons: HashMap<usize, Option<ID2D1Bitmap>>,
    query: String,
    selected: usize,
    /// The user moved the highlight themselves since the last keystroke.
    chosen: bool,
    /// Where the pointer last was; the window growing under a still
    /// pointer must not move the highlight.
    pointer: Option<isize>,
    open: Spring,
    /// Animated height of the result list in pixels.
    list_h: Spring,
    pub visible: bool,
    closing: bool,
    dirty: bool,
    win_h: i32,
    generation: u32,
    finder: FileSearch,
    /// Id of the newest file search sent, and the files found for the
    /// query it belongs to, each with its icon key.
    search_id: u32,
    files: Vec<(FileHit, usize)>,
    files_for: String,
    next_file_key: usize,
}

fn tint(dark: bool) -> u32 {
    if dark { 0xA0_24_22_22 } else { 0xB0_F2_F2_F2 }
}

impl Spotlight {
    pub fn new(cx: &Ctx) -> Self {
        let glass = Glass::new(tint(cx.dark));
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP, Some(glass.hwnd));
        Self {
            glass,
            hwnd,
            surf: None,
            results: Vec::new(),
            icons: HashMap::new(),
            query: String::new(),
            selected: 0,
            chosen: false,
            pointer: None,
            open: Spring::new(0.0, 420.0, 38.0),
            list_h: Spring::new(0.0, 480.0, 42.0),
            visible: false,
            closing: false,
            dirty: false,
            win_h: 0,
            generation: 0,
            finder: FileSearch::new(cx.main),
            search_id: 0,
            files: Vec::new(),
            files_for: String::new(),
            next_file_key: FILE_KEYS,
        }
    }

    /// Bar x, y, width, bar height, row height — all in screen pixels.
    fn geometry(cx: &Ctx) -> (i32, i32, i32, f32, f32) {
        let s = cx.s;
        let w = (680.0 * s).min(cx.sw as f32 - 40.0) as i32;
        ((cx.sw - w) / 2, (cx.sh as f32 * 0.2) as i32, w, 56.0 * s, 44.0 * s)
    }

    fn max_height(cx: &Ctx) -> i32 {
        let (_, _, _, bar, row) = Self::geometry(cx);
        (bar + row * MAX_ROWS as f32 + 10.0 * cx.s).ceil() as i32
    }

    pub fn toggle(&mut self, cx: &mut Ctx) {
        if self.visible && !self.closing {
            self.close(cx);
        } else {
            self.show(cx);
        }
    }

    fn show(&mut self, cx: &mut Ctx) {
        cx.request_apps();
        self.query.clear();
        self.results.clear();
        self.files.clear();
        self.files_for.clear();
        self.icons.clear();
        self.generation = self.generation.wrapping_add(1);
        self.selected = 0;
        self.chosen = false;
        self.pointer = None;
        self.list_h.snap(0.0);
        let (x, y, w, _, _) = Self::geometry(cx);
        let max_h = Self::max_height(cx);
        if self.surf.is_none() {
            self.surf = Surface::new(&cx.gfx, self.hwnd, w as u32, max_h as u32).ok();
        }
        self.glass.set_tint(tint(cx.dark));
        self.glass.set_opacity(0.0);
        self.win_h = 0;
        self.place(cx);
        self.glass.show(true);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, x, y, w, max_h, SWP_NOACTIVATE | SWP_NOZORDER);
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        if cx.touch {
            crate::win::touch::show_keyboard();
        }
        self.visible = true;
        self.closing = false;
        if !cx.animate {
            self.open.snap(1.0);
        }
        self.open.set(1.0);
        self.dirty = true;
    }

    /// Size the glass to the bar plus the (animated) result list.
    fn place(&mut self, cx: &Ctx) {
        let (x, y, w, bar, _) = Self::geometry(cx);
        let extra = if self.list_h.v > 1.0 { self.list_h.v + 8.0 * cx.s } else { 0.0 };
        let h = (bar + extra).round() as i32;
        if h != self.win_h {
            self.win_h = h;
            self.glass.set_rect(x, y, w, h, (16.0 * cx.s) as i32);
        }
    }

    pub fn close(&mut self, cx: &Ctx) {
        if !self.visible || self.closing {
            return;
        }
        crate::win::touch::hide_keyboard();
        self.closing = true;
        self.open.set(0.0);
        if !cx.animate {
            self.open.snap(0.0);
        }
        self.dirty = true;
    }

    fn hide(&mut self) {
        self.visible = false;
        self.closing = false;
        self.glass.show(false);
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.surf = None;
        self.icons.clear();
        self.files.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// The shared app list was replaced; cached indices are stale.
    pub fn apps_changed(&mut self, cx: &Ctx) {
        self.icons.retain(|&k, _| k >= FILE_KEYS);
        if self.visible {
            self.rebuild(cx, true);
        }
    }

    /// A background icon load finished.
    pub fn icon_ready(&mut self, generation: u32, index: usize, bmp: Option<ID2D1Bitmap>) {
        if generation == self.generation && self.visible {
            self.icons.insert(index, bmp);
            self.dirty = true;
        }
    }

    /// The file search finished (see `search::WM_APP_FILES`).
    pub fn files_ready(&mut self, cx: &Ctx) {
        let Some((id, hits)) = FileSearch::take() else { return };
        if id != self.search_id || !self.visible {
            return;
        }
        self.files = hits
            .into_iter()
            .map(|h| {
                self.next_file_key += 1;
                (h, self.next_file_key)
            })
            .collect();
        self.files_for = self.query.trim().to_lowercase();
        self.rebuild(cx, false);
    }

    /// The query changed: rebuild what can be found at once, and ask for files.
    fn search(&mut self, cx: &Ctx) {
        self.search_id = self.search_id.wrapping_add(1);
        self.finder.find(self.search_id, self.query.trim());
        self.rebuild(cx, true);
    }

    fn rebuild(&mut self, cx: &Ctx, reset_selection: bool) {
        let q = self.query.trim().to_lowercase();
        let before = self.results.get(self.selected).cloned();
        self.results.clear();
        if !q.is_empty() {
            if let Some(v) = search::calc(&q) {
                self.results.push(Hit::Calc(v));
            }
            // Files found for an earlier query would be misleading.
            let files: Vec<usize> = if self.files_for == q { (0..self.files.len()).collect() } else { Vec::new() };
            let settings = search::settings(&q, 2);
            let mut scored: Vec<(i32, usize)> = cx.apps.iter().enumerate().filter_map(|(i, a)| apps::score(&q, &a.lower).map(|s| (s, i))).collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0));
            // Apps whose name contains the words come first; apps that only
            // match letter by letter ("wifi" in "Windows Software Development
            // Kit") come after settings and files.
            let (strong, weak): (Vec<_>, Vec<_>) = scored.into_iter().partition(|(s, _)| *s > 100);
            let room = MAX_ROWS - self.results.len() - 1;
            let app_rows = room.saturating_sub(settings.len() + files.len().min(3)).max(room.min(3));
            self.results.extend(strong.into_iter().take(app_rows).map(|(_, i)| Hit::App(i)));
            self.results.extend(settings.into_iter().map(Hit::Setting));
            let left = MAX_ROWS.saturating_sub(self.results.len() + 1);
            self.results.extend(files.into_iter().take(left).map(Hit::File));
            let left = MAX_ROWS.saturating_sub(self.results.len() + 1);
            self.results.extend(weak.into_iter().take(left).map(|(_, i)| Hit::App(i)));
            self.results.truncate(MAX_ROWS - 1);
            self.results.push(Hit::Web);
        }
        // Keep the row the user picked when results only grew; otherwise
        // the top hit, also when files arrive after the web row stood alone.
        self.chosen &= !reset_selection;
        self.selected = match (self.chosen, before) {
            (true, Some(b)) => self.results.iter().position(|r| *r == b).unwrap_or(0),
            _ => 0,
        };
        let (_, _, _, _, row) = Self::geometry(cx);
        self.list_h.set(self.results.len() as f32 * row);
        if !cx.animate {
            self.list_h.snap(self.results.len() as f32 * row);
        }
        self.dirty = true;
    }

    fn launch(&mut self, cx: &mut Ctx) {
        let Some(hit) = self.results.get(self.selected).cloned() else { return };
        match hit {
            Hit::App(ai) => cx.cmds.push(Cmd::Open(cx.apps[ai].launch.clone())),
            // Enter copies the result, ready to paste.
            Hit::Calc(v) => crate::util::set_clipboard(&search::format_number(v).replace(',', "")),
            Hit::Setting(i) => cx.cmds.push(Cmd::Launch(search::SETTINGS[i].2.into())),
            Hit::File(i) => {
                if let Some((f, _)) = self.files.get(i) {
                    cx.cmds.push(Cmd::Launch(f.path.clone()));
                }
            }
            Hit::Web => cx.cmds.push(Cmd::Launch(format!("https://www.google.com/search?q={}", search::url_encode(self.query.trim())))),
        }
        self.close(cx);
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        match msg {
            WM_KEYDOWN => {
                match wp.0 as u16 {
                    k if k == VK_ESCAPE.0 => self.close(cx),
                    k if k == VK_RETURN.0 => self.launch(cx),
                    k if k == VK_DOWN.0 && !self.results.is_empty() => {
                        self.selected = (self.selected + 1) % self.results.len();
                        self.chosen = true;
                        self.dirty = true;
                    }
                    k if k == VK_UP.0 && !self.results.is_empty() => {
                        self.selected = (self.selected + self.results.len() - 1) % self.results.len();
                        self.chosen = true;
                        self.dirty = true;
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_CHAR => {
                match char::from_u32(wp.0 as u32) {
                    Some('\u{8}') => {
                        self.query.pop();
                        self.search(cx);
                    }
                    Some(c) if !c.is_control() => {
                        self.query.push(c);
                        self.search(cx);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE | WM_LBUTTONUP => {
                if msg == WM_MOUSEMOVE {
                    let first = self.pointer.is_none();
                    if self.pointer.replace(lp.0) == Some(lp.0) || first {
                        return Some(LRESULT(0));
                    }
                }
                let (_, _, _, bar, row) = Self::geometry(cx);
                let y = lp_y(lp) as f32 - bar - 4.0 * cx.s;
                if y >= 0.0 {
                    let i = (y / row) as usize;
                    if i < self.results.len() {
                        if self.selected != i {
                            self.selected = i;
                            self.chosen = true;
                            self.dirty = true;
                        }
                        if msg == WM_LBUTTONUP {
                            self.launch(cx);
                        }
                    }
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    self.close(cx);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    pub fn needs_frame(&self) -> bool {
        self.visible && (self.dirty || self.open.active() || self.list_h.active())
    }

    /// Icon key and what to load it from, for hits that show a picture.
    fn icon_source<'a>(&'a self, cx: &'a Ctx, hit: &Hit) -> Option<(usize, &'a str)> {
        match hit {
            Hit::App(ai) => Some((*ai, cx.apps[*ai].launch.as_str())),
            Hit::File(i) => self.files.get(*i).map(|(f, key)| (*key, f.path.as_str())),
            _ => None,
        }
    }

    pub fn frame(&mut self, cx: &mut Ctx, dt: f32) {
        if !self.visible {
            return;
        }
        self.dirty = false;
        self.open.tick(dt);
        self.list_h.tick(dt);
        if self.closing && self.open.v < 0.02 {
            self.hide();
            return;
        }
        let t = self.open.v.clamp(0.0, 1.0);
        self.glass.set_opacity(t);
        self.place(cx);

        let s = cx.s;
        let (_, _, w, bar, row) = Self::geometry(cx);
        let w = w as f32;
        let icon_px = (30.0 * s).ceil() as i32;
        let wanted: Vec<(usize, String)> = self.results.iter().filter_map(|h| self.icon_source(cx, h)).map(|(k, n)| (k, n.to_string())).collect();
        for (key, name) in wanted {
            if !self.icons.contains_key(&key) {
                self.icons.insert(key, None);
                cx.icon_loader.request(icons::icon_id(ICON_CONSUMER, self.generation, key), &name, icon_px);
            }
        }
        let Some(surf) = &self.surf else { return };
        let dark = cx.dark;
        let ink = move |a: f32| if dark { rgba(1.0, 1.0, 1.0, a * t) } else { rgba(0.0, 0.0, 0.0, a * t) };

        surf.begin(&cx.gfx);
        cx.gfx.set_scale(lerp(0.96, 1.0, t), w / 2.0, bar / 2.0);
        let total_h = self.win_h as f32;
        cx.gfx.stroke_rrect(rect(0.5, 0.5, w - 1.0, total_h - 1.0), 16.0 * s, 1.0, rgba(1.0, 1.0, 1.0, 0.2 * t));
        cx.gfx.glyph('\u{E721}', 20.0 * s, rect(10.0 * s, 0.0, 44.0 * s, bar), ink(0.6));
        let text_r = rect(56.0 * s, 0.0, w - 72.0 * s, bar);
        if self.query.is_empty() {
            cx.gfx.text("Spotlight Search", 22.0 * s, 300, text_r, -1, ink(0.35));
        } else {
            cx.gfx.text(&self.query, 22.0 * s, 300, text_r, -1, ink(0.95));
            let caret_x = text_r.left + cx.gfx.text_width(&self.query, 22.0 * s, 300) + 2.0 * s;
            cx.gfx.line(caret_x, bar * 0.28, caret_x, bar * 0.72, 1.5 * s, rgba(0.04, 0.52, 1.0, t));
        }

        // Results, revealed as the list height animates.
        let visible_h = self.list_h.v;
        if visible_h > 1.0 {
            cx.gfx.line(14.0 * s, bar, w - 14.0 * s, bar, 1.0, ink(0.12));
        }
        let query = self.query.trim().to_string();
        for (i, hit) in self.results.iter().enumerate() {
            let top = bar + 4.0 * s + i as f32 * row;
            let reveal = ((visible_h - i as f32 * row) / row).clamp(0.0, 1.0);
            if reveal <= 0.0 {
                break;
            }
            let hot = i == self.selected;
            if hot {
                cx.gfx.fill_rrect(rect(8.0 * s, top, w - 16.0 * s, row), 8.0 * s, rgba(0.04, 0.52, 1.0, 0.9 * t * reveal));
            }
            let isz = 30.0 * s;
            let ir = rect(18.0 * s, top + (row - isz) / 2.0, isz, isz);
            let main_c = if hot { rgba(1.0, 1.0, 1.0, t * reveal) } else { ink(0.92 * reveal) };
            let dim_c = if hot { rgba(1.0, 1.0, 1.0, 0.75 * t * reveal) } else { ink(0.5 * reveal) };
            let glyph = |cx: &mut Ctx, g: char| {
                let tile = if hot { rgba(1.0, 1.0, 1.0, 0.22 * t * reveal) } else { ink(0.1 * reveal) };
                cx.gfx.fill_rrect(ir, 7.0 * s, tile);
                cx.gfx.glyph(g, 16.0 * s, ir, main_c);
            };
            let (title, detail, kind): (String, Option<String>, &str) = match hit {
                Hit::App(ai) => (cx.apps[*ai].name.clone(), None, "Application"),
                Hit::Calc(v) => (format!("= {}", search::format_number(*v)), Some(query.clone()), "Calculator · Enter copies"),
                Hit::Setting(si) => (search::SETTINGS[*si].0.to_string(), None, "Settings"),
                Hit::File(fi) => match self.files.get(*fi) {
                    Some((f, _)) => {
                        let parent = f.path.rsplit_once('\\').map(|(p, _)| p.to_string()).unwrap_or_default();
                        (f.name.clone(), Some(parent), if f.folder { "Folder" } else { "Document" })
                    }
                    None => continue,
                },
                Hit::Web => (format!("Search the web for “{query}”"), None, "Web"),
            };
            match self.icon_source(cx, hit) {
                Some((key, _)) => {
                    if let Some(Some(bmp)) = self.icons.get(&key) {
                        cx.gfx.bitmap(bmp, ir, t * reveal);
                    }
                }
                None => match hit {
                    Hit::Calc(_) => glyph(cx, '\u{E8EF}'),
                    Hit::Setting(_) => glyph(cx, '\u{E713}'),
                    _ => glyph(cx, '\u{E774}'),
                },
            }
            let kind_w = cx.gfx.text_width(kind, 11.5 * s, 400) + 16.0 * s;
            cx.gfx.text(kind, 11.5 * s, 400, rect(w - kind_w - 14.0 * s, top, kind_w, row), 1, dim_c);
            let text_w = w - 60.0 * s - kind_w - 24.0 * s;
            match detail {
                Some(d) => {
                    cx.gfx.text(&title, 14.5 * s, 400, rect(60.0 * s, top + 3.0 * s, text_w, row / 2.0), -1, main_c);
                    cx.gfx.text(&d, 11.5 * s, 400, rect(60.0 * s, top + row / 2.0 - 1.0 * s, text_w, row / 2.0 - 3.0 * s), -1, dim_c);
                }
                None => cx.gfx.text(&title, 15.0 * s, 400, rect(60.0 * s, top, text_w, row), -1, main_c),
            }
        }
        cx.gfx.reset_transform();
        surf.end(&cx.gfx);
    }
}
