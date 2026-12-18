//! Launchpad: a full-screen launcher. Its first page opens with the apps the
//! user pinned (drag to rearrange, drop one on another for a folder) and
//! what was used lately; every installed app follows in pages. Typing
//! filters. The window's surface exists only while it is open.

mod layout;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Cmd, Ctx};
use crate::config::{self, LaunchpadCfg};
use crate::render::anim::{lerp, Spring};
use crate::render::gfx::Surface;
use crate::util::{lp_x, lp_y, rect, rgba};
use crate::win::apps;
use crate::win::glass::Glass;
use crate::win::icons;
use crate::win::recent;
use layout::Layout;

pub const ICON_CONSUMER: u8 = 1;
const FOLDER_COLS: usize = 5;
/// Recommendations shown at most, and how many of them may be files.
const REC_MAX: usize = 6;
const REC_FILES: usize = 3;

/// The evenly spaced grid that `shown` is laid out in.
#[derive(Clone, Copy)]
struct Grid {
    left: f32,
    top: f32,
    cell_w: f32,
    cell_h: f32,
    icon: f32,
    rows: usize,
    lay: Layout,
}

impl Grid {
    fn per_page(&self) -> usize {
        (self.lay.cols * self.rows).max(1)
    }

    /// Icon corner of slot `i` on its page at its resting position.
    fn slot(&self, i: usize) -> (f32, f32) {
        self.lay.cell(i % self.per_page(), self.top)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    /// Pinned, recommended, and every app in pages.
    Home,
    /// All pinned entries, in pages ("Show all").
    Pins,
    Search,
}

/// Something on the screen that opens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sel {
    /// Index into `shown`.
    Grid(usize),
    Rec(usize),
    /// Index into `all`.
    App(usize),
}

enum Hit {
    Item(Sel),
    PinsToggle,
    HiddenToggle,
    User,
    Power,
    Dot(usize),
    Search,
}

/// A recommendation: an app or a file used lately.
struct Rec {
    name: String,
    detail: String,
    target: String,
    file: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Entry {
    /// Index into `cx.apps`.
    App(usize),
    Folder(u32),
}

/// Left button is down on an icon; becomes a drag once the pointer moves.
struct Press {
    start: (f32, f32),
    /// Pointer offset from the icon's top-left corner.
    grab: (f32, f32),
    /// Index into `shown` (main grid) or into the open folder's apps.
    idx: usize,
    in_folder: bool,
}

struct Drag {
    /// Config key of the dragged item (launch string or `folder:<id>`).
    key: String,
    entry: Entry,
    /// Rearranging inside this open folder.
    in_folder: Option<u32>,
    pos: (f32, f32),
    grab: (f32, f32),
    /// Slot under the pointer and whether it is over the icon's centre,
    /// with the time it got there (moves wait for the pointer to settle).
    cand: Option<(usize, bool)>,
    since: Instant,
    /// Where the pointer was when it last stopped moving; rearranging waits
    /// for the pointer to rest, so passing over a gap on the way to an icon
    /// does not shuffle the grid.
    still: (f32, f32),
    /// Icon highlighted as a folder target.
    merge: Option<usize>,
    /// Pointer resting at a screen side to flip pages.
    edge: Option<(i32, Instant)>,
}

struct OpenFolder {
    id: u32,
    anim: Spring,
    closing: bool,
    renaming: bool,
}

/// A finger on the screen: a tap clicks, a flick turns the page, holding
/// still opens the menu, and holding then moving drags the icon.
struct Finger {
    start: (f32, f32),
    at: Instant,
    /// None until it moved; then dragging (true) or flicking (false).
    dragging: Option<bool>,
}

pub struct Launchpad {
    glass: Glass,
    pub hwnd: HWND,
    surf: Option<Surface>,
    /// What the grid shows, in order: the pinned entries, or search results.
    shown: Vec<Entry>,
    /// Config keys parallel to `shown`.
    keys: Vec<String>,
    lay: Layout,
    /// How many pinned entries there are (`shown` may hold only the first rows).
    pinned: usize,
    /// "Show all" pinned entries instead of the first rows.
    expanded: bool,
    /// Installed apps listed under "All apps" (indices into `cx.apps`).
    all: Vec<usize>,
    show_hidden: bool,
    recs: Vec<Rec>,
    /// What the recommendations are made from.
    recent_apps: Vec<String>,
    recent_files: Vec<recent::Entry>,
    /// The user's name and recent files, being looked up on a thread.
    lookup: Option<mpsc::Receiver<(String, Vec<recent::Entry>)>>,
    user: String,
    /// What the arrow keys have chosen.
    sel: Option<Sel>,
    /// Folder id -> app indices / config keys of its apps.
    folder_apps: HashMap<u32, Vec<usize>>,
    folder_keys: HashMap<u32, Vec<String>>,
    /// Icons by launch target; `None` while one is being loaded. They are
    /// kept while Launchpad is closed so it opens complete (see `trim`).
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    /// What each icon request made so far was for, by its number.
    asked: Vec<String>,
    hidden_at: Option<Instant>,
    query: String,
    open: Spring,
    page: Spring,
    pub visible: bool,
    closing: bool,
    dirty: bool,
    /// Bumped when `asked` starts over, so older answers are told apart.
    generation: u32,
    /// Icons arrived and are not on screen yet.
    icons_dirty: bool,
    press: Option<Press>,
    drag: Option<Drag>,
    /// Where the left button went down; a release far from it is no click.
    down: (f32, f32),
    folder: Option<OpenFolder>,
    /// Animated positions (x includes the page offset) of grid and folder icons.
    pos: HashMap<Entry, (f32, f32)>,
    fpos: HashMap<usize, (f32, f32)>,
    moving: bool,
    finger: Option<Finger>,
    /// Blurred wallpaper behind everything (made when Launchpad opens).
    backdrop: Option<ID2D1Bitmap>,
}

/// The name on the user's account, or failing that the one they sign in with.
fn user_name() -> String {
    use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameDisplay};
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let ok: bool = unsafe { GetUserNameExW(NameDisplay, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len) }.into();
    let name = if ok { String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]) } else { String::new() };
    let name = name.trim_end_matches('\0').trim().to_string();
    if name.is_empty() {
        std::env::var("USERNAME").unwrap_or_default()
    } else {
        name
    }
}

impl Launchpad {
    pub fn new(cx: &Ctx) -> Self {
        let glass = Glass::new(0x70_14_10_10);
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP, Some(glass.hwnd));
        Self {
            glass,
            hwnd,
            surf: None,
            shown: Vec::new(),
            keys: Vec::new(),
            lay: layout::layout(cx.sw as f32, cx.sh as f32, cx.s, 0, 0),
            pinned: 0,
            expanded: false,
            all: Vec::new(),
            show_hidden: false,
            recs: Vec::new(),
            recent_apps: Vec::new(),
            recent_files: Vec::new(),
            lookup: None,
            user: String::new(),
            sel: None,
            folder_apps: HashMap::new(),
            folder_keys: HashMap::new(),
            icons: HashMap::new(),
            asked: Vec::new(),
            hidden_at: None,
            query: String::new(),
            open: Spring::new(0.0, 260.0, 30.0),
            page: Spring::new(0.0, 220.0, 28.0),
            visible: false,
            closing: false,
            dirty: false,
            generation: 0,
            icons_dirty: false,
            press: None,
            drag: None,
            down: (0.0, 0.0),
            folder: None,
            pos: HashMap::new(),
            fpos: HashMap::new(),
            moving: false,
            finger: None,
            backdrop: None,
        }
    }

    /// Open or close. `recent` are the apps used lately, newest first.
    pub fn toggle(&mut self, cx: &mut Ctx, recent: Vec<String>) {
        if self.visible && !self.closing {
            self.close(cx);
        } else {
            self.show(cx, recent);
        }
    }

    fn show(&mut self, cx: &mut Ctx, recent: Vec<String>) {
        cx.request_apps();
        self.query.clear();
        self.expanded = false;
        self.show_hidden = false;
        self.folder = None;
        self.recent_apps = recent;
        self.recommend(cx);
        // Recent files are read off this thread (a file on a dead network
        // drive must not hold the opening up); the last ones show meanwhile.
        let (tx, rx) = mpsc::channel();
        let want_user = self.user.is_empty();
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let user = if want_user { user_name() } else { String::new() };
            let _ = tx.send((user, recent::files(REC_FILES)));
            CoUninitialize();
        });
        self.lookup = Some(rx);
        self.refilter(cx);
        self.page.snap(0.0);
        self.backdrop = crate::ui::backdrop::wallpaper(cx, cx.sw, cx.sh);
        if self.surf.is_none() {
            self.surf = Surface::new(&cx.gfx, self.hwnd, cx.sw as u32, cx.sh as u32).ok();
        }
        self.glass.set_rect(0, 0, cx.sw, cx.sh, 0);
        self.glass.set_opacity(0.0);
        self.glass.show(true);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, 0, 0, cx.sw, cx.sh, SWP_NOACTIVATE | SWP_NOZORDER);
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.visible = true;
        self.closing = false;
        if !cx.animate {
            self.open.snap(1.0);
        }
        self.open.set(1.0);
        self.dirty = true;
    }

    pub fn close(&mut self, cx: &mut Ctx) {
        if !self.visible || self.closing {
            return;
        }
        crate::win::touch::hide_keyboard();
        self.end_drag(cx, false);
        self.finish_rename(cx);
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
        self.press = None;
        self.drag = None;
        self.folder = None;
        self.glass.show(false);
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        // Give the full-screen surface back. The icons stay for a while, so
        // opening again shows them at once.
        self.surf = None;
        self.backdrop = None;
        self.pos.clear();
        self.fpos.clear();
        self.expanded = false;
        self.show_hidden = false;
        self.query.clear();
        self.sel = None;
        self.lookup = None;
        self.hidden_at = Some(Instant::now());
    }

    /// Called now and then: drop the icons of a Launchpad not opened lately.
    pub fn trim(&mut self) {
        if !self.visible && self.hidden_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(600)) {
            self.hidden_at = None;
            self.icons.clear();
            self.asked.clear();
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Make the recommendations from the recent apps and files.
    fn recommend(&mut self, cx: &Ctx) {
        self.recs.clear();
        let files = self.recent_files.len().min(REC_FILES);
        for t in self.recent_apps.iter().take(REC_MAX - files) {
            let name = match cx.apps.iter().find(|a| a.launch.eq_ignore_ascii_case(t)) {
                Some(a) => a.name.clone(),
                None => icons::display_name(t),
            };
            self.recs.push(Rec { name, detail: "App".into(), target: t.clone(), file: false });
        }
        for f in self.recent_files.iter().take(files) {
            let folder = f.path.rsplit(['\\', '/']).nth(1).unwrap_or_default().to_string();
            self.recs.push(Rec { name: f.name.clone(), detail: folder, target: f.path.clone(), file: true });
        }
    }

    /// The thread started in `show` has the user's name and recent files.
    fn looked_up(&mut self, cx: &Ctx, user: String, files: Vec<recent::Entry>) {
        if !user.is_empty() {
            self.user = user;
        }
        if !files.iter().map(|f| &f.path).eq(self.recent_files.iter().map(|f| &f.path)) {
            self.recent_files = files;
            self.recommend(cx);
            self.rebuild(cx);
        }
        self.dirty = true;
    }

    /// Ask for the icons of the first page, so they are there when Launchpad opens.
    fn preload(&mut self, cx: &Ctx) {
        let per = self.grid().per_page();
        self.request_page_icons(cx, 0..self.shown.len().min(per), 0..1);
    }

    /// Ask the worker thread for the icons of these `shown` entries and of
    /// the installed apps on these pages; they pop in as they arrive.
    fn request_page_icons(&mut self, cx: &Ctx, shown: Range<usize>, pages: Range<usize>) {
        let px = self.lay.icon.ceil() as i32;
        if self.view() == View::Home {
            // First, being few: they are asked for only once Launchpad opens.
            for i in 0..self.recs.len().min(self.lay.rec_room()) {
                let target = self.recs[i].target.clone();
                self.request(cx, &target, px);
            }
        }
        for i in shown {
            match self.shown[i] {
                Entry::App(ai) => self.request_icon(cx, ai, px),
                Entry::Folder(id) => {
                    for ai in self.folder_apps.get(&id).map(|v| v.iter().take(9).copied().collect::<Vec<_>>()).unwrap_or_default() {
                        self.request_icon(cx, ai, px);
                    }
                }
            }
        }
        if self.view() != View::Home {
            return;
        }
        for page in pages {
            for i in self.lay.page_apps(page, self.all.len()) {
                self.request_icon(cx, self.all[i], px);
            }
        }
    }

    /// The shared app list was replaced; cached indices are stale.
    pub fn apps_changed(&mut self, cx: &mut Ctx) {
        if self.visible {
            self.end_drag(cx, false);
        }
        // Same page as before; only the indices behind the icons changed.
        self.rebuild(cx);
        self.pos.clear();
        self.fpos.clear();
        self.preload(cx);
    }

    /// A background icon load finished.
    pub fn icon_ready(&mut self, generation: u32, index: usize, bmp: Option<ID2D1Bitmap>) {
        if generation != self.generation {
            return;
        }
        if let Some(key) = self.asked.get(index) {
            self.icons.insert(key.clone(), bmp);
            self.icons_dirty = self.visible;
        }
    }

    fn view(&self) -> View {
        if !self.query.is_empty() {
            View::Search
        } else if self.expanded {
            View::Pins
        } else {
            View::Home
        }
    }

    /// Rearranging is possible: the pinned entries are shown, unfiltered.
    fn arranging(&self) -> bool {
        self.view() != View::Search
    }

    /// Rebuild what is shown from the config without moving the page.
    fn rebuild(&mut self, cx: &Ctx) {
        let find = |l: &str| cx.apps.iter().position(|a| a.launch.eq_ignore_ascii_case(l));
        let lp = &cx.cfg.launchpad;
        self.folder_apps.clear();
        self.folder_keys.clear();
        for f in &lp.folders {
            let pairs: Vec<(usize, String)> = f.apps.iter().filter_map(|k| find(k).map(|i| (i, k.clone()))).collect();
            self.folder_apps.insert(f.id, pairs.iter().map(|p| p.0).collect());
            self.folder_keys.insert(f.id, pairs.into_iter().map(|p| p.1).collect());
        }
        let mut pins: Vec<(Entry, String)> = Vec::new();
        for k in &lp.apps {
            let e = match LaunchpadCfg::folder_id(k) {
                Some(id) => self.folder_apps.get(&id).filter(|a| !a.is_empty()).map(|_| Entry::Folder(id)),
                None => find(k).map(Entry::App),
            };
            if let Some(e) = e {
                pins.push((e, k.clone()));
            }
        }
        self.pinned = pins.len();
        self.lay = layout::layout(cx.sw as f32, cx.sh as f32, cx.s, pins.len(), self.recs.len());
        self.all = (0..cx.apps.len()).filter(|&i| self.show_hidden || !lp.is_hidden(&cx.apps[i].launch)).collect();
        self.shown.clear();
        self.keys.clear();
        let view = self.view();
        if view == View::Search {
            let q = self.query.to_lowercase();
            let mut scored: Vec<(i32, usize)> = self.all.iter().filter_map(|&i| apps::score(&q, &cx.apps[i].lower).map(|s| (s, i))).collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, i) in scored {
                self.shown.push(Entry::App(i));
                self.keys.push(cx.apps[i].launch.clone());
            }
        } else {
            if view == View::Home {
                // The first rows; "Show all" has the rest.
                pins.truncate(self.lay.pin_rows * self.lay.cols);
            }
            for (e, k) in pins {
                self.shown.push(e);
                self.keys.push(k);
            }
        }
        if self.page.target.round() as usize >= self.pages() {
            self.page.set(self.pages() as f32 - 1.0);
        }
        self.dirty = true;
    }

    /// The view or the query changed: start from the first page.
    fn refilter(&mut self, cx: &Ctx) {
        self.rebuild(cx);
        self.pos.clear();
        self.page.set(0.0);
        // Return opens the best match.
        self.sel = (self.view() == View::Search && !self.shown.is_empty()).then_some(Sel::Grid(0));
    }

    fn pages(&self) -> usize {
        match self.view() {
            View::Home => self.lay.pages(self.all.len()),
            _ => self.shown.len().div_ceil(self.grid().per_page()).max(1),
        }
    }

    fn cur_page(&self) -> usize {
        self.page.target.round().max(0.0) as usize
    }

    fn set_page(&mut self, page: i32) {
        let p = page.clamp(0, self.pages() as i32 - 1);
        self.page.set(p as f32);
        self.sel = None;
        self.dirty = true;
    }

    fn grid(&self) -> Grid {
        let l = self.lay;
        let (top, rows) = match self.view() {
            View::Home => (l.pin_top, l.pin_rows),
            _ => (l.full_top, l.full_rows),
        };
        Grid { left: l.left, top, cell_w: l.cell_w, cell_h: l.cell_h, icon: l.icon, rows, lay: l }
    }

    /// Resting position of grid slot `i` with its page offset.
    fn slot_global(cx: &Ctx, g: &Grid, i: usize) -> (f32, f32) {
        let (x, y) = g.slot(i);
        (x + (i / g.per_page()) as f32 * cx.sw as f32, y)
    }

    /// The pointer is on the icon at this corner, or on its name.
    fn on_icon(&self, (ix, iy): (f32, f32), x: f32, y: f32) -> bool {
        let (s, icon) = (self.lay.s, self.lay.icon);
        let pad = 10.0 * s;
        x >= ix - pad && x < ix + icon + pad && y >= iy - pad && y < iy + icon + 30.0 * s
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        let g = self.grid();
        let (page, per) = (self.cur_page(), g.per_page());
        (page * per..((page + 1) * per).min(self.shown.len())).find(|&i| self.on_icon(g.slot(i), x, y))
    }

    /// Title row of a section whose content starts at `top`, and the link at its right end.
    fn heading(&self, top: f32) -> (D2D_RECT_F, D2D_RECT_F) {
        let (l, s) = (self.lay, self.lay.s);
        let y = top - l.heading;
        (rect(l.left + 16.0 * s, y, l.width - 32.0 * s, l.heading), rect(l.left + l.width - 156.0 * s, y, 140.0 * s, l.heading))
    }

    /// Where "All apps" starts on a page of the home view.
    fn all_top(&self, page: usize) -> f32 {
        if page == 0 {
            self.lay.all_top
        } else {
            self.lay.full_top
        }
    }

    fn user_rect(&self) -> D2D_RECT_F {
        let (l, s) = (self.lay, self.lay.s);
        rect(l.left + 8.0 * s, l.footer - 22.0 * s, 280.0 * s, 44.0 * s)
    }

    fn power_rect(&self) -> D2D_RECT_F {
        let (l, s) = (self.lay, self.lay.s);
        rect(l.left + l.width - 52.0 * s, l.footer - 22.0 * s, 44.0 * s, 44.0 * s)
    }

    /// What is at a point of the screen (folders aside).
    fn hit_at(&self, cx: &Ctx, x: f32, y: f32) -> Option<Hit> {
        let s = cx.s;
        let inside = |r: &D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if (x - cx.sw as f32 / 2.0).abs() < 131.0 * s && y >= 48.0 * s && y < 86.0 * s {
            return Some(Hit::Search);
        }
        if let Some(i) = self.hit(x, y) {
            return Some(Hit::Item(Sel::Grid(i)));
        }
        let (view, page) = (self.view(), self.cur_page());
        if view == View::Home {
            if page == 0 {
                let rec = (0..self.recs.len().min(self.lay.rec_room())).find(|&i| {
                    let (rx, ry, rw, rh) = self.lay.rec(i);
                    inside(&rect(rx, ry, rw, rh))
                });
                if let Some(i) = rec {
                    return Some(Hit::Item(Sel::Rec(i)));
                }
                if self.pinned > self.shown.len() && inside(&self.heading(self.lay.pin_top).1) {
                    return Some(Hit::PinsToggle);
                }
            }
            let app = self.lay.page_apps(page, self.all.len()).find(|&i| {
                let (_, ix, iy) = self.lay.app_place(i);
                self.on_icon((ix, iy), x, y)
            });
            if let Some(i) = app {
                return Some(Hit::Item(Sel::App(i)));
            }
            if !cx.cfg.launchpad.hidden.is_empty() && inside(&self.heading(self.all_top(page)).1) {
                return Some(Hit::HiddenToggle);
            }
        } else if view == View::Pins && inside(&self.heading(self.lay.full_top).1) {
            return Some(Hit::PinsToggle);
        }
        if inside(&self.user_rect()) {
            return Some(Hit::User);
        }
        if inside(&self.power_rect()) {
            return Some(Hit::Power);
        }
        let pages = self.pages();
        let x0 = cx.sw as f32 / 2.0 - (pages as f32 - 1.0) * 9.0 * s;
        (0..pages).find(|&p| (x - (x0 + p as f32 * 18.0 * s)).abs() < 9.0 * s && (y - self.lay.footer).abs() < 12.0 * s).map(Hit::Dot)
    }

    /// Everything the arrow keys can reach on the page in view, with its middle.
    fn cells(&self) -> Vec<(Sel, (f32, f32))> {
        let g = self.grid();
        let (page, per, half) = (self.cur_page(), g.per_page(), g.icon / 2.0);
        let mut out: Vec<(Sel, (f32, f32))> = (page * per..((page + 1) * per).min(self.shown.len()))
            .map(|i| {
                let (x, y) = g.slot(i);
                (Sel::Grid(i), (x + half, y + half))
            })
            .collect();
        if self.view() == View::Home {
            if page == 0 {
                out.extend((0..self.recs.len().min(self.lay.rec_room())).map(|i| {
                    let (x, y, w, h) = self.lay.rec(i);
                    (Sel::Rec(i), (x + w / 2.0, y + h / 2.0))
                }));
            }
            out.extend(self.lay.page_apps(page, self.all.len()).map(|i| {
                let (_, x, y) = self.lay.app_place(i);
                (Sel::App(i), (x + half, y + half))
            }));
        }
        out
    }

    /// An arrow key: move the choice, or turn the page at the end of a row.
    fn move_sel(&mut self, dx: i32, dy: i32) {
        let cells = self.cells();
        let from = self.sel.and_then(|s| cells.iter().find(|c| c.0 == s)).map(|c| c.1);
        let points: Vec<(f32, f32)> = cells.iter().map(|c| c.1).collect();
        match from {
            // Nothing chosen yet: left and right turn pages, as they always did.
            None if dx != 0 => self.set_page(self.cur_page() as i32 + dx),
            None => self.sel = cells.first().map(|c| c.0),
            Some(from) => match layout::neighbour(&points, from, dx, dy) {
                Some(i) => self.sel = Some(cells[i].0),
                None if dx != 0 => {
                    let (before, sel) = (self.cur_page(), self.sel);
                    self.set_page(before as i32 + dx);
                    if self.cur_page() == before {
                        self.sel = sel;
                    } else {
                        let cells = self.cells();
                        self.sel = if dx > 0 { cells.first() } else { cells.last() }.map(|c| c.0);
                    }
                }
                None => {}
            },
        }
        self.dirty = true;
    }

    fn activate(&mut self, cx: &mut Ctx, sel: Sel) {
        match sel {
            Sel::Grid(i) => self.launch(cx, i),
            Sel::Rec(i) => {
                if let Some(r) = self.recs.get(i) {
                    cx.cmds.push(if r.file { Cmd::Launch(r.target.clone()) } else { Cmd::Open(r.target.clone()) });
                    self.close(cx);
                }
            }
            Sel::App(i) => {
                if let Some(&ai) = self.all.get(i) {
                    cx.cmds.push(Cmd::Open(cx.apps[ai].launch.clone()));
                    self.close(cx);
                }
            }
        }
    }

    /// Grid slot under a point while dragging (clamped to the last item)
    /// and whether the point is on that icon itself (not the gap around it).
    fn slot_at(&self, cx: &Ctx, x: f32, y: f32) -> Option<(usize, bool)> {
        if self.shown.is_empty() {
            return None;
        }
        let g = self.grid();
        let (w, cols) = (cx.sw as f32, g.lay.cols);
        if x < g.left || x >= w - g.left || y < g.top || y >= g.top + g.rows as f32 * g.cell_h {
            return None;
        }
        let col = (((x - g.left) / g.cell_w) as usize).min(cols - 1);
        let row = (((y - g.top) / g.cell_h) as usize).min(g.rows.max(1) - 1);
        let raw = self.cur_page() * g.per_page() + row * cols + col;
        let idx = raw.min(self.shown.len() - 1);
        let (ix, iy) = g.slot(idx);
        let (cxp, cyp) = (ix + g.icon / 2.0, iy + g.icon / 2.0);
        // The whole icon is a folder target; only the space between icons rearranges.
        let reach = g.icon * 0.5;
        let on_icon = raw == idx && (x - cxp).abs() < reach && (y - cyp).abs() < reach;
        Some((idx, on_icon))
    }

    // ---- folders ---------------------------------------------------------

    fn folder_layout(&self, cx: &Ctx, n: usize) -> FolderLayout {
        let s = cx.s;
        let g = self.grid();
        let (w, h) = (cx.sw as f32, cx.sh as f32);
        let cols = n.clamp(3, FOLDER_COLS);
        let rows = n.div_ceil(cols).max(1);
        let cell_w = g.cell_w.min(150.0 * s);
        let cell_h = g.cell_h;
        let title_h = 64.0 * s;
        let pw = cols as f32 * cell_w + 48.0 * s;
        let ph = title_h + rows as f32 * cell_h + 24.0 * s;
        let px = (w - pw) / 2.0;
        let py = ((h - ph) / 2.0).max(90.0 * s);
        FolderLayout {
            panel: rect(px, py, pw, ph),
            title: rect(px, py + 18.0 * s, pw, 34.0 * s),
            left: px + 24.0 * s,
            top: py + title_h,
            cols,
            cell_w,
            cell_h,
            icon: g.icon,
            s,
        }
    }

    fn open_folder(&mut self, cx: &Ctx, id: u32) {
        self.fpos.clear();
        let mut anim = Spring::new(0.0, 320.0, 32.0);
        if !cx.animate {
            anim.snap(1.0);
        }
        anim.set(1.0);
        self.folder = Some(OpenFolder { id, anim, closing: false, renaming: false });
        self.dirty = true;
    }

    fn close_folder(&mut self, cx: &mut Ctx) {
        self.finish_rename(cx);
        if let Some(f) = &mut self.folder {
            f.closing = true;
            f.anim.set(0.0);
            if !cx.animate {
                self.folder = None;
            }
        }
        self.dirty = true;
    }

    fn folder_open_id(&self) -> Option<u32> {
        self.folder.as_ref().filter(|f| !f.closing).map(|f| f.id)
    }

    fn folder_name(cx: &Ctx, id: u32) -> String {
        cx.cfg.launchpad.folders.iter().find(|f| f.id == id).map(|f| f.name.clone()).unwrap_or_default()
    }

    fn finish_rename(&mut self, cx: &mut Ctx) {
        if let Some(f) = &mut self.folder {
            if f.renaming {
                f.renaming = false;
                if let Some(fc) = cx.cfg.launchpad.folder_mut(f.id) {
                    if fc.name.trim().is_empty() {
                        fc.name = "Folder".into();
                    }
                }
                cx.cfg.save();
                self.dirty = true;
            }
        }
    }

    // ---- pinning / launching -----------------------------------------------

    /// Pin an app or unpin it (wherever it is, folders included).
    pub fn toggle_app(&mut self, cx: &mut Ctx, launch: &str) {
        let lp = &mut cx.cfg.launchpad;
        if lp.contains(launch) {
            lp.remove_app(launch);
        } else {
            lp.apps.push(launch.to_string());
        }
        cx.cfg.save();
        if self.folder_open_id().is_some_and(|id| !cx.cfg.launchpad.folders.iter().any(|f| f.id == id)) {
            self.folder = None;
        }
        self.rebuild(cx);
        self.dirty = true;
    }

    /// Leave an app out of "All apps", or list it again.
    pub fn toggle_hidden(&mut self, cx: &mut Ctx, launch: &str) {
        let hidden = &mut cx.cfg.launchpad.hidden;
        match hidden.iter().position(|l| l.eq_ignore_ascii_case(launch)) {
            Some(i) => {
                hidden.remove(i);
            }
            None => hidden.push(launch.to_string()),
        }
        self.show_hidden &= !cx.cfg.launchpad.hidden.is_empty();
        cx.cfg.save();
        self.rebuild(cx);
    }

    fn launch(&mut self, cx: &mut Ctx, shown_idx: usize) {
        match self.shown.get(shown_idx).copied() {
            Some(Entry::App(ai)) => {
                cx.cmds.push(Cmd::Open(cx.apps[ai].launch.clone()));
                self.close(cx);
            }
            Some(Entry::Folder(id)) => self.open_folder(cx, id),
            None => {}
        }
    }

    // ---- dragging ----------------------------------------------------------

    fn start_drag(&mut self, p: Press, x: f32, y: f32) {
        let (key, entry, in_folder) = if p.in_folder {
            let Some(id) = self.folder_open_id() else { return };
            let (Some(k), Some(&ai)) = (self.folder_keys.get(&id).and_then(|v| v.get(p.idx)), self.folder_apps.get(&id).and_then(|v| v.get(p.idx))) else {
                return;
            };
            (k.clone(), Entry::App(ai), Some(id))
        } else {
            let (Some(k), Some(&e)) = (self.keys.get(p.idx), self.shown.get(p.idx)) else { return };
            (k.clone(), e, None)
        };
        self.sel = None;
        self.drag = Some(Drag { key, entry, in_folder, pos: (x, y), grab: p.grab, cand: None, since: Instant::now(), still: (x, y), merge: None, edge: None });
        unsafe {
            SetCapture(self.hwnd);
        }
        self.dirty = true;
    }

    /// Follow the pointer: rearrange, pick a folder target, flip pages,
    /// or pull an app out of the open folder.
    fn update_drag(&mut self, cx: &mut Ctx) {
        let Some(mut d) = self.drag.take() else { return };
        let (x, y) = d.pos;
        let now = Instant::now();
        if let Some(fid) = d.in_folder {
            let n = self.folder_apps.get(&fid).map_or(0, |v| v.len());
            let fl = self.folder_layout(cx, n);
            if !fl.contains(x, y) {
                // Out of the folder: the app goes back to the main grid, right after it.
                let lp = &mut cx.cfg.launchpad;
                if let Some(f) = lp.folder_mut(fid) {
                    f.apps.retain(|k| k != &d.key);
                }
                let fkey = LaunchpadCfg::folder_key(fid);
                let at = lp.apps.iter().position(|k| k == &fkey).map_or(lp.apps.len(), |i| i + 1);
                lp.apps.insert(at, d.key.clone());
                lp.tidy();
                self.folder = None;
                d.in_folder = None;
                d.cand = None;
                self.rebuild(cx);
                // Its new spot starts where the pointer is.
                self.pos.insert(d.entry, (x - d.grab.0 + self.page.v * cx.sw as f32, y - d.grab.1));
            } else if let Some(j) = fl.slot_at(x, y, n) {
                let keys = self.folder_keys.get(&fid).cloned().unwrap_or_default();
                let cur = keys.iter().position(|k| k == &d.key);
                if cur.is_some_and(|c| c != j) && d.cand == Some((j, false)) && now.duration_since(d.since) > Duration::from_millis(120) {
                    if let Some(f) = cx.cfg.launchpad.folder_mut(fid) {
                        config::move_to(&mut f.apps, &d.key, &keys[j]);
                    }
                    self.rebuild(cx);
                    self.moving = true;
                } else if d.cand != Some((j, false)) {
                    d.cand = Some((j, false));
                    d.since = now;
                }
            }
            self.drag = Some(d);
            self.dirty = true;
            return;
        }

        // Flip pages by resting at a screen side (where the pinned entries fill pages).
        let w = cx.sw as f32;
        let side = if self.view() != View::Pins {
            0
        } else if x < 36.0 * cx.s {
            -1
        } else if x > w - 36.0 * cx.s {
            1
        } else {
            0
        };
        match (side, d.edge) {
            (0, _) => d.edge = None,
            (s, Some((es, t))) if s == es => {
                if now.duration_since(t) > Duration::from_millis(550) {
                    self.set_page(self.cur_page() as i32 + s);
                    d.edge = Some((s, now));
                }
            }
            (s, _) => d.edge = Some((s, now)),
        }

        let me = self.keys.iter().position(|k| k == &d.key);
        // Judge by the centre of the icon being carried, not the pointer:
        // that is what the user lines up with the target.
        let icon = self.lay.icon;
        let (ccx, ccy) = (x - d.grab.0 + icon / 2.0, y - d.grab.1 + icon / 2.0);
        let cand = self.slot_at(cx, ccx, ccy).filter(|&(i, _)| Some(i) != me);
        if cand != d.cand {
            d.cand = cand;
            d.since = now;
            d.still = (x, y);
            d.merge = None;
        } else if (x - d.still.0).hypot(y - d.still.1) > 10.0 * cx.s {
            // Still moving: restart the wait.
            d.still = (x, y);
            if !d.cand.is_some_and(|c| c.1) {
                d.since = now;
            }
        }
        if let (Some((t, center)), Some(_)) = (d.cand, me) {
            let held = now.duration_since(d.since);
            let can_merge = matches!(d.entry, Entry::App(_));
            if center && can_merge {
                if held > Duration::from_millis(250) {
                    d.merge = Some(t);
                }
            } else if !center && held > Duration::from_millis(220) {
                let to = self.keys[t].clone();
                config::move_to(&mut cx.cfg.launchpad.apps, &d.key, &to);
                self.rebuild(cx);
                self.moving = true;
                d.cand = None;
            }
        }
        self.drag = Some(d);
        self.dirty = true;
    }

    /// Let go of the dragged icon (or cancel); saves the new layout.
    fn end_drag(&mut self, cx: &mut Ctx, drop: bool) {
        self.press = None;
        let Some(d) = self.drag.take() else { return };
        unsafe {
            let _ = ReleaseCapture();
        }
        if drop && d.in_folder.is_none() && matches!(d.entry, Entry::App(_)) {
            // Let go right on top of another icon: group them, even without waiting.
            let on_icon = d.cand.filter(|c| c.1).map(|c| c.0);
            if let Some(t) = d.merge.or(on_icon).filter(|&t| t < self.shown.len() && self.keys[t] != d.key) {
                let target = self.keys[t].clone();
                let lp = &mut cx.cfg.launchpad;
                match self.shown[t] {
                    Entry::Folder(id) => {
                        lp.apps.retain(|k| k != &d.key);
                        if let Some(f) = lp.folder_mut(id) {
                            f.apps.push(d.key.clone());
                        }
                    }
                    Entry::App(_) => {
                        lp.make_folder(&target, &d.key);
                    }
                }
                lp.tidy();
            }
        }
        cx.cfg.save();
        self.rebuild(cx);
        // Glide from where it was let go into its slot.
        let drop_at = (d.pos.0 - d.grab.0, d.pos.1 - d.grab.1);
        if d.in_folder.is_some() {
            if let Entry::App(ai) = d.entry {
                self.fpos.insert(ai, drop_at);
            }
        } else {
            self.pos.insert(d.entry, (drop_at.0 + self.page.v * cx.sw as f32, drop_at.1));
        }
        self.moving = true;
        self.dirty = true;
    }

    /// Ease every icon towards its slot; `moving` stays set while any does.
    fn animate(&mut self, cx: &Ctx, dt: f32) {
        let k = 1.0 - (-dt * 16.0).exp();
        let g = self.grid();
        let mut moving = false;
        let dragged = self.drag.as_ref().map(|d| d.entry);
        let mut seen = std::collections::HashSet::new();
        for (i, &e) in self.shown.iter().enumerate() {
            seen.insert(e);
            let target = Self::slot_global(cx, &g, i);
            let p = self.pos.entry(e).or_insert(target);
            if Some(e) == dragged {
                continue;
            }
            p.0 += (target.0 - p.0) * k;
            p.1 += (target.1 - p.1) * k;
            if (target.0 - p.0).abs() > 0.4 || (target.1 - p.1).abs() > 0.4 {
                moving = true;
            } else {
                *p = target;
            }
        }
        self.pos.retain(|e, _| seen.contains(e));
        if let Some(fid) = self.folder.as_ref().map(|f| f.id) {
            let members = self.folder_apps.get(&fid).cloned().unwrap_or_default();
            let fl = self.folder_layout(cx, members.len());
            for (j, &ai) in members.iter().enumerate() {
                let target = fl.slot(j);
                let p = self.fpos.entry(ai).or_insert(target);
                if dragged == Some(Entry::App(ai)) && self.drag.as_ref().is_some_and(|d| d.in_folder.is_some()) {
                    continue;
                }
                p.0 += (target.0 - p.0) * k;
                p.1 += (target.1 - p.1) * k;
                if (target.0 - p.0).abs() > 0.4 || (target.1 - p.1).abs() > 0.4 {
                    moving = true;
                } else {
                    *p = target;
                }
            }
        }
        self.moving = moving;
    }

    // ---- input ---------------------------------------------------------------

    fn click(&mut self, cx: &mut Ctx, x: f32, y: f32) {
        // An open folder takes the click first.
        if let Some(fid) = self.folder_open_id() {
            let n = self.folder_apps.get(&fid).map_or(0, |v| v.len());
            let fl = self.folder_layout(cx, n);
            if fl.title_hit(x, y) {
                if let Some(f) = &mut self.folder {
                    f.renaming = true;
                }
                if cx.touch {
                    crate::win::touch::show_keyboard();
                }
                self.dirty = true;
                return;
            }
            self.finish_rename(cx);
            if let Some(j) = fl.hit(x, y, n) {
                if let Some(&ai) = self.folder_apps.get(&fid).and_then(|v| v.get(j)) {
                    cx.cmds.push(Cmd::Open(cx.apps[ai].launch.clone()));
                    self.close(cx);
                }
            } else if !fl.contains(x, y) {
                self.close_folder(cx);
            }
            return;
        }
        self.sel = None;
        match self.hit_at(cx, x, y) {
            Some(Hit::Item(sel)) => self.activate(cx, sel),
            Some(Hit::PinsToggle) => {
                self.expanded = !self.expanded;
                self.refilter(cx);
            }
            Some(Hit::HiddenToggle) => {
                self.show_hidden = !self.show_hidden;
                self.rebuild(cx);
            }
            Some(Hit::User) => {
                cx.cmds.push(Cmd::Launch("ms-settings:yourinfo".into()));
                self.close(cx);
            }
            Some(Hit::Power) => {
                let r = self.power_rect();
                cx.cmds.push(Cmd::PowerMenu(((r.left + r.right) / 2.0) as i32, (r.top - 6.0 * cx.s) as i32));
            }
            Some(Hit::Dot(p)) => self.set_page(p as i32),
            Some(Hit::Search) => {
                // Typing already goes there.
                if cx.touch {
                    crate::win::touch::show_keyboard();
                }
            }
            // A click on empty space dismisses.
            None => self.close(cx),
        }
    }

    fn on_pointer(&mut self, cx: &mut Ctx, msg: u32, x: f32, y: f32, lp: LPARAM) {
        let hwnd = self.hwnd;
        let no = WPARAM(0);
        if msg == WM_POINTERDOWN {
            self.finger = Some(Finger { start: (x, y), at: Instant::now(), dragging: None });
            return;
        }
        let Some(f) = &mut self.finger else { return };
        let (sx, sy) = f.start;
        let held = f.at.elapsed().as_millis() >= crate::win::touch::HOLD_MS;
        match msg {
            WM_POINTERUPDATE => {
                if f.dragging.is_none() && (x - sx).hypot(y - sy) > 14.0 * cx.s {
                    f.dragging = Some(held);
                    if held {
                        let at = LPARAM(((sy as i32 as u16 as isize) << 16) | sx as i32 as u16 as isize);
                        self.on_msg(cx, hwnd, WM_LBUTTONDOWN, no, at);
                    }
                }
                if self.finger.as_ref().is_some_and(|f| f.dragging == Some(true)) {
                    self.on_msg(cx, hwnd, WM_MOUSEMOVE, no, lp);
                }
            }
            WM_POINTERUP => {
                let dragging = f.dragging;
                self.finger = None;
                match dragging {
                    Some(true) => {
                        if self.drag.is_some() {
                            self.end_drag(cx, true);
                        }
                        self.press = None;
                    }
                    Some(false) => {
                        if self.folder.is_none() && (x - sx).abs() > 50.0 * cx.s && (x - sx).abs() > (y - sy).abs() {
                            let cur = self.cur_page() as i32;
                            self.set_page(if x < sx { cur + 1 } else { cur - 1 });
                        }
                    }
                    None if held => {
                        self.on_msg(cx, hwnd, WM_RBUTTONUP, no, lp);
                    }
                    None => self.click(cx, x, y),
                }
            }
            _ => {
                self.finger = None;
                self.press = None;
                if self.drag.is_some() {
                    self.end_drag(cx, true);
                }
            }
        }
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        match msg {
            WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED => {
                // The window covers the main display, so these are client coordinates too.
                let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
                self.on_pointer(cx, msg, x, y, lp);
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
                self.press = None;
                self.down = (x, y);
                if self.arranging() {
                    if let Some(fid) = self.folder_open_id() {
                        let n = self.folder_apps.get(&fid).map_or(0, |v| v.len());
                        let fl = self.folder_layout(cx, n);
                        if let Some(j) = fl.hit(x, y, n) {
                            let (ix, iy) = fl.slot(j);
                            self.press = Some(Press { start: (x, y), grab: (x - ix, y - iy), idx: j, in_folder: true });
                        }
                    } else if let Some(i) = self.hit(x, y) {
                        let (ix, iy) = self.grid().slot(i);
                        self.press = Some(Press { start: (x, y), grab: (x - ix, y - iy), idx: i, in_folder: false });
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
                if let Some(d) = &mut self.drag {
                    d.pos = (x, y);
                    self.update_drag(cx);
                } else if let Some(p) = &self.press {
                    if (x - p.start.0).hypot(y - p.start.1) > 6.0 * cx.s {
                        let p = self.press.take().unwrap();
                        self.finish_rename(cx);
                        self.start_drag(p, x, y);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
                if self.drag.is_some() {
                    self.end_drag(cx, true);
                } else {
                    self.press = None;
                    // Pressed on one icon and let go over another: not a click.
                    if (x - self.down.0).hypot(y - self.down.1) < 24.0 * cx.s {
                        self.click(cx, x, y);
                    }
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if self.drag.is_some() {
                    self.end_drag(cx, true);
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                let (x, y) = (lp_x(lp), lp_y(lp));
                if self.drag.is_some() {
                    return Some(LRESULT(0));
                }
                let ai = match self.folder_open_id() {
                    Some(fid) => {
                        let n = self.folder_apps.get(&fid).map_or(0, |v| v.len());
                        self.folder_layout(cx, n).hit(x as f32, y as f32, n).and_then(|j| self.folder_apps.get(&fid)?.get(j).copied())
                    }
                    None => match self.hit_at(cx, x as f32, y as f32) {
                        Some(Hit::Item(Sel::Grid(i))) => match self.shown.get(i) {
                            Some(&Entry::App(ai)) => Some(ai),
                            _ => None,
                        },
                        Some(Hit::Item(Sel::App(i))) => self.all.get(i).copied(),
                        _ => None,
                    },
                };
                if let Some(ai) = ai {
                    cx.cmds.push(Cmd::AppMenu(cx.apps[ai].launch.clone(), x, y));
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                if self.folder.is_none() {
                    let delta = (wp.0 >> 16) as i16;
                    let cur = self.cur_page() as i32;
                    self.set_page(if delta < 0 { cur + 1 } else { cur - 1 });
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let cur = self.cur_page() as i32;
                let renaming = self.folder.as_ref().is_some_and(|f| f.renaming);
                let grid = self.folder.is_none() && self.drag.is_none();
                match wp.0 as u16 {
                    k if renaming && (k == VK_ESCAPE.0 || k == VK_RETURN.0) => self.finish_rename(cx),
                    k if k == VK_ESCAPE.0 => {
                        if self.drag.is_some() {
                            self.end_drag(cx, false);
                        } else if self.folder_open_id().is_some() {
                            self.close_folder(cx);
                        } else if !self.query.is_empty() {
                            self.query.clear();
                            self.refilter(cx);
                        } else if self.expanded {
                            self.expanded = false;
                            self.refilter(cx);
                        } else {
                            self.close(cx);
                        }
                    }
                    k if k == VK_LEFT.0 && grid => self.move_sel(-1, 0),
                    k if k == VK_RIGHT.0 && grid => self.move_sel(1, 0),
                    k if k == VK_UP.0 && grid => self.move_sel(0, -1),
                    k if k == VK_DOWN.0 && grid => self.move_sel(0, 1),
                    k if k == VK_PRIOR.0 && grid => self.set_page(cur - 1),
                    k if k == VK_NEXT.0 && grid => self.set_page(cur + 1),
                    k if k == VK_RETURN.0 && grid => {
                        if let Some(sel) = self.sel {
                            self.activate(cx, sel);
                        }
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_CHAR => {
                let c = char::from_u32(wp.0 as u32);
                if let Some(id) = self.folder.as_ref().filter(|f| f.renaming).map(|f| f.id) {
                    if let Some(fc) = cx.cfg.launchpad.folder_mut(id) {
                        match c {
                            Some('\u{8}') => {
                                fc.name.pop();
                            }
                            Some(c) if !c.is_control() && fc.name.chars().count() < 40 => fc.name.push(c),
                            _ => {}
                        }
                    }
                    self.dirty = true;
                    return Some(LRESULT(0));
                }
                if self.drag.is_some() {
                    return Some(LRESULT(0));
                }
                match c {
                    Some('\u{8}') => {
                        self.query.pop();
                        self.refilter(cx);
                    }
                    Some(c) if !c.is_control() => {
                        // Typing searches everything; an open folder makes way.
                        self.folder = None;
                        self.query.push(c);
                        self.refilter(cx);
                    }
                    _ => {}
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
        self.visible
            && (self.dirty
                || self.lookup.is_some()
                || self.icons_dirty
                || self.open.active()
                || self.page.active()
                || self.drag.is_some()
                || self.moving
                || self.folder.as_ref().is_some_and(|f| f.anim.active()))
    }

    // ---- drawing ---------------------------------------------------------------

    /// Have the worker thread load the icon of `target`, unless that was done.
    fn request(&mut self, cx: &Ctx, target: &str, px: i32) {
        if !self.icons.contains_key(target) {
            self.icons.insert(target.to_string(), None);
            self.asked.push(target.to_string());
            cx.icon_loader.request(icons::icon_id(ICON_CONSUMER, self.generation, self.asked.len() - 1), target, px);
        }
    }

    fn request_icon(&mut self, cx: &Ctx, ai: usize, px: i32) {
        self.request(cx, &cx.apps[ai].launch, px);
    }

    /// The icon kept under `key`, or a faint tile while it loads.
    fn draw_icon(&self, cx: &Ctx, key: &str, r: D2D_RECT_F, a: f32) {
        match self.icons.get(key) {
            Some(Some(bmp)) => cx.gfx.bitmap(bmp, r, a),
            _ => {
                let size = r.right - r.left;
                cx.gfx.fill_rrect(r, size * 0.22, rgba(1.0, 1.0, 1.0, 0.08 * a));
            }
        }
    }

    fn draw_app_icon(&self, cx: &Ctx, ai: usize, r: D2D_RECT_F, a: f32) {
        self.draw_icon(cx, &cx.apps[ai].launch, r, a);
    }

    /// A folder tile: frosted square with up to nine tiny icons.
    fn draw_folder_icon(&self, cx: &Ctx, id: u32, r: D2D_RECT_F, a: f32) {
        let size = r.right - r.left;
        cx.gfx.fill_rrect(r, size * 0.24, rgba(1.0, 1.0, 1.0, 0.22 * a));
        cx.gfx.stroke_rrect(r, size * 0.24, 1.0, rgba(1.0, 1.0, 1.0, 0.18 * a));
        let pad = size * 0.13;
        let cell = (size - pad * 2.0) / 3.0;
        let mini = cell * 0.82;
        if let Some(members) = self.folder_apps.get(&id) {
            for (j, &ai) in members.iter().take(9).enumerate() {
                let x = r.left + pad + (j % 3) as f32 * cell + (cell - mini) / 2.0;
                let y = r.top + pad + (j / 3) as f32 * cell + (cell - mini) / 2.0;
                self.draw_app_icon(cx, ai, rect(x, y, mini, mini), a);
            }
        }
    }

    fn draw_entry(&self, cx: &Ctx, e: Entry, r: D2D_RECT_F, a: f32) {
        match e {
            Entry::App(ai) => self.draw_app_icon(cx, ai, r, a),
            Entry::Folder(id) => self.draw_folder_icon(cx, id, r, a),
        }
    }

    fn entry_name(&self, cx: &Ctx, e: Entry) -> String {
        match e {
            Entry::App(ai) => cx.apps[ai].name.clone(),
            Entry::Folder(id) => Self::folder_name(cx, id),
        }
    }

    /// The name under an icon whose corner is at (x, y).
    fn draw_label(&self, cx: &mut Ctx, name: &str, x: f32, y: f32, a: f32) {
        let (l, s) = (self.lay, self.lay.s);
        let label = rect(x + l.icon / 2.0 - l.cell_w / 2.0 + 4.0 * s, y + l.icon + 6.0 * s, l.cell_w - 8.0 * s, 22.0 * s);
        cx.gfx.text(name, 13.0 * s, 400, label, 0, rgba(1.0, 1.0, 1.0, 0.95 * a));
    }

    /// The mark behind what the arrow keys chose: an icon with its name.
    fn draw_chosen(&self, cx: &Ctx, x: f32, y: f32, a: f32) {
        let (l, s) = (self.lay, self.lay.s);
        let r = rect(x + l.icon / 2.0 - l.cell_w / 2.0 + 6.0 * s, y - 8.0 * s, l.cell_w - 12.0 * s, l.icon + 40.0 * s);
        cx.gfx.fill_rrect(r, 12.0 * s, rgba(1.0, 1.0, 1.0, 0.16 * a));
    }

    /// A section title, with an optional link at its right end.
    fn draw_heading(&self, cx: &mut Ctx, title: &str, link: Option<&str>, top: f32, dx: f32, a: f32) {
        let s = self.lay.s;
        let (mut tr, mut lr) = self.heading(top);
        for r in [&mut tr, &mut lr] {
            r.left += dx;
            r.right += dx;
        }
        cx.gfx.text(title, 13.0 * s, 600, tr, -1, rgba(1.0, 1.0, 1.0, 0.62 * a));
        if let Some(link) = link {
            cx.gfx.text(link, 12.5 * s, 500, lr, 1, rgba(1.0, 1.0, 1.0, 0.8 * a));
        }
    }

    pub fn frame(&mut self, cx: &mut Ctx, dt: f32) {
        if !self.visible {
            return;
        }
        if let Some(rx) = &self.lookup {
            match rx.try_recv() {
                Ok((user, files)) => {
                    self.lookup = None;
                    self.looked_up(cx, user, files);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.lookup = None,
            }
        }
        // Content changes, page slides, drags, folder animations and icons that
        // arrived need a redraw; the zoom and fade of opening/closing are done
        // by the compositor.
        let folder_anim = self.folder.as_ref().is_some_and(|f| f.anim.active());
        let redraw = self.dirty || self.page.active() || self.drag.is_some() || self.moving || folder_anim || self.icons_dirty;
        if redraw {
            self.icons_dirty = false;
        }
        self.dirty = false;
        self.open.tick(dt);
        self.page.tick(dt);
        if let Some(f) = &mut self.folder {
            f.anim.tick(dt);
            if f.closing && f.anim.v < 0.02 {
                self.folder = None;
            }
        }
        if self.closing && self.open.v < 0.02 {
            self.hide();
            return;
        }
        // Waiting on a still pointer (folder target, page flip) needs no mouse move.
        if self.drag.is_some() {
            self.update_drag(cx);
            self.dirty = false;
        }
        self.animate(cx, dt);
        let t = self.open.v.clamp(0.0, 1.0);
        self.glass.set_opacity(t);
        let (w, h) = (cx.sw as f32, cx.sh as f32);
        if let Some(surf) = &mut self.surf {
            surf.set_transform(&cx.gfx, lerp(1.14, 1.0, t), w / 2.0, h / 2.0, t);
        }
        if !redraw {
            return;
        }
        let s = cx.s;
        let g = self.grid();
        let l = self.lay;
        let view = self.view();
        let per = g.per_page();

        // The pages in view: this one and the one sliding in.
        let first_page = self.page.v.floor().max(0.0) as usize;
        let range = (first_page * per).min(self.shown.len())..((first_page + 2) * per).min(self.shown.len());
        self.request_page_icons(cx, range.clone(), first_page..first_page + 2);
        // Then the other pages, so that flipping ahead finds its icons there.
        if view == View::Home && !self.open.active() {
            let px = l.icon.ceil() as i32;
            for i in 0..self.all.len() {
                self.request_icon(cx, self.all[i], px);
            }
        }
        if let Some(fid) = self.folder.as_ref().map(|f| f.id) {
            let px = l.icon.ceil() as i32;
            for ai in self.folder_apps.get(&fid).cloned().unwrap_or_default() {
                self.request_icon(cx, ai, px);
            }
        }

        let Some(surf) = &self.surf else { return };
        surf.begin(&cx.gfx);
        let fo = self.folder.as_ref().map_or(0.0, |f| f.anim.v.clamp(0.0, 1.0));
        // Everything fades back while a folder is open.
        let base = 1.0 - 0.8 * fo;
        // Offset and opacity of page `p` while pages slide.
        let page_v = self.page.v;
        let slide = |p: usize| ((p as f32 - page_v) * w, base * (1.0 - (p as f32 - page_v).abs()).clamp(0.0, 1.0));

        // Blurred wallpaper, darkened a little so labels stay readable (like macOS).
        if let Some(bg) = &self.backdrop {
            cx.gfx.bitmap(bg, rect(0.0, 0.0, w, h), 1.0);
            cx.gfx.fill_rect(rect(0.0, 0.0, w, h), rgba(0.0, 0.0, 0.0, 0.24 + 0.12 * fo));
        }

        // Search field.
        let (fw, fh) = (260.0 * s, 30.0 * s);
        let field = rect(w / 2.0 - fw / 2.0, 52.0 * s, fw, fh);
        cx.gfx.fill_rrect(field, 8.0 * s, rgba(1.0, 1.0, 1.0, 0.13 * base));
        cx.gfx.stroke_rrect(field, 8.0 * s, 1.0, rgba(1.0, 1.0, 1.0, 0.22 * base));
        cx.gfx.glyph('\u{E721}', 13.0 * s, rect(field.left + 6.0 * s, field.top, 22.0 * s, fh), rgba(1.0, 1.0, 1.0, 0.6 * base));
        let text_r = rect(field.left + 30.0 * s, field.top, fw - 38.0 * s, fh);
        if self.query.is_empty() {
            cx.gfx.text("Search", 13.5 * s, 400, text_r, -1, rgba(1.0, 1.0, 1.0, 0.45 * base));
        } else {
            let query = self.query.clone();
            cx.gfx.text(&query, 13.5 * s, 400, text_r, -1, rgba(1.0, 1.0, 1.0, 0.95 * base));
        }

        // Section titles.
        match view {
            View::Home => {
                let (dx, a) = slide(0);
                if a > 0.0 {
                    if l.pin_rows > 0 {
                        let more = (self.pinned > self.shown.len()).then_some("Show all");
                        self.draw_heading(cx, "Pinned", more, l.pin_top, dx, a);
                    }
                    if l.rec_rows > 0 {
                        self.draw_heading(cx, "Recommended", None, l.rec_top, dx, a);
                    }
                }
                let hidden = cx.cfg.launchpad.hidden.len();
                let link = match (hidden, self.show_hidden) {
                    (0, _) => None,
                    (_, true) => Some("Hide hidden apps".to_string()),
                    (n, false) => Some(format!("Show hidden ({n})")),
                };
                for p in first_page..(first_page + 2).min(self.pages()) {
                    let (dx, a) = slide(p);
                    if a > 0.0 && (p > 0 || !self.all.is_empty()) {
                        self.draw_heading(cx, "All apps", link.as_deref(), self.all_top(p), dx, a);
                    }
                }
                if cx.apps.is_empty() {
                    cx.gfx.text("Looking for your apps…", 15.0 * s, 400, rect(0.0, l.all_top + 30.0 * s, w, 30.0 * s), 0, rgba(1.0, 1.0, 1.0, 0.55 * base));
                }
            }
            View::Pins => self.draw_heading(cx, "Pinned", Some("Show less"), l.full_top, 0.0, base),
            View::Search => {
                if !self.shown.is_empty() {
                    self.draw_heading(cx, "Results", None, l.full_top, 0.0, base);
                }
            }
        }

        let dragged = self.drag.as_ref().map(|d| d.entry);
        let merge = self.drag.as_ref().and_then(|d| d.merge);
        let still = !self.moving && !self.page.active();

        // The grid of pinned entries or results; neighbouring pages slide in from the side.
        for i in range {
            let e = self.shown[i];
            if Some(e) == dragged && self.drag.as_ref().is_some_and(|d| d.in_folder.is_none()) {
                continue;
            }
            let (gx, gy) = self.pos.get(&e).copied().unwrap_or_else(|| Self::slot_global(cx, &g, i));
            let x = gx - self.page.v * w;
            let y = gy;
            if x <= -g.cell_w || x >= w {
                continue;
            }
            let a = slide(i / per).1;
            if merge == Some(i) {
                let grow = g.icon * 0.12;
                let hr = rect(x - grow, y - grow, g.icon + grow * 2.0, g.icon + grow * 2.0);
                cx.gfx.fill_rrect(hr, (g.icon + grow * 2.0) * 0.24, rgba(1.0, 1.0, 1.0, 0.28 * a));
            }
            if self.sel == Some(Sel::Grid(i)) {
                self.draw_chosen(cx, x, y, a);
            }
            // Whole pixels when everything is still, for crisp icons.
            let r = if still { rect(x.round(), y.round(), g.icon.round(), g.icon.round()) } else { rect(x, y, g.icon, g.icon) };
            self.draw_entry(cx, e, r, a);
            let name = self.entry_name(cx, e);
            self.draw_label(cx, &name, x, y, a);
        }
        if view == View::Search && self.shown.is_empty() {
            cx.gfx.text("No Results", 22.0 * s, 300, rect(0.0, h * 0.4, w, 40.0 * s), 0, rgba(1.0, 1.0, 1.0, 0.6));
        }

        if view == View::Home {
            // What was used lately: a small icon with a name and where it is from.
            let (dx, a) = slide(0);
            if a > 0.0 {
                for i in 0..self.recs.len().min(l.rec_room()) {
                    let (rx, ry, rw, rh) = l.rec(i);
                    let rx = rx + dx;
                    if self.sel == Some(Sel::Rec(i)) {
                        cx.gfx.fill_rrect(rect(rx + 4.0 * s, ry + 2.0 * s, rw - 8.0 * s, rh - 4.0 * s), 10.0 * s, rgba(1.0, 1.0, 1.0, 0.16 * a));
                    }
                    let size = 34.0 * s;
                    let ir = rect((rx + 16.0 * s).round(), (ry + (rh - size) / 2.0).round(), size, size);
                    self.draw_icon(cx, &self.recs[i].target, ir, a);
                    let (name, detail) = (self.recs[i].name.clone(), self.recs[i].detail.clone());
                    let tx = rx + 62.0 * s;
                    cx.gfx.text(&name, 13.5 * s, 500, rect(tx, ry + 7.0 * s, rw - 74.0 * s, 20.0 * s), -1, rgba(1.0, 1.0, 1.0, 0.95 * a));
                    cx.gfx.text(&detail, 11.5 * s, 400, rect(tx, ry + 27.0 * s, rw - 74.0 * s, 16.0 * s), -1, rgba(1.0, 1.0, 1.0, 0.55 * a));
                }
            }
            // Every installed app, by name.
            for p in first_page..(first_page + 2).min(self.pages()) {
                let (dx, a) = slide(p);
                if a <= 0.0 {
                    continue;
                }
                for i in l.page_apps(p, self.all.len()) {
                    let ai = self.all[i];
                    let (_, x, y) = l.app_place(i);
                    let x = x + dx;
                    if self.sel == Some(Sel::App(i)) {
                        self.draw_chosen(cx, x, y, a);
                    }
                    // Apps left out of the list show faintly while they are being looked at.
                    let a = if self.show_hidden && cx.cfg.launchpad.is_hidden(&cx.apps[ai].launch) { a * 0.45 } else { a };
                    let r = if still { rect(x.round(), y.round(), l.icon.round(), l.icon.round()) } else { rect(x, y, l.icon, l.icon) };
                    self.draw_app_icon(cx, ai, r, a);
                    let name = cx.apps[ai].name.clone();
                    self.draw_label(cx, &name, x, y, a);
                }
            }
        }

        // The foot row: who is signed in, the page dots, and the power button.
        let ur = self.user_rect();
        let (ux, uy) = (ur.left + 22.0 * s, l.footer);
        cx.gfx.fill_circle(ux, uy, 16.0 * s, rgba(1.0, 1.0, 1.0, 0.2 * base));
        let initial: String = self.user.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
        cx.gfx.text(&initial, 14.0 * s, 600, rect(ux - 16.0 * s, uy - 16.0 * s, 32.0 * s, 32.0 * s), 0, rgba(1.0, 1.0, 1.0, 0.95 * base));
        let user = self.user.clone();
        cx.gfx.text(&user, 13.5 * s, 500, rect(ur.left + 48.0 * s, ur.top, ur.right - ur.left - 52.0 * s, ur.bottom - ur.top), -1, rgba(1.0, 1.0, 1.0, 0.92 * base));
        let pr = self.power_rect();
        cx.gfx.fill_circle((pr.left + pr.right) / 2.0, l.footer, 18.0 * s, rgba(1.0, 1.0, 1.0, 0.14 * base));
        cx.gfx.glyph('\u{E7E8}', 15.0 * s, pr, rgba(1.0, 1.0, 1.0, 0.95 * base));
        let pages = self.pages();
        if pages > 1 {
            let x0 = w / 2.0 - (pages as f32 - 1.0) * 9.0 * s;
            for p in 0..pages {
                let near = 1.0 - (p as f32 - self.page.v).abs().min(1.0);
                cx.gfx.fill_circle(x0 + p as f32 * 18.0 * s, l.footer, 3.5 * s, rgba(1.0, 1.0, 1.0, (0.35 + 0.55 * near) * base));
            }
        }

        // Open folder: a frosted panel with its apps, zooming out of the grid.
        if let Some(fid) = self.folder.as_ref().map(|f| f.id) {
            let members = self.folder_apps.get(&fid).cloned().unwrap_or_default();
            let fl = self.folder_layout(cx, members.len());
            let renaming = self.folder.as_ref().is_some_and(|f| f.renaming);
            cx.gfx.set_scale(lerp(0.82, 1.0, fo), w / 2.0, h / 2.0);
            let pr = fl.panel;
            cx.gfx.fill_rrect(pr, 26.0 * s, rgba(0.16, 0.16, 0.18, 0.62 * fo));
            cx.gfx.stroke_rrect(pr, 26.0 * s, 1.0, rgba(1.0, 1.0, 1.0, 0.16 * fo));
            let mut name = Self::folder_name(cx, fid);
            if renaming {
                let tr = fl.title;
                let tw = (cx.gfx.text_width(&name, 22.0 * s, 600) + 30.0 * s).max(120.0 * s);
                let field = rect((tr.left + tr.right) / 2.0 - tw / 2.0, tr.top, tw, tr.bottom - tr.top);
                cx.gfx.fill_rrect(field, 7.0 * s, rgba(1.0, 1.0, 1.0, 0.14 * fo));
                cx.gfx.stroke_rrect(field, 7.0 * s, 1.5, rgba(0.04, 0.52, 1.0, fo));
                name.push('|');
            }
            cx.gfx.text(&name, 22.0 * s, 600, fl.title, 0, rgba(1.0, 1.0, 1.0, 0.95 * fo));
            let dragging_inside = self.drag.as_ref().filter(|d| d.in_folder.is_some()).map(|d| d.entry);
            for (j, &ai) in members.iter().enumerate() {
                if dragging_inside == Some(Entry::App(ai)) {
                    continue;
                }
                let (x, y) = self.fpos.get(&ai).copied().unwrap_or_else(|| fl.slot(j));
                let r = if self.moving || folder_anim { rect(x, y, fl.icon, fl.icon) } else { rect(x.round(), y.round(), fl.icon.round(), fl.icon.round()) };
                self.draw_app_icon(cx, ai, r, fo);
                let label = rect(x + fl.icon / 2.0 - fl.cell_w / 2.0 + 4.0 * s, y + fl.icon + 6.0 * s, fl.cell_w - 8.0 * s, 22.0 * s);
                let name = cx.apps[ai].name.clone();
                cx.gfx.text(&name, 13.0 * s, 400, label, 0, rgba(1.0, 1.0, 1.0, 0.95 * fo));
            }
            cx.gfx.reset_transform();
        }

        // The icon being dragged floats above everything, slightly enlarged.
        if let Some(d) = &self.drag {
            let size = g.icon * 1.08;
            let (x, y) = (d.pos.0 - d.grab.0 - (size - g.icon) / 2.0, d.pos.1 - d.grab.1 - (size - g.icon) / 2.0);
            self.draw_entry(cx, d.entry, rect(x, y, size, size), 0.92);
        }
        if let Some(surf) = &self.surf {
            surf.end(&cx.gfx);
        }
    }
}

/// Geometry of the open folder panel.
struct FolderLayout {
    panel: D2D_RECT_F,
    title: D2D_RECT_F,
    left: f32,
    top: f32,
    cols: usize,
    cell_w: f32,
    cell_h: f32,
    icon: f32,
    s: f32,
}

impl FolderLayout {
    fn slot(&self, j: usize) -> (f32, f32) {
        let (c, r) = (j % self.cols, j / self.cols);
        let x = self.left + (c as f32 + 0.5) * self.cell_w - self.icon / 2.0;
        let y = self.top + r as f32 * self.cell_h + (self.cell_h - self.icon - 26.0 * self.s) / 2.0;
        (x, y)
    }

    fn contains(&self, x: f32, y: f32) -> bool {
        let m = 24.0 * self.s;
        x >= self.panel.left - m && x < self.panel.right + m && y >= self.panel.top - m && y < self.panel.bottom + m
    }

    fn title_hit(&self, x: f32, y: f32) -> bool {
        x >= self.title.left && x < self.title.right && y >= self.title.top && y < self.title.bottom
    }

    fn hit(&self, x: f32, y: f32, n: usize) -> Option<usize> {
        let pad = 10.0 * self.s;
        (0..n).find(|&j| {
            let (ix, iy) = self.slot(j);
            x >= ix - pad && x < ix + self.icon + pad && y >= iy - pad && y < iy + self.icon + 30.0 * self.s
        })
    }

    /// Slot under the pointer while rearranging (clamped to the last app).
    fn slot_at(&self, x: f32, y: f32, n: usize) -> Option<usize> {
        if n == 0 {
            return None;
        }
        let col = ((x - self.left) / self.cell_w).floor().clamp(0.0, self.cols as f32 - 1.0) as usize;
        let row = ((y - self.top) / self.cell_h).floor().max(0.0) as usize;
        Some((row * self.cols + col).min(n - 1))
    }
}
