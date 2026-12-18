//! The file manager: a light, Finder-like window. It lives in this process
//! (no extra one), is created when first asked for and gives its memory back
//! when closed. Folders are read and files changed on worker threads
//! (`dirlist`, `fsops`), so a slow drive never stalls the Dock.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Cmd, Ctx};
use crate::render::gfx::Surface;
use crate::ui::menu::{Anchor, Menu, MenuItem};
use crate::ui::quicklook::{self, Content, Loaded, Quick};
use crate::ui::widgets::{Input, Ui, ACCENT};
use crate::util::{from_wide, lp_x, lp_y, rect, rgba};
use crate::win::dirlist::{self, leaf, Item, Listing, SortBy, Watch, THIS_PC, TRASH};
use crate::win::droptarget::{self, Dropped, DND_DROP, DND_LEAVE, DND_OVER, WM_APP_DND};
use crate::win::fsops::{self, Done, Op};
use crate::win::icons;

pub const CLASS: PCWSTR = w!("WinMacDockFinder");
pub const ICON_CONSUMER: u8 = 3;
const MENU_TAG: u32 = 40;
/// Posted to our own window: start dragging the files in `drag_paths`.
const WM_FINDER_DRAG: u32 = WM_APP + 22;
/// Keeps the windows drawing while a drag or a resize holds the message loop.
const TIMER_PUMP: usize = 31;

const SIDE: f32 = 184.0;
const TOP: f32 = 48.0;
const TABS: f32 = 30.0;
const HEAD: f32 = 26.0;
const ROW: f32 = 26.0;
const FOOT: f32 = 26.0;
const CELL: f32 = 104.0;
const MIN_W: f32 = 560.0;
const MIN_H: f32 = 340.0;

/// What the user can ask of the file manager (menus, keys, buttons).
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Open,
    OpenInTab,
    QuickLook,
    Rename,
    Trash,
    Duplicate,
    Copy,
    Cut,
    Paste,
    CopyPath,
    NewFolder,
    Sort(SortBy),
    ToggleHidden,
    Properties,
    PutBack,
    EmptyTrash,
    Refresh,
    Undo,
    SelectAll,
    NewTab,
    CloseTab,
    Up,
    Back,
    Forward,
    Go(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Files,
    Search,
    Rename,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DropAt {
    /// Into the folder on show.
    Here,
    /// Onto a folder in the list (index into the tab's items).
    Item(usize),
    /// Onto a place in the sidebar.
    Place(usize),
}

struct Place {
    name: String,
    path: String,
    glyph: char,
    /// Heading drawn above this row.
    heading: Option<&'static str>,
}

/// A one-line text box: the search field and renaming.
#[derive(Default)]
struct Field {
    text: Vec<char>,
    caret: usize,
    anchor: usize,
}

impl Field {
    fn with(text: &str, select: usize) -> Self {
        Self { text: text.chars().collect(), caret: select, anchor: 0 }
    }

    fn string(&self) -> String {
        self.text.iter().collect()
    }

    fn range(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.range();
        self.text.drain(a..b);
        self.caret = a;
        self.anchor = a;
        a != b
    }

    fn insert(&mut self, c: char) {
        self.delete_selection();
        self.text.insert(self.caret, c);
        self.caret += 1;
        self.anchor = self.caret;
    }

    fn backspace(&mut self) {
        if !self.delete_selection() && self.caret > 0 {
            self.caret -= 1;
            self.text.remove(self.caret);
            self.anchor = self.caret;
        }
    }

    /// Caret keys. Returns whether the key was one of them.
    fn key(&mut self, vk: u16, shift: bool, ctrl: bool) -> bool {
        let to = match VIRTUAL_KEY(vk) {
            VK_LEFT => self.caret.saturating_sub(1),
            VK_RIGHT => (self.caret + 1).min(self.text.len()),
            VK_HOME => 0,
            VK_END => self.text.len(),
            VK_DELETE => {
                if !self.delete_selection() && self.caret < self.text.len() {
                    self.text.remove(self.caret);
                }
                return true;
            }
            k if k.0 == b'A' as u16 && ctrl => {
                self.anchor = 0;
                self.caret = self.text.len();
                return true;
            }
            _ => return false,
        };
        self.caret = to;
        if !shift {
            self.anchor = to;
        }
        true
    }
}

struct Tab {
    dir: String,
    back: Vec<String>,
    forward: Vec<String>,
    items: Vec<Item>,
    /// Indices into `items`, as shown (sorted, filtered).
    order: Vec<usize>,
    error: Option<String>,
    loading: bool,
    /// Serial of the listing we wait for, and of the folder watch.
    list_id: u32,
    watch_id: u32,
    watch: Option<Watch>,
    /// Selected indices into `items`.
    sel: HashSet<usize>,
    /// Position (in `order`) the keyboard is at, and where a range began.
    cursor: Option<usize>,
    anchor: usize,
    scroll: f32,
    query: Field,
    /// Paths to select once they show up (just made, moved, renamed…).
    select_later: Vec<String>,
}

impl Tab {
    fn new(dir: String) -> Self {
        Self {
            dir,
            back: Vec::new(),
            forward: Vec::new(),
            items: Vec::new(),
            order: Vec::new(),
            error: None,
            loading: false,
            list_id: 0,
            watch_id: 0,
            watch: None,
            sel: HashSet::new(),
            cursor: None,
            anchor: 0,
            scroll: 0.0,
            query: Field::default(),
            select_later: Vec::new(),
        }
    }

    fn special(&self) -> bool {
        self.dir == THIS_PC || self.dir == TRASH
    }

    /// Selected paths, in the order shown.
    fn selected(&self) -> Vec<String> {
        self.order.iter().filter(|i| self.sel.contains(i)).map(|&i| self.items[i].path.clone()).collect()
    }

    fn first_selected(&self) -> Option<usize> {
        self.order.iter().copied().find(|i| self.sel.contains(i))
    }

    fn reorder(&mut self, by: SortBy, ascending: bool, hidden: bool) {
        let query = self.query.string().to_lowercase();
        let by = if self.dir == THIS_PC { SortBy::Name } else { by };
        self.order = dirlist::order(&self.items, by, ascending || self.dir == THIS_PC, hidden, query.trim());
        if self.dir == THIS_PC {
            // Drives in letter order, whatever they are called.
            self.order.sort_by(|&a, &b| self.items[a].path.cmp(&self.items[b].path));
        }
        self.sel.retain(|i| self.order.contains(i));
        self.cursor = self.order.iter().position(|i| self.sel.contains(i));
        self.anchor = self.cursor.unwrap_or(0);
    }

    fn select_only(&mut self, pos: usize) {
        self.sel.clear();
        if let Some(&i) = self.order.get(pos) {
            self.sel.insert(i);
            self.cursor = Some(pos);
            self.anchor = pos;
        }
    }

    fn select_range(&mut self, pos: usize) {
        let (a, b) = (self.anchor.min(pos), self.anchor.max(pos));
        self.sel = self.order.iter().skip(a).take(b - a + 1).copied().collect();
        self.cursor = Some(pos);
    }
}

/// Sizes of the window's parts, in pixels.
#[derive(Clone, Copy)]
struct Lay {
    s: f32,
    w: f32,
    h: f32,
    side: f32,
    top: f32,
    tabs: f32,
    head: f32,
    foot: f32,
}

impl Lay {
    fn body(&self) -> D2D_RECT_F {
        let y = self.top + self.tabs + self.head;
        rect(self.side, y, self.w - self.side, (self.h - y - self.foot).max(0.0))
    }

    fn button(&self, x: f32) -> D2D_RECT_F {
        rect(x, 10.0 * self.s, 28.0 * self.s, 28.0 * self.s)
    }

    fn back(&self) -> D2D_RECT_F {
        self.button(self.side + 10.0 * self.s)
    }

    fn forward(&self) -> D2D_RECT_F {
        self.button(self.side + 40.0 * self.s)
    }

    fn search(&self) -> D2D_RECT_F {
        let w = (self.w - self.side - 300.0 * self.s).clamp(110.0 * self.s, 190.0 * self.s);
        rect(self.w - w - 12.0 * self.s, 10.0 * self.s, w, 28.0 * self.s)
    }

    /// 0: list view, 1: icon view, 2: new tab.
    fn tool(&self, i: usize) -> D2D_RECT_F {
        self.button(self.search().left - (100.0 - i as f32 * 30.0) * self.s)
    }

    /// The parts of the top strip that are buttons (the rest drags the window).
    fn controls(&self) -> [D2D_RECT_F; 7] {
        [rect(0.0, 0.0, 80.0 * self.s, 40.0 * self.s), self.back(), self.forward(), self.search(), self.tool(0), self.tool(1), self.tool(2)]
    }

    /// Columns of the icon view.
    fn cols(&self) -> usize {
        (((self.w - self.side - 16.0 * self.s) / (CELL * self.s)) as usize).max(1)
    }

    /// Right-hand columns of the list view: (date, size, kind) widths; 0 when left out.
    fn columns(&self) -> (f32, f32, f32) {
        let w = self.w - self.side;
        let s = self.s;
        (if w > 430.0 * s { 150.0 * s } else { 0.0 }, 86.0 * s, if w > 600.0 * s { 120.0 * s } else { 0.0 })
    }
}

/// Maximize the window, or put it back. Posted: done from inside our own
/// message handling, the window's new size would pass us by.
unsafe fn post_zoom(hwnd: HWND) {
    let sc = if IsZoomed(hwnd).as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
    let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
}

fn inside(r: &D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

fn known_folder(id: &windows::core::GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = from_wide(p.as_wide());
        CoTaskMemFree(Some(p.0 as *const _));
        (!s.is_empty()).then_some(s)
    }
}

pub fn home() -> String {
    known_folder(&FOLDERID_Profile).or_else(|| std::env::var("USERPROFILE").ok()).unwrap_or_else(|| "C:\\".into())
}

fn places() -> Vec<Place> {
    let mut out = Vec::new();
    let favourites: [(&str, &windows::core::GUID, char); 7] = [
        ("Home", &FOLDERID_Profile, '\u{E80F}'),
        ("Desktop", &FOLDERID_Desktop, '\u{E8FC}'),
        ("Documents", &FOLDERID_Documents, '\u{E8A5}'),
        ("Downloads", &FOLDERID_Downloads, '\u{E896}'),
        ("Pictures", &FOLDERID_Pictures, '\u{E91B}'),
        ("Music", &FOLDERID_Music, '\u{E8D6}'),
        ("Videos", &FOLDERID_Videos, '\u{E714}'),
    ];
    for (name, id, glyph) in favourites {
        if let Some(path) = known_folder(id) {
            out.push(Place { name: name.into(), path, glyph, heading: out.is_empty().then_some("Favorites") });
        }
    }
    out.push(Place { name: "This PC".into(), path: THIS_PC.into(), glyph: '\u{E7F8}', heading: Some("Locations") });
    for d in dirlist::read(THIS_PC).unwrap_or_default() {
        out.push(Place { name: d.name, path: d.path, glyph: '\u{EDA2}', heading: None });
    }
    out.push(Place { name: "Recycle Bin".into(), path: TRASH.into(), glyph: '\u{E74D}', heading: None });
    out
}

/// A folder path the way we keep it: no trailing slash, except on a drive.
pub fn tidy(dir: &str) -> String {
    if dir == THIS_PC || dir == TRASH {
        return dir.to_string();
    }
    let d = dir.replace('/', "\\");
    let t = d.trim_end_matches('\\');
    if t.len() == 2 && t.ends_with(':') {
        format!("{t}\\")
    } else if t.is_empty() {
        d
    } else {
        t.to_string()
    }
}

/// The folders on the way down to `dir`: (name shown, path).
pub fn crumbs(dir: &str) -> Vec<(String, String)> {
    if dir == THIS_PC || dir == TRASH || dir.starts_with("\\\\") {
        return vec![(leaf(dir), dir.to_string())];
    }
    let mut out = vec![("This PC".to_string(), THIS_PC.to_string())];
    let mut path = String::new();
    for part in dir.split('\\').filter(|p| !p.is_empty()) {
        if !path.is_empty() && !path.ends_with('\\') {
            path.push('\\');
        }
        path.push_str(part);
        if path.len() == 2 {
            path.push('\\');
        }
        out.push((part.to_string(), path.clone()));
    }
    out
}

/// Which icon stands for an item: (cache key, the file to ask Windows about).
fn icon_source(item: &Item, drives: bool) -> (String, String) {
    if drives {
        return (item.path.to_lowercase(), item.path.clone());
    }
    if item.dir {
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        return ("<dir>".into(), windir);
    }
    match item.ext() {
        "" => ("<file>".into(), item.path.clone()),
        "exe" | "lnk" | "ico" | "url" | "scr" | "cur" | "msi" | "appref-ms" => (item.path.to_lowercase(), item.path.clone()),
        e => (format!(".{e}"), item.path.clone()),
    }
}

/// Window procedure of the file manager: no system frame, but its shadow,
/// round corners, resizing and snapping stay.
pub unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if wp.0 != 0 => {
            // A maximized window hangs over the screen edges by its frame.
            if IsZoomed(hwnd).as_bool() {
                let p = lp.0 as *mut NCCALCSIZE_PARAMS;
                let f = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                (*p).rgrc[0].left += f;
                (*p).rgrc[0].top += f;
                (*p).rgrc[0].right -= f;
                (*p).rgrc[0].bottom -= f;
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            if IsZoomed(hwnd).as_bool() {
                return LRESULT(HTCLIENT as isize);
            }
            let s = GetDpiForWindow(hwnd) as f32 / 96.0;
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            let edge = (6.0 * s) as i32;
            let (l, t, rt, b) = (pt.x < edge, pt.y < edge, pt.x >= r.right - edge, pt.y >= r.bottom - edge);
            let hit = match (l, t, rt, b) {
                (true, true, _, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, _, true, true) => HTBOTTOMRIGHT,
                (true, ..) => HTLEFT,
                (_, true, ..) => HTTOP,
                (_, _, true, _) => HTRIGHT,
                (_, _, _, true) => HTBOTTOM,
                _ => HTCLIENT,
            };
            LRESULT(hit as isize)
        }
        WM_GETMINMAXINFO => {
            let r = DefWindowProcW(hwnd, msg, wp, lp);
            let s = GetDpiForWindow(hwnd) as f32 / 96.0;
            let info = lp.0 as *mut MINMAXINFO;
            (*info).ptMinTrackSize = POINT { x: (MIN_W * s) as i32, y: (MIN_H * s) as i32 };
            r
        }
        // Moving and resizing run their own message loop: keep drawing meanwhile.
        WM_ENTERSIZEMOVE => {
            SetTimer(Some(hwnd), TIMER_PUMP, 10, None);
            app::wndproc(hwnd, msg, wp, lp)
        }
        WM_EXITSIZEMOVE => {
            let _ = KillTimer(Some(hwnd), TIMER_PUMP);
            app::wndproc(hwnd, msg, wp, lp)
        }
        WM_TIMER if wp.0 == TIMER_PUMP => {
            app::pump_frame();
            LRESULT(0)
        }
        WM_SIZE => {
            let r = app::wndproc(hwnd, msg, wp, lp);
            app::pump_frame();
            r
        }
        WM_FINDER_DRAG => {
            // Started here, outside the app's message handling, so that our
            // own windows (the Dock, this one) can take the drop.
            let paths = app::with_app(|a| a.finder.as_mut().map(|f| f.drag_begin()).unwrap_or_default()).unwrap_or_default();
            if !paths.is_empty() {
                SetTimer(Some(hwnd), TIMER_PUMP, 16, None);
                fsops::drag(hwnd, &paths);
                let _ = KillTimer(Some(hwnd), TIMER_PUMP);
            }
            app::with_app(|a| {
                if let Some(f) = a.finder.as_mut() {
                    f.drag_end();
                }
            });
            LRESULT(0)
        }
        _ => app::wndproc(hwnd, msg, wp, lp),
    }
}

struct Press {
    x: f32,
    y: f32,
    /// A click on an item that was already selected: the selection shrinks
    /// to it when the button comes up, unless a drag began.
    collapse: Option<usize>,
}

pub struct Finder {
    pub hwnd: HWND,
    surf: Option<Surface>,
    inp: Input,
    size: (i32, i32),
    dirty: bool,
    active: bool,
    tabs: Vec<Tab>,
    cur: usize,
    icon_view: bool,
    sort: SortBy,
    ascending: bool,
    show_hidden: bool,
    places: Vec<Place>,
    focus: Focus,
    rename: Option<(String, Field)>,
    /// A new folder to rename as soon as it shows up.
    rename_later: Option<String>,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    asked: Vec<String>,
    generation: u32,
    serial: u32,
    undo: Vec<Op>,
    /// Jobs under way that are themselves an undo (not to be undone again).
    undoing: Vec<Op>,
    press: Option<Press>,
    drag_paths: Vec<String>,
    /// Files being dragged: out of this window, or over it from elsewhere.
    dragging: Vec<String>,
    /// `dragging` came from another program (forgotten when the drag leaves).
    foreign: bool,
    drop_at: Option<DropAt>,
    quick: Option<Quick>,
    typed: (String, Instant),
}

impl Finder {
    pub fn new(cx: &mut Ctx, dir: Option<String>) -> Self {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
                CLASS,
                w!("Finder"),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_THICKFRAME,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(cx.hinst),
                None,
            )
            .expect("finder window")
        };
        unsafe {
            let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            let backdrop = DWMSBT_MAINWINDOW;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as *const _, 4);
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as *const _, 4);
            let dark = BOOL(cx.dark as i32);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        }
        droptarget::register(hwnd, hwnd);
        let f = &cx.cfg.finder;
        let sort = match f.sort.as_str() {
            "date" => SortBy::Date,
            "size" => SortBy::Size,
            "kind" => SortBy::Kind,
            _ => SortBy::Name,
        };
        let mut me = Self {
            hwnd,
            surf: None,
            inp: Input::default(),
            size: (0, 0),
            dirty: true,
            active: true,
            tabs: Vec::new(),
            cur: 0,
            icon_view: f.icon_view,
            sort,
            ascending: f.ascending,
            show_hidden: f.show_hidden,
            places: places(),
            focus: Focus::Files,
            rename: None,
            rename_later: None,
            icons: HashMap::new(),
            asked: Vec::new(),
            generation: 1,
            serial: 0,
            undo: Vec::new(),
            undoing: Vec::new(),
            press: None,
            drag_paths: Vec::new(),
            dragging: Vec::new(),
            foreign: false,
            drop_at: None,
            quick: None,
            typed: (String::new(), Instant::now()),
        };
        me.tabs.push(Tab::new(tidy(&dir.unwrap_or_else(home))));
        me.load(cx, 0, false);
        // Centred in the work area of the screen the pointer is on.
        let s = cx.s;
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let work = crate::win::monitors::work_at(pt.x, pt.y);
            let (ww, wh) = (work.right - work.left, work.bottom - work.top);
            let (w, h) = (((980.0 * s) as i32).min(ww - 40), ((620.0 * s) as i32).min(wh - 40));
            let _ = SetWindowPos(hwnd, None, work.left + (ww - w) / 2, work.top + (wh - h) / 2, w, h, SWP_NOZORDER | SWP_FRAMECHANGED);
            me.size = (w, h);
            me.surf = Surface::new(&cx.gfx, hwnd, w as u32, h as u32).ok();
        }
        me.front();
        me
    }

    /// Bring the window forward.
    pub fn front(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if IsIconic(self.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.active = true;
        self.dirty = true;
    }

    /// Show a folder: the tab that already has it, or a new one.
    pub fn open(&mut self, cx: &mut Ctx, dir: &str) {
        let dir = tidy(dir);
        match self.tabs.iter().position(|t| t.dir.eq_ignore_ascii_case(&dir)) {
            Some(i) => self.cur = i,
            None => {
                self.tabs.push(Tab::new(dir));
                self.cur = self.tabs.len() - 1;
                self.load(cx, self.cur, false);
            }
        }
        self.front();
    }

    /// Show a file in its folder, selected.
    pub fn reveal(&mut self, cx: &mut Ctx, path: &str) {
        let Some(dir) = dirlist::parent(path) else { return };
        self.open(cx, &dir);
        let tab = &mut self.tabs[self.cur];
        tab.select_later = vec![path.to_string()];
        Self::select_pending(tab);
        self.reveal_cursor(cx.s);
    }

    pub fn theme_changed(&mut self, cx: &Ctx) {
        unsafe {
            let dark = BOOL(cx.dark as i32);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        }
        self.dirty = true;
    }

    fn lay(&self, s: f32) -> Lay {
        Lay {
            s,
            w: self.size.0 as f32,
            h: self.size.1 as f32,
            side: SIDE * s,
            top: TOP * s,
            tabs: if self.tabs.len() > 1 { TABS * s } else { 0.0 },
            head: if self.icon_view { 0.0 } else { HEAD * s },
            foot: FOOT * s,
        }
    }

    fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }

    // ---- folders ----------------------------------------------------------

    /// Read a tab's folder again. `keep`: it is the same folder, so what is
    /// on show stays until the new list arrives.
    fn load(&mut self, cx: &Ctx, tab: usize, keep: bool) {
        self.serial += 2;
        let serial = self.serial;
        let t = &mut self.tabs[tab];
        t.list_id = serial;
        t.loading = true;
        if !keep {
            t.items.clear();
            t.order.clear();
            t.sel.clear();
            t.cursor = None;
            t.scroll = 0.0;
            t.error = None;
            t.watch_id = serial + 1;
            t.watch = Watch::start(cx.main, t.watch_id, &t.dir);
        }
        dirlist::list(cx.main, serial, t.dir.clone());
        self.dirty = true;
    }

    fn go(&mut self, cx: &Ctx, dir: &str) {
        let dir = tidy(dir);
        self.end_rename(cx, true);
        self.quick = None;
        let tab = self.tab();
        if tab.dir.eq_ignore_ascii_case(&dir) {
            return;
        }
        let old = std::mem::replace(&mut tab.dir, dir);
        tab.back.push(old);
        tab.forward.clear();
        tab.query = Field::default();
        self.focus = Focus::Files;
        self.forget_icons();
        self.load(cx, self.cur, false);
    }

    fn step(&mut self, cx: &Ctx, back: bool) {
        self.end_rename(cx, true);
        let tab = self.tab();
        let Some(dir) = (if back { tab.back.pop() } else { tab.forward.pop() }) else { return };
        let old = std::mem::replace(&mut tab.dir, dir);
        if back { tab.forward.push(old.clone()) } else { tab.back.push(old.clone()) }
        tab.query = Field::default();
        // Coming back out of a folder leaves it selected.
        tab.select_later = vec![old];
        self.load(cx, self.cur, false);
    }

    fn up(&mut self, cx: &Ctx) {
        let dir = self.tab().dir.clone();
        if dir == THIS_PC || dir == TRASH {
            return;
        }
        let parent = dirlist::parent(&dir).unwrap_or_else(|| THIS_PC.into());
        self.go(cx, &parent);
        self.tab().select_later = vec![dir];
    }

    /// Icons pile up while browsing; start afresh now and then.
    fn forget_icons(&mut self) {
        if self.icons.len() > 500 {
            self.icons.clear();
            self.asked.clear();
            self.generation += 1;
        }
    }

    /// A folder listing arrived.
    pub fn listing(&mut self, cx: &Ctx, l: Listing) {
        let Some(ti) = self.tabs.iter().position(|t| t.list_id == l.serial && t.dir == l.dir) else { return };
        let (sort, asc, hidden) = (self.sort, self.ascending, self.show_hidden);
        let tab = &mut self.tabs[ti];
        tab.loading = false;
        if let Some(dir) = l.spelled {
            tab.dir = dir;
        }
        let chosen: Vec<String> = tab.sel.iter().filter_map(|&i| tab.items.get(i).map(|it| it.path.clone())).collect();
        match l.items {
            Ok(items) => {
                tab.items = items;
                tab.error = None;
            }
            Err(e) => {
                tab.items.clear();
                tab.error = Some(e);
            }
        }
        tab.sel = tab.items.iter().enumerate().filter(|(_, it)| chosen.iter().any(|c| c.eq_ignore_ascii_case(&it.path))).map(|(i, _)| i).collect();
        tab.reorder(sort, asc, hidden);
        Self::select_pending(tab);
        if ti == self.cur {
            if let Some(path) = self.rename_later.take() {
                if self.tabs[ti].items.iter().any(|it| it.path.eq_ignore_ascii_case(&path)) {
                    self.begin_rename();
                } else {
                    self.rename_later = Some(path);
                }
            }
            self.reveal_cursor(cx.s);
            self.clamp_scroll(cx.s);
        }
        self.dirty = true;
    }

    /// Select what `select_later` names, if it is there by now.
    fn select_pending(tab: &mut Tab) {
        if tab.select_later.is_empty() {
            return;
        }
        let found: HashSet<usize> = tab.order.iter().copied().filter(|&i| tab.select_later.iter().any(|p| p.eq_ignore_ascii_case(&tab.items[i].path))).collect();
        if !found.is_empty() {
            tab.sel = found;
            tab.cursor = tab.order.iter().position(|i| tab.sel.contains(i));
            tab.anchor = tab.cursor.unwrap_or(0);
            tab.select_later.clear();
        }
    }

    /// Something changed in a watched folder.
    pub fn dir_changed(&mut self, cx: &Ctx, serial: u32) {
        if let Some(ti) = self.tabs.iter().position(|t| t.watch_id == serial) {
            self.load(cx, ti, true);
        }
    }

    // ---- file jobs --------------------------------------------------------

    fn run(&mut self, cx: &Ctx, op: Op) {
        let empty = match &op {
            Op::Copy(l) | Op::Move(l) => l.is_empty(),
            Op::Trash(l) | Op::Restore(l) | Op::Untrash(l) => l.is_empty(),
            _ => false,
        };
        if !empty {
            fsops::run(cx.main, self.hwnd, op);
        }
    }

    /// A file job finished.
    pub fn op_done(&mut self, cx: &Ctx, done: Done) {
        if done.ok {
            if let Some(i) = self.undoing.iter().position(|o| *o == done.op) {
                self.undoing.remove(i);
            } else if let Some(back) = done.op.undo() {
                self.undo.push(back);
                if self.undo.len() > 40 {
                    self.undo.remove(0);
                }
            }
            let results = done.op.results();
            if !results.is_empty() {
                let dir = dirlist::parent(&results[0]).unwrap_or_default();
                for t in self.tabs.iter_mut().filter(|t| t.dir.eq_ignore_ascii_case(&dir)) {
                    t.select_later = results.clone();
                }
            }
            if let Op::NewFolder(dir, name) = &done.op {
                self.rename_later = Some(fsops::join(dir, name));
            }
        } else {
            self.undoing.retain(|o| *o != done.op);
        }
        for ti in 0..self.tabs.len() {
            self.load(cx, ti, true);
        }
    }

    fn exists_in(dir: &str) -> impl Fn(&str) -> bool + '_ {
        move |name| Path::new(&fsops::join(dir, name)).exists()
    }

    /// Bring files into `dest`, moving or copying them.
    fn bring(&mut self, cx: &Ctx, files: &[String], dest: &str, moving: bool) {
        let op = if dest == TRASH {
            Op::Trash(files.to_vec())
        } else if dest == THIS_PC {
            return;
        } else if moving {
            Op::Move(fsops::plan_move(files, dest))
        } else {
            Op::Copy(fsops::plan_copy(files, dest, Self::exists_in(dest)))
        };
        self.run(cx, op);
    }

    // ---- actions ----------------------------------------------------------

    pub fn act(&mut self, cx: &mut Ctx, act: Act) {
        self.dirty = true;
        let special = self.tab().special();
        let in_trash = self.tab().dir == TRASH;
        let dir = self.tab().dir.clone();
        let sel = self.tab().selected();
        match act {
            Act::Open => {
                let tab = &self.tabs[self.cur];
                let chosen: Vec<usize> = tab.order.iter().copied().filter(|i| tab.sel.contains(i)).collect();
                for i in chosen {
                    if self.open_item(cx, i) {
                        break;
                    }
                }
            }
            Act::OpenInTab => {
                if let Some(i) = self.tab().first_selected() {
                    let it = self.tab().items[i].clone();
                    if it.dir && !in_trash {
                        self.tabs.push(Tab::new(tidy(&it.path)));
                        self.cur = self.tabs.len() - 1;
                        self.load(cx, self.cur, false);
                    }
                }
            }
            Act::QuickLook => match self.quick {
                Some(_) => self.quick = None,
                None => self.look(cx),
            },
            Act::Rename if !special => self.begin_rename(),
            Act::Trash if !special => self.run(cx, Op::Trash(sel)),
            Act::Duplicate if !special => {
                let plan = fsops::plan_copy(&sel, &dir, Self::exists_in(&dir));
                self.run(cx, Op::Copy(plan));
            }
            Act::Copy | Act::Cut if !special && !sel.is_empty() => {
                fsops::to_clipboard(&sel, act == Act::Cut);
            }
            Act::Paste if !special => {
                if let Some((files, cut)) = fsops::from_clipboard() {
                    self.bring(cx, &files, &dir, cut);
                }
            }
            Act::CopyPath => {
                let text = if sel.is_empty() { dir } else { sel.join("\r\n") };
                crate::util::set_clipboard(&text);
            }
            Act::NewFolder if !special => {
                let name = dirlist::free_name("untitled folder", Self::exists_in(&dir));
                self.run(cx, Op::NewFolder(dir, name));
            }
            Act::Sort(by) => {
                if self.sort == by {
                    self.ascending = !self.ascending;
                } else {
                    self.sort = by;
                    // Newest and largest first is what one usually wants.
                    self.ascending = !matches!(by, SortBy::Date | SortBy::Size);
                }
                self.resort();
                self.save(cx);
            }
            Act::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.resort();
                self.save(cx);
            }
            Act::Properties => {
                let target = sel.first().cloned().unwrap_or(dir);
                if target != THIS_PC && target != TRASH {
                    fsops::properties(self.hwnd, &target);
                }
            }
            Act::PutBack if in_trash => self.run(cx, Op::Restore(sel)),
            Act::EmptyTrash => self.run(cx, Op::EmptyTrash),
            Act::Refresh => {
                self.places = places();
                self.load(cx, self.cur, true);
            }
            Act::Undo => {
                if let Some(op) = self.undo.pop() {
                    self.undoing.push(op.clone());
                    self.run(cx, op);
                }
            }
            Act::SelectAll => {
                let tab = self.tab();
                tab.sel = tab.order.iter().copied().collect();
            }
            Act::NewTab => {
                self.end_rename(cx, true);
                self.tabs.push(Tab::new(dir));
                self.cur = self.tabs.len() - 1;
                self.load(cx, self.cur, false);
            }
            Act::CloseTab => {
                self.end_rename(cx, true);
                if self.tabs.len() <= 1 {
                    cx.cmds.push(Cmd::CloseFinder);
                } else {
                    self.tabs.remove(self.cur);
                    self.cur = self.cur.min(self.tabs.len() - 1);
                }
            }
            Act::Up => self.up(cx),
            Act::Back => self.step(cx, true),
            Act::Forward => self.step(cx, false),
            Act::Go(d) => self.go(cx, &d),
            _ => {}
        }
    }

    fn resort(&mut self) {
        let (sort, asc, hidden) = (self.sort, self.ascending, self.show_hidden);
        for t in &mut self.tabs {
            t.reorder(sort, asc, hidden);
        }
    }

    /// Remember the view for next time.
    fn save(&self, cx: &mut Ctx) {
        let f = &mut cx.cfg.finder;
        f.icon_view = self.icon_view;
        f.show_hidden = self.show_hidden;
        f.ascending = self.ascending;
        f.sort = match self.sort {
            SortBy::Name => "name",
            SortBy::Date => "date",
            SortBy::Size => "size",
            SortBy::Kind => "kind",
        }
        .into();
        cx.cfg.save();
    }

    /// Open one item. Returns true when that changed the folder on show.
    fn open_item(&mut self, cx: &Ctx, i: usize) -> bool {
        let Some(it) = self.tab().items.get(i).cloned() else { return false };
        if self.tab().dir == TRASH {
            return false;
        }
        if it.dir {
            self.go(cx, &it.path);
            return true;
        }
        // A shortcut to a folder opens here, not in Explorer.
        if it.ext() == "lnk" {
            if let Some(target) = icons::link_target(&it.path).filter(|t| Path::new(t).is_dir()) {
                self.go(cx, &target);
                return true;
            }
        }
        crate::util::shell_open(&it.path);
        false
    }

    fn begin_rename(&mut self) {
        let tab = &self.tabs[self.cur];
        if tab.special() {
            return;
        }
        let Some(i) = tab.first_selected() else { return };
        let it = &tab.items[i];
        // Like Finder: the name is selected, the extension is not.
        let stem = if it.dir { it.name.chars().count() } else { it.name.rfind('.').filter(|&d| d > 0).map_or(it.name.chars().count(), |d| it.name[..d].chars().count()) };
        self.rename = Some((it.path.clone(), Field::with(&it.name, stem)));
        self.focus = Focus::Rename;
        self.dirty = true;
    }

    fn end_rename(&mut self, cx: &Ctx, keep: bool) {
        let Some((path, field)) = self.rename.take() else { return };
        self.focus = Focus::Files;
        self.dirty = true;
        let name = field.string().trim().to_string();
        let bad = name.is_empty() || name.chars().any(|c| "\\/:*?\"<>|".contains(c));
        if keep && !bad && name != leaf(&path) {
            self.run(cx, Op::Rename(path, name));
        }
    }

    // ---- Quick Look -------------------------------------------------------

    fn look(&mut self, cx: &Ctx) {
        let tab = &self.tabs[self.cur];
        let Some(i) = tab.first_selected() else {
            self.quick = None;
            return;
        };
        let it = &tab.items[i];
        if self.quick.as_ref().is_some_and(|q| q.path == it.path) {
            return;
        }
        self.serial += 2;
        let wants = !it.dir && tab.dir != THIS_PC;
        if wants {
            quicklook::load(cx.main, self.serial, it.path.clone(), it.ext().to_string(), (900.0 * cx.s) as u32);
        }
        self.quick = Some(Quick { path: it.path.clone(), serial: self.serial, loading: wants, image: None, text: None });
        self.dirty = true;
    }

    /// A preview came back from its thread.
    pub fn preview_ready(&mut self, cx: &Ctx, l: Loaded) {
        let Some(q) = self.quick.as_mut().filter(|q| q.serial == l.serial) else { return };
        q.loading = false;
        match l.content {
            Content::Image(w, h, px) => q.image = cx.gfx.create_bitmap(w, h, &px).map(|b| (b, w as f32, h as f32)),
            Content::Text(lines) => q.text = Some(lines),
            Content::Nothing => {}
        }
        self.dirty = true;
    }

    // ---- icons ------------------------------------------------------------

    pub fn icon_ready(&mut self, generation: u32, index: usize, bmp: Option<ID2D1Bitmap>) {
        if generation != self.generation & 0xFF_FFFF {
            return;
        }
        if let Some(key) = self.asked.get(index) {
            self.icons.insert(key.clone(), bmp);
            self.dirty = true;
        }
    }

    // ---- mouse ------------------------------------------------------------

    /// Position in `order` of the item at a window point.
    fn hit(&self, l: &Lay, x: f32, y: f32) -> Option<usize> {
        let body = l.body();
        if !inside(&body, x, y) {
            return None;
        }
        let tab = &self.tabs[self.cur];
        let s = l.s;
        let pos = if self.icon_view {
            let cell = CELL * s;
            let (cx0, cy0) = (x - body.left - 8.0 * s, y - body.top - 8.0 * s + tab.scroll);
            if cx0 < 0.0 || cy0 < 0.0 {
                return None;
            }
            let (col, row) = ((cx0 / cell) as usize, (cy0 / cell) as usize);
            if col >= l.cols() {
                return None;
            }
            row * l.cols() + col
        } else {
            let ry = y - body.top - 4.0 * s + tab.scroll;
            if ry < 0.0 {
                return None;
            }
            (ry / (ROW * s)) as usize
        };
        (pos < tab.order.len()).then_some(pos)
    }

    fn place_rects(&self, l: &Lay) -> Vec<D2D_RECT_F> {
        let s = l.s;
        let mut y = l.top;
        self.places
            .iter()
            .map(|p| {
                if p.heading.is_some() {
                    y += 26.0 * s;
                }
                let r = rect(8.0 * s, y, l.side - 16.0 * s, 28.0 * s);
                y += 29.0 * s;
                r
            })
            .collect()
    }

    fn content_height(&self, l: &Lay) -> f32 {
        let n = self.tabs[self.cur].order.len();
        if self.icon_view {
            n.div_ceil(l.cols()) as f32 * CELL * l.s + 16.0 * l.s
        } else {
            n as f32 * ROW * l.s + 8.0 * l.s
        }
    }

    fn clamp_scroll(&mut self, s: f32) {
        let l = self.lay(s);
        let body = l.body();
        let max = (self.content_height(&l) - (body.bottom - body.top)).max(0.0);
        let tab = self.tab();
        tab.scroll = tab.scroll.clamp(0.0, max);
    }

    /// Scroll so the keyboard's item is in view.
    fn reveal_cursor(&mut self, s: f32) {
        let l = self.lay(s);
        let body = l.body();
        let view = body.bottom - body.top;
        let icon_view = self.icon_view;
        let tab = self.tab();
        let Some(pos) = tab.cursor else { return };
        let (top, h) = if icon_view { ((pos / l.cols()) as f32 * CELL * s + 8.0 * s, CELL * s) } else { (pos as f32 * ROW * s + 4.0 * s, ROW * s) };
        if top < tab.scroll {
            tab.scroll = top - 4.0 * s;
        } else if top + h > tab.scroll + view {
            tab.scroll = top + h - view + 4.0 * s;
        }
        self.clamp_scroll(s);
    }

    /// Returns true when the click was fully dealt with here.
    fn mouse_down(&mut self, cx: &mut Ctx, x: f32, y: f32, double: bool) -> bool {
        let l = self.lay(cx.s);
        if self.quick.take().is_some() {
            self.dirty = true;
            return true;
        }
        if y < l.top && !l.controls().iter().any(|r| inside(r, x, y)) {
            self.end_rename(cx, true);
            unsafe {
                if double {
                    post_zoom(self.hwnd);
                } else {
                    // Posted, so the move runs outside our own message handling.
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let lp = LPARAM(((pt.y as u16 as isize) << 16) | pt.x as u16 as isize);
                    let _ = PostMessageW(Some(self.hwnd), WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), lp);
                }
            }
            return true;
        }
        if inside(&l.search(), x, y) {
            self.end_rename(cx, true);
            self.focus = Focus::Search;
            self.dirty = true;
            return false;
        }
        if !inside(&l.body(), x, y) {
            self.end_rename(cx, true);
            if self.focus == Focus::Search {
                self.focus = Focus::Files;
            }
            return false;
        }
        self.end_rename(cx, true);
        self.focus = Focus::Files;
        self.dirty = true;
        let (ctrl, shift) = (key_down(VK_CONTROL), key_down(VK_SHIFT));
        let hit = self.hit(&l, x, y);
        self.press = None;
        match hit {
            Some(pos) => {
                let idx = self.tab().order[pos];
                if double && !ctrl && !shift {
                    self.open_item(cx, idx);
                    return false;
                }
                let tab = self.tab();
                let was = tab.sel.contains(&idx);
                if ctrl {
                    if !tab.sel.remove(&idx) {
                        tab.sel.insert(idx);
                    }
                    tab.cursor = Some(pos);
                    tab.anchor = pos;
                } else if shift {
                    tab.select_range(pos);
                } else if !was {
                    tab.select_only(pos);
                } else {
                    tab.cursor = Some(pos);
                }
                self.press = Some(Press { x, y, collapse: (was && !ctrl && !shift).then_some(pos) });
            }
            None => {
                if !ctrl && !shift {
                    self.tab().sel.clear();
                }
            }
        }
        false
    }

    fn mouse_move(&mut self, cx: &Ctx, x: f32, y: f32) {
        let Some(p) = &self.press else { return };
        let far = (x - p.x).abs().max((y - p.y).abs()) > 6.0 * cx.s;
        if !far || !self.inp.down {
            return;
        }
        self.press = None;
        let tab = &self.tabs[self.cur];
        if tab.special() || tab.sel.is_empty() {
            return;
        }
        self.drag_paths = tab.selected();
        unsafe {
            let _ = ReleaseCapture();
            self.inp.on_msg(self.hwnd, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(self.hwnd), WM_FINDER_DRAG, WPARAM(0), LPARAM(0));
        }
    }

    /// The drag is about to start: hand over what is dragged.
    pub fn drag_begin(&mut self) -> Vec<String> {
        self.dragging = std::mem::take(&mut self.drag_paths);
        self.dragging.clone()
    }

    pub fn drag_end(&mut self) {
        self.dragging.clear();
        self.foreign = false;
        self.drop_at = None;
        self.dirty = true;
    }

    fn context_menu(&mut self, cx: &mut Ctx, menu: &mut Menu, x: f32, y: f32) {
        let l = self.lay(cx.s);
        if !inside(&l.body(), x, y) {
            return;
        }
        self.end_rename(cx, true);
        let hit = self.hit(&l, x, y);
        let (sort, asc, hidden) = (self.sort, self.ascending, self.show_hidden);
        let tab = self.tab();
        match hit {
            Some(pos) if !tab.sel.contains(&tab.order[pos]) => tab.select_only(pos),
            None => tab.sel.clear(),
            _ => {}
        }
        let n = tab.sel.len();
        let one_dir = n == 1 && tab.first_selected().is_some_and(|i| tab.items[i].dir);
        let item = |label: &str, act: Act| MenuItem::new(label, Cmd::Finder(act));
        let mut items = Vec::new();
        if tab.dir == TRASH {
            if n > 0 {
                items.push(item("Put Back", Act::PutBack));
                items.push(item("Quick Look", Act::QuickLook));
                items.push(MenuItem::sep());
            }
            items.push(item("Empty Recycle Bin…", Act::EmptyTrash));
        } else if tab.dir == THIS_PC {
            if n > 0 {
                items.push(item("Open", Act::Open));
                items.push(item("Open in New Tab", Act::OpenInTab));
                items.push(item("Properties", Act::Properties));
            }
        } else if n > 0 {
            items.push(item("Open", Act::Open));
            if one_dir {
                items.push(item("Open in New Tab", Act::OpenInTab));
            }
            items.push(item("Quick Look", Act::QuickLook));
            items.push(MenuItem::sep());
            if n == 1 {
                items.push(item("Rename", Act::Rename));
            }
            items.push(item("Duplicate", Act::Duplicate));
            items.push(item("Move to Recycle Bin", Act::Trash));
            items.push(MenuItem::sep());
            items.push(item("Copy", Act::Copy));
            items.push(item("Cut", Act::Cut));
            items.push(item("Copy Path", Act::CopyPath));
            items.push(MenuItem::sep());
            items.push(item("Properties", Act::Properties));
        } else {
            items.push(item("New Folder", Act::NewFolder));
            items.push(item("Paste", Act::Paste));
            items.push(MenuItem::sep());
            for (label, by) in [("Sort by Name", SortBy::Name), ("Sort by Date", SortBy::Date), ("Sort by Size", SortBy::Size), ("Sort by Kind", SortBy::Kind)] {
                let arrow = if sort == by { if asc { "  ↑" } else { "  ↓" } } else { "" };
                items.push(MenuItem::check(&format!("{label}{arrow}"), Cmd::Finder(Act::Sort(by)), sort == by));
            }
            items.push(MenuItem::check("Show Hidden Files", Cmd::Finder(Act::ToggleHidden), hidden));
            items.push(MenuItem::sep());
            items.push(item("Copy Path", Act::CopyPath));
            items.push(item("Properties", Act::Properties));
        }
        if items.is_empty() {
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        menu.show(cx, items, pt.x, pt.y, Anchor::At, MENU_TAG);
        self.dirty = true;
    }

    // ---- dropping files here ---------------------------------------------

    /// Where a drop at a window point would go: (highlight, folder).
    fn drop_target(&self, l: &Lay, x: f32, y: f32) -> Option<(DropAt, String)> {
        let tab = &self.tabs[self.cur];
        if let Some(i) = self.place_rects(l).iter().position(|r| inside(r, x, y)) {
            let path = &self.places[i].path;
            return (path != THIS_PC).then(|| (DropAt::Place(i), path.clone()));
        }
        if !inside(&l.body(), x, y) && y < l.top + l.tabs {
            return None;
        }
        if let Some(pos) = self.hit(l, x, y) {
            let i = tab.order[pos];
            let it = &tab.items[i];
            // A folder takes the drop, unless it is one of those being dragged.
            if it.dir && tab.dir != TRASH && !self.dragging.iter().any(|d| d.eq_ignore_ascii_case(&it.path)) {
                return Some((DropAt::Item(i), it.path.clone()));
            }
        }
        (tab.dir != THIS_PC).then(|| (DropAt::Here, tab.dir.clone()))
    }

    /// Move rather than copy? Same drive moves, another copies; Shift and
    /// Ctrl decide otherwise.
    fn moves(files: &[String], dest: &str) -> bool {
        if dest == TRASH || key_down(VK_SHIFT) {
            true
        } else if key_down(VK_CONTROL) {
            false
        } else {
            files.first().is_some_and(|f| fsops::same_drive(f, dest))
        }
    }

    fn dnd(&mut self, cx: &Ctx, what: usize, lp: LPARAM) -> u32 {
        let l = self.lay(cx.s);
        let client = |sx: i32, sy: i32| {
            let mut pt = POINT { x: sx, y: sy };
            unsafe {
                let _ = ScreenToClient(self.hwnd, &mut pt);
            }
            (pt.x as f32, pt.y as f32)
        };
        self.dirty = true;
        match what {
            DND_OVER => {
                if self.dragging.is_empty() {
                    self.dragging = droptarget::dragged();
                    self.foreign = true;
                }
                let (sx, sy) = droptarget::unpack(lp);
                let (x, y) = client(sx, sy);
                let Some((at, dest)) = self.drop_target(&l, x, y) else {
                    self.drop_at = None;
                    return DROPEFFECT_NONE.0;
                };
                let moving = Self::moves(&self.dragging, &dest);
                // Our own files dropped back where they are: nothing to do.
                let pointless = moving && self.dragging.first().is_some_and(|f| dirlist::parent(f).is_some_and(|p| p.eq_ignore_ascii_case(&dest)));
                if pointless {
                    self.drop_at = None;
                    return DROPEFFECT_NONE.0;
                }
                self.drop_at = Some(at);
                if moving { DROPEFFECT_MOVE.0 } else { DROPEFFECT_COPY.0 }
            }
            DND_DROP => {
                let d = *unsafe { Box::from_raw(lp.0 as *mut Dropped) };
                self.drop_at = None;
                if std::mem::take(&mut self.foreign) {
                    self.dragging.clear();
                }
                let (x, y) = client(d.x, d.y);
                let Some((_, dest)) = self.drop_target(&l, x, y) else { return DROPEFFECT_NONE.0 };
                let moving = Self::moves(&d.files, &dest);
                self.bring(cx, &d.files, &dest, moving);
                // We do a move ourselves, so the source must not delete anything.
                if moving { DROPEFFECT_NONE.0 } else { DROPEFFECT_COPY.0 }
            }
            _ => {
                debug_assert_eq!(what, DND_LEAVE);
                self.drop_at = None;
                if std::mem::take(&mut self.foreign) {
                    self.dragging.clear();
                }
                DROPEFFECT_NONE.0
            }
        }
    }

    // ---- keyboard ---------------------------------------------------------

    fn move_cursor(&mut self, s: f32, to: isize, extend: bool) {
        let tab = self.tab();
        if tab.order.is_empty() {
            return;
        }
        let pos = to.clamp(0, tab.order.len() as isize - 1) as usize;
        if extend {
            tab.select_range(pos);
        } else {
            tab.select_only(pos);
        }
        self.reveal_cursor(s);
    }

    /// Returns true when the key was used.
    fn key(&mut self, cx: &mut Ctx, vk: u16, alt: bool) -> bool {
        let (ctrl, shift) = (key_down(VK_CONTROL), key_down(VK_SHIFT));
        let k = VIRTUAL_KEY(vk);
        self.dirty = true;
        if self.quick.is_some() && (k == VK_ESCAPE || k == VK_SPACE) {
            self.quick = None;
            return true;
        }
        match self.focus {
            Focus::Rename => {
                match k {
                    VK_RETURN => self.end_rename(cx, true),
                    VK_ESCAPE => self.end_rename(cx, false),
                    _ => {
                        if let Some((_, f)) = &mut self.rename {
                            f.key(vk, shift, ctrl);
                        }
                    }
                }
                return true;
            }
            Focus::Search => {
                match k {
                    VK_ESCAPE => {
                        self.tab().query = Field::default();
                        self.resort();
                        self.focus = Focus::Files;
                    }
                    VK_RETURN | VK_DOWN => {
                        self.focus = Focus::Files;
                        if self.tab().sel.is_empty() {
                            self.move_cursor(cx.s, 0, false);
                        }
                    }
                    _ => {
                        if self.tab().query.key(vk, shift, ctrl) && k == VK_DELETE {
                            self.resort();
                        }
                    }
                }
                return true;
            }
            Focus::Files => {}
        }
        let l = self.lay(cx.s);
        let cols = if self.icon_view { l.cols() as isize } else { 1 };
        let body = l.body();
        let page = (((body.bottom - body.top) / (if self.icon_view { CELL } else { ROW } * cx.s)) as isize).max(1) * cols;
        let at = self.tab().cursor.map(|c| c as isize);
        let last = self.tab().order.len() as isize - 1;
        let letter = |c: char| vk == c as u16;
        match k {
            VK_UP if alt => self.act(cx, Act::Up),
            VK_LEFT if alt => self.act(cx, Act::Back),
            VK_RIGHT if alt => self.act(cx, Act::Forward),
            VK_RETURN if alt => self.act(cx, Act::Properties),
            _ if alt => return false,
            VK_DOWN => self.move_cursor(cx.s, at.map_or(0, |c| c + cols), shift),
            VK_UP => self.move_cursor(cx.s, at.map_or(last, |c| if c - cols < 0 { c } else { c - cols }), shift),
            VK_RIGHT if self.icon_view => self.move_cursor(cx.s, at.map_or(0, |c| c + 1), shift),
            VK_LEFT if self.icon_view => self.move_cursor(cx.s, at.map_or(0, |c| c - 1), shift),
            VK_HOME => self.move_cursor(cx.s, 0, shift),
            VK_END => self.move_cursor(cx.s, last, shift),
            VK_NEXT => self.move_cursor(cx.s, at.unwrap_or(0) + page, shift),
            VK_PRIOR => self.move_cursor(cx.s, at.unwrap_or(0) - page, shift),
            VK_RETURN => self.act(cx, Act::Open),
            VK_F2 => self.act(cx, Act::Rename),
            VK_DELETE => self.act(cx, Act::Trash),
            VK_F5 => self.act(cx, Act::Refresh),
            VK_SPACE => self.act(cx, Act::QuickLook),
            VK_ESCAPE => {
                let tab = self.tab();
                if tab.query.text.is_empty() {
                    tab.sel.clear();
                } else {
                    tab.query = Field::default();
                    self.resort();
                }
            }
            VK_TAB if ctrl => self.cur = (self.cur + 1) % self.tabs.len(),
            VK_OEM_PERIOD if ctrl && shift => self.act(cx, Act::ToggleHidden),
            _ if ctrl && shift && letter('N') => self.act(cx, Act::NewFolder),
            _ if ctrl && shift && letter('C') => self.act(cx, Act::CopyPath),
            _ if ctrl && letter('C') => self.act(cx, Act::Copy),
            _ if ctrl && letter('X') => self.act(cx, Act::Cut),
            _ if ctrl && letter('V') => self.act(cx, Act::Paste),
            _ if ctrl && letter('Z') => self.act(cx, Act::Undo),
            _ if ctrl && letter('A') => self.act(cx, Act::SelectAll),
            _ if ctrl && letter('D') => self.act(cx, Act::Duplicate),
            _ if ctrl && letter('T') => self.act(cx, Act::NewTab),
            _ if ctrl && letter('W') => self.act(cx, Act::CloseTab),
            _ if ctrl && letter('F') => self.focus = Focus::Search,
            _ if ctrl && (letter('1') || letter('2')) => {
                self.icon_view = letter('2');
                self.save(cx);
                self.reveal_cursor(cx.s);
            }
            _ => return false,
        }
        // With Quick Look open, it follows the selection.
        if self.quick.is_some() {
            self.look(cx);
        }
        true
    }

    fn char(&mut self, cx: &mut Ctx, c: char) {
        self.dirty = true;
        match self.focus {
            Focus::Rename => {
                if let Some((_, f)) = &mut self.rename {
                    match c {
                        '\u{8}' => f.backspace(),
                        c if !c.is_control() => f.insert(c),
                        _ => {}
                    }
                }
            }
            Focus::Search => {
                let q = &mut self.tab().query;
                match c {
                    '\u{8}' => q.backspace(),
                    c if !c.is_control() => q.insert(c),
                    _ => return,
                }
                self.tab().scroll = 0.0;
                self.resort();
            }
            Focus::Files => match c {
                '\u{8}' => self.act(cx, Act::Up),
                c if !c.is_control() && (c != ' ' || !self.typed.0.is_empty()) => {
                    // Typing a name jumps to it.
                    if self.typed.1.elapsed().as_millis() > 900 {
                        self.typed.0.clear();
                    }
                    if c == ' ' && self.typed.0.is_empty() {
                        return;
                    }
                    self.typed.0.extend(c.to_lowercase());
                    self.typed.1 = Instant::now();
                    let tab = &self.tabs[self.cur];
                    if let Some(pos) = tab.order.iter().position(|&i| tab.items[i].lower.starts_with(&self.typed.0)) {
                        self.move_cursor(cx.s, pos as isize, false);
                    }
                }
                _ => {}
            },
        }
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, menu: &mut Menu, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
        match msg {
            WM_MOUSEACTIVATE => return Some(LRESULT(MA_ACTIVATE as isize)),
            WM_ACTIVATE => {
                self.active = (wp.0 & 0xFFFF) as u32 != WA_INACTIVE;
                self.dirty = true;
                return Some(LRESULT(0));
            }
            WM_CLOSE => {
                cx.cmds.push(Cmd::CloseFinder);
                return Some(LRESULT(0));
            }
            WM_SIZE => {
                let (w, h) = ((lp.0 & 0xFFFF) as i32, ((lp.0 >> 16) & 0xFFFF) as i32);
                if w > 0 && h > 0 {
                    if let Some(surf) = &mut self.surf {
                        surf.resize(&cx.gfx, w as u32, h as u32);
                    }
                    self.size = (w, h);
                    self.clamp_scroll(cx.s);
                    self.dirty = true;
                }
                return Some(LRESULT(0));
            }
            WM_APP_DND => return Some(LRESULT(self.dnd(cx, wp.0, lp) as isize)),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let used = self.key(cx, wp.0 as u16, msg == WM_SYSKEYDOWN);
                // Unused Alt keys go on to Windows (Alt+F4, Alt+Space).
                return (used || msg == WM_KEYDOWN).then_some(LRESULT(0));
            }
            WM_CHAR => {
                if let Some(c) = char::from_u32(wp.0 as u32) {
                    self.char(cx, c);
                }
                return Some(LRESULT(0));
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                if self.mouse_down(cx, x, y, msg == WM_LBUTTONDBLCLK) {
                    return Some(LRESULT(0));
                }
            }
            WM_MOUSEMOVE => self.mouse_move(cx, x, y),
            WM_LBUTTONUP => {
                if let Some(pos) = self.press.take().and_then(|p| p.collapse) {
                    self.tab().select_only(pos);
                }
                if self.quick.is_some() {
                    self.look(cx);
                }
            }
            WM_RBUTTONUP => {
                self.context_menu(cx, menu, x, y);
                return Some(LRESULT(0));
            }
            _ => {}
        }
        if self.inp.on_msg(hwnd, msg, wp, lp) {
            self.dirty = true;
            return Some(LRESULT(0));
        }
        None
    }

    // ---- drawing ----------------------------------------------------------

    pub fn needs_frame(&self) -> bool {
        self.dirty || self.inp.dragging()
    }

    pub fn frame(&mut self, cx: &mut Ctx) {
        self.dirty = false;
        // A size change that reached us while we were busy (and so went unseen).
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut client);
        }
        if client.right > 0 && client.bottom > 0 && (client.right, client.bottom) != self.size {
            self.size = (client.right, client.bottom);
            if let Some(surf) = &mut self.surf {
                surf.resize(&cx.gfx, client.right as u32, client.bottom as u32);
            }
            self.clamp_scroll(cx.s);
        }
        let Some(surf) = self.surf.take() else { return };
        let l = self.lay(cx.s);
        let s = l.s;
        let mut acts: Vec<Act> = Vec::new();
        let mut switch_tab = None;
        let mut close_tab = None;
        let mut view = None;
        let rects = self.place_rects(&l);
        surf.begin(&cx.gfx);
        {
            let mut ui = Ui { cx, inp: &mut self.inp, a: 1.0 };
            let dark = ui.cx.dark;
            let content_bg = if dark { rgba(0.12, 0.12, 0.13, 1.0) } else { rgba(1.0, 1.0, 1.0, 1.0) };
            ui.cx.gfx.fill_rect(rect(l.side, 0.0, l.w - l.side, l.h), content_bg);
            let line = ui.ink(0.1);
            ui.cx.gfx.line(l.side, 0.0, l.side, l.h, 1.0, line);

            // Window buttons.
            let lights = [(1.0, 0.37, 0.34), (1.0, 0.74, 0.18), (0.16, 0.78, 0.25)];
            let over_lights = ui.hover(rect(0.0, 0.0, 80.0 * s, 40.0 * s));
            for (i, (r, g, b)) in lights.iter().enumerate() {
                let x = 20.0 * s + i as f32 * 20.0 * s;
                let c = if self.active || over_lights { rgba(*r, *g, *b, 1.0) } else { ui.ink(0.2) };
                ui.cx.gfx.fill_circle(x, 24.0 * s, 6.0 * s, c);
                if ui.clicked(rect(x - 9.0 * s, 15.0 * s, 18.0 * s, 18.0 * s)) {
                    unsafe {
                        match i {
                            0 => ui.cx.cmds.push(Cmd::CloseFinder),
                            1 => {
                                let _ = PostMessageW(Some(self.hwnd), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
                            }
                            _ => {
                                post_zoom(self.hwnd);
                            }
                        }
                    }
                }
            }

            let tab = &self.tabs[self.cur];

            // Sidebar.
            for (i, (p, r)) in self.places.iter().zip(&rects).enumerate() {
                if let Some(h) = p.heading {
                    ui.dim_label(h, 11.0, rect(r.left + 8.0 * s, r.top - 24.0 * s, r.right - r.left, 22.0 * s), -1);
                }
                let here = tab.dir.eq_ignore_ascii_case(&p.path);
                let dropping = self.drop_at == Some(DropAt::Place(i));
                if dropping {
                    ui.cx.gfx.fill_rrect(*r, 6.0 * s, ACCENT);
                } else if here {
                    let c = ui.ink(0.11);
                    ui.cx.gfx.fill_rrect(*r, 6.0 * s, c);
                } else if ui.hover(*r) {
                    let c = ui.ink(0.06);
                    ui.cx.gfx.fill_rrect(*r, 6.0 * s, c);
                }
                let fg = if dropping { rgba(1.0, 1.0, 1.0, 1.0) } else { ui.ink(0.88) };
                let tint = if dropping { fg } else { ACCENT };
                ui.glyph(p.glyph, 13.0, rect(r.left + 4.0 * s, r.top, 26.0 * s, r.bottom - r.top), tint);
                ui.text(&p.name, 13.0, 400, rect(r.left + 32.0 * s, r.top, r.right - r.left - 36.0 * s, r.bottom - r.top), -1, fg);
                if ui.clicked(*r) {
                    acts.push(Act::Go(p.path.clone()));
                }
            }

            // Toolbar.
            for (r, glyph, on, act) in [(l.back(), '\u{E76B}', !tab.back.is_empty(), Act::Back), (l.forward(), '\u{E76C}', !tab.forward.is_empty(), Act::Forward)] {
                if on && ui.hover(r) {
                    let c = ui.ink(0.08);
                    ui.cx.gfx.fill_rrect(r, 6.0 * s, c);
                }
                let c = ui.ink(if on { 0.8 } else { 0.25 });
                ui.glyph(glyph, 12.0, r, c);
                if ui.clicked(r) && on {
                    acts.push(act);
                }
            }
            let title_x = l.side + 78.0 * s;
            let title = if tab.query.text.is_empty() { leaf(&tab.dir) } else { format!("Search in “{}”", leaf(&tab.dir)) };
            ui.label(&title, 15.0, 600, rect(title_x, 0.0, (l.tool(0).left - title_x - 8.0 * s).max(0.0), l.top), -1);
            for (i, glyph) in ['\u{E8FD}', '\u{F0E2}', '\u{E710}'].into_iter().enumerate() {
                let r = l.tool(i);
                let on = i < 2 && (i == 1) == self.icon_view;
                if on || ui.hover(r) {
                    let c = ui.ink(if on { 0.13 } else { 0.08 });
                    ui.cx.gfx.fill_rrect(r, 6.0 * s, c);
                }
                let c = ui.ink(0.8);
                ui.glyph(glyph, 13.0, r, c);
                if ui.clicked(r) {
                    match i {
                        2 => acts.push(Act::NewTab),
                        _ => view = Some(i == 1),
                    }
                }
            }
            let sr = l.search();
            let c = ui.ink(0.07);
            ui.cx.gfx.fill_rrect(sr, 7.0 * s, c);
            if self.focus == Focus::Search {
                ui.cx.gfx.stroke_rrect(sr, 7.0 * s, 2.0 * s, rgba(ACCENT.r, ACCENT.g, ACCENT.b, 0.7));
            }
            let c = ui.ink(0.5);
            ui.glyph('\u{E721}', 11.0, rect(sr.left + 2.0 * s, sr.top, 26.0 * s, sr.bottom - sr.top), c);
            let field = rect(sr.left + 28.0 * s, sr.top, sr.right - sr.left - 34.0 * s, sr.bottom - sr.top);
            if tab.query.text.is_empty() && self.focus != Focus::Search {
                ui.dim_label("Search", 13.0, field, -1);
            } else {
                draw_field(&mut ui, &tab.query, field, 13.0, self.focus == Focus::Search);
            }
            ui.separator(l.side, l.w, l.top - 0.5);

            // Tabs.
            if l.tabs > 0.0 {
                let strip = rect(l.side, l.top, l.w - l.side, l.tabs);
                let c = ui.ink(0.05);
                ui.cx.gfx.fill_rect(strip, c);
                let tw = (strip.right - strip.left) / self.tabs.len() as f32;
                for (i, t) in self.tabs.iter().enumerate() {
                    let r = rect(strip.left + i as f32 * tw, strip.top, tw, l.tabs);
                    if i == self.cur {
                        ui.cx.gfx.fill_rect(r, content_bg);
                    }
                    let hot = ui.hover(r);
                    let cross = rect(r.left + 6.0 * s, r.top + 6.0 * s, 18.0 * s, 18.0 * s);
                    if hot {
                        if ui.hover(cross) {
                            let c = ui.ink(0.12);
                            ui.cx.gfx.fill_rrect(cross, 4.0 * s, c);
                        }
                        let c = ui.ink(0.6);
                        ui.glyph('\u{E711}', 8.0, cross, c);
                        if ui.clicked(cross) {
                            close_tab = Some(i);
                        }
                    }
                    let fg = ui.ink(if i == self.cur { 0.92 } else { 0.55 });
                    ui.text(&leaf(&t.dir), 12.5, if i == self.cur { 600 } else { 400 }, rect(r.left + 26.0 * s, r.top, tw - 52.0 * s, l.tabs), 0, fg);
                    if i > 0 {
                        let c = ui.ink(0.1);
                        ui.cx.gfx.line(r.left, r.top + 6.0 * s, r.left, r.bottom - 6.0 * s, 1.0, c);
                    }
                    if ui.clicked(r) {
                        switch_tab = Some(i);
                    }
                }
                ui.separator(l.side, l.w, l.top + l.tabs - 0.5);
            }

            // Column headings.
            let body = l.body();
            let (bw, bh) = (body.right - body.left, body.bottom - body.top);
            let (date_w, size_w, kind_w) = l.columns();
            let name_w = bw - date_w - size_w - kind_w - 24.0 * s;
            if l.head > 0.0 {
                let y = l.top + l.tabs;
                let mut x = body.left + 12.0 * s;
                for (label, by, w) in [("Name", SortBy::Name, name_w), ("Date Modified", SortBy::Date, date_w), ("Size", SortBy::Size, size_w), ("Kind", SortBy::Kind, kind_w)] {
                    if w <= 0.0 {
                        continue;
                    }
                    let r = rect(x, y, w, l.head);
                    let on = self.sort == by && tab.dir != THIS_PC;
                    let fg = ui.ink(if on { 0.85 } else { 0.5 });
                    let pad = if by == SortBy::Name { 26.0 * s } else { 0.0 };
                    ui.text(label, 11.5, if on { 600 } else { 400 }, rect(x + pad, y, w - pad - 16.0 * s, l.head), -1, fg);
                    if on {
                        ui.glyph(if self.ascending { '\u{E70E}' } else { '\u{E70D}' }, 7.0, rect(r.right - 20.0 * s, y, 14.0 * s, l.head), fg);
                    }
                    if ui.clicked(r) {
                        acts.push(Act::Sort(by));
                    }
                    x += w;
                }
                ui.separator(l.side, l.w, y + l.head - 0.5);
            }

            // Scrolling.
            let content_h = if self.icon_view { tab.order.len().div_ceil(l.cols()) as f32 * CELL * s + 16.0 * s } else { tab.order.len() as f32 * ROW * s + 8.0 * s };
            let max_scroll = (content_h - bh).max(0.0);
            let wheel = ui.inp.wheel;
            let mut scroll = tab.scroll;
            if wheel != 0.0 && self.quick.is_none() {
                scroll = (scroll - wheel * ROW * 3.0 * s).clamp(0.0, max_scroll);
            }

            // The files.
            ui.cx.gfx.push_clip(body);
            let drives = tab.dir == THIS_PC;
            let sel_bg = if self.active { ACCENT } else { ui.ink(0.14) };
            let sel_fg = if self.active { rgba(1.0, 1.0, 1.0, 1.0) } else { ui.ink(0.92) };
            let renaming = self.rename.as_ref().map(|(p, _)| p.as_str());
            if let Some(e) = &tab.error {
                ui.dim_label("This folder can’t be opened", 15.0, rect(body.left, body.top + bh / 2.0 - 30.0 * s, bw, 26.0 * s), 0);
                ui.dim_label(e, 12.0, rect(body.left + 20.0 * s, body.top + bh / 2.0, bw - 40.0 * s, 22.0 * s), 0);
            } else if tab.order.is_empty() && !tab.loading {
                let what = if tab.query.text.is_empty() { "This folder is empty" } else { "Nothing found" };
                ui.dim_label(what, 15.0, rect(body.left, body.top + bh / 2.0 - 14.0 * s, bw, 28.0 * s), 0);
            } else if self.icon_view {
                let (cell, cols) = (CELL * s, l.cols());
                let px = (56.0 * s) as i32;
                let first = ((scroll / cell) as usize) * cols;
                let last = (((scroll + bh) / cell) as usize + 1) * cols;
                for pos in first..last.min(tab.order.len()) {
                    let i = tab.order[pos];
                    let it = &tab.items[i];
                    let cr = rect(body.left + 8.0 * s + (pos % cols) as f32 * cell, body.top + 8.0 * s + (pos / cols) as f32 * cell - scroll, cell, cell);
                    let chosen = tab.sel.contains(&i);
                    let icon_r = rect(cr.left + (cell - px as f32) / 2.0, cr.top + 8.0 * s, px as f32, px as f32);
                    if chosen || self.drop_at == Some(DropAt::Item(i)) {
                        let c = ui.ink(0.10);
                        ui.cx.gfx.fill_rrect(rect(icon_r.left - 6.0 * s, icon_r.top - 4.0 * s, px as f32 + 12.0 * s, px as f32 + 8.0 * s), 8.0 * s, c);
                    }
                    let icon = icon_for(&mut self.icons, &mut self.asked, self.generation, ui.cx, it, drives, true, px);
                    let fade = if it.hidden { 0.5 } else { 1.0 };
                    match &icon {
                        Some(bmp) => ui.cx.gfx.bitmap(bmp, icon_r, fade),
                        None => {
                            let c = ui.ink(0.18);
                            ui.glyph(if it.dir { '\u{E8B7}' } else { '\u{E7C3}' }, 30.0, icon_r, c);
                        }
                    }
                    let nr = rect(cr.left + 4.0 * s, icon_r.bottom + 6.0 * s, cell - 8.0 * s, 20.0 * s);
                    if renaming == Some(it.path.as_str()) {
                        if let Some((_, f)) = &self.rename {
                            edit_box(&mut ui, f, nr, 12.0);
                        }
                        continue;
                    }
                    if chosen {
                        let tw = (ui.cx.gfx.text_width(&it.name, 12.0 * s, 400) + 12.0 * s).min(nr.right - nr.left);
                        ui.cx.gfx.fill_rrect(rect(nr.left + (nr.right - nr.left - tw) / 2.0, nr.top, tw, 20.0 * s), 5.0 * s, sel_bg);
                    }
                    let fg = if chosen { sel_fg } else { ui.ink(0.9 * fade) };
                    ui.text(&it.name, 12.0, 400, rect(nr.left + 4.0 * s, nr.top, nr.right - nr.left - 8.0 * s, 20.0 * s), 0, fg);
                }
            } else {
                let row = ROW * s;
                let px = (18.0 * s) as i32;
                let first = (scroll / row) as usize;
                let last = ((scroll + bh) / row) as usize + 2;
                for pos in first..last.min(tab.order.len()) {
                    let i = tab.order[pos];
                    let it = &tab.items[i];
                    let y = body.top + 4.0 * s + pos as f32 * row - scroll;
                    let rr = rect(body.left + 6.0 * s, y, bw - 12.0 * s, row);
                    let chosen = tab.sel.contains(&i);
                    if chosen {
                        ui.cx.gfx.fill_rrect(rr, 6.0 * s, sel_bg);
                    } else if self.drop_at == Some(DropAt::Item(i)) {
                        ui.cx.gfx.stroke_rrect(rr, 6.0 * s, 2.0 * s, ACCENT);
                    } else if pos % 2 == 1 {
                        let c = ui.ink(0.025);
                        ui.cx.gfx.fill_rrect(rr, 6.0 * s, c);
                    }
                    let fade = if it.hidden { 0.5 } else { 1.0 };
                    let icon = icon_for(&mut self.icons, &mut self.asked, self.generation, ui.cx, it, drives, false, px);
                    let icon_r = rect(body.left + 14.0 * s, y + (row - px as f32) / 2.0, px as f32, px as f32);
                    match &icon {
                        Some(bmp) => ui.cx.gfx.bitmap(bmp, icon_r, fade),
                        None => {
                            let c = ui.ink(0.25);
                            ui.glyph(if it.dir { '\u{E8B7}' } else { '\u{E7C3}' }, 12.0, icon_r, c);
                        }
                    }
                    let fg = if chosen { sel_fg } else { ui.ink(0.9 * fade) };
                    let dim = if chosen { sel_fg } else { ui.ink(0.5 * fade) };
                    let mut x = body.left + 12.0 * s;
                    let nr = rect(x + 26.0 * s, y, name_w - 34.0 * s, row);
                    if renaming == Some(it.path.as_str()) {
                        if let Some((_, f)) = &self.rename {
                            edit_box(&mut ui, f, rect(nr.left - 4.0 * s, y + 2.0 * s, nr.right - nr.left + 4.0 * s, row - 4.0 * s), 13.0);
                        }
                    } else {
                        ui.text(&it.name, 13.0, 400, nr, -1, fg);
                    }
                    x += name_w;
                    if date_w > 0.0 {
                        let text = it.modified.map(dirlist::date_text).unwrap_or_else(|| "--".into());
                        ui.text(&text, 12.0, 400, rect(x, y, date_w - 8.0 * s, row), -1, dim);
                        x += date_w;
                    }
                    let size = if it.dir && !drives { "--".to_string() } else { dirlist::size_text(it.size) };
                    ui.text(&size, 12.0, 400, rect(x, y, size_w - 8.0 * s, row), -1, dim);
                    x += size_w;
                    if kind_w > 0.0 {
                        let kind = if drives { "Drive".to_string() } else { it.kind() };
                        ui.text(&kind, 12.0, 400, rect(x, y, kind_w - 8.0 * s, row), -1, dim);
                    }
                }
            }
            if self.drop_at == Some(DropAt::Here) {
                ui.cx.gfx.stroke_rrect(rect(body.left + 3.0 * s, body.top + 3.0 * s, bw - 6.0 * s, bh - 6.0 * s), 8.0 * s, 2.0 * s, rgba(ACCENT.r, ACCENT.g, ACCENT.b, 0.8));
            }
            // Scroll bar.
            if max_scroll > 0.0 {
                let len = (bh * bh / content_h).max(28.0 * s);
                let at = body.top + (bh - len) * scroll / max_scroll;
                let c = ui.ink(0.22);
                ui.cx.gfx.fill_rrect(rect(body.right - 7.0 * s, at + 2.0 * s, 4.0 * s, len - 4.0 * s), 2.0 * s, c);
            }
            ui.cx.gfx.pop_clip();

            // Path bar.
            let fy = l.h - l.foot;
            ui.separator(l.side, l.w, fy + 0.5);
            let n = tab.order.len();
            let count = match tab.sel.len() {
                0 if tab.loading && n == 0 => "Loading…".to_string(),
                0 => format!("{n} item{}", if n == 1 { "" } else { "s" }),
                k => format!("{k} of {n} selected"),
            };
            let count_w = ui.cx.gfx.text_width(&count, 11.5 * s, 400) + 24.0 * s;
            ui.dim_label(&count, 11.5, rect(l.w - count_w, fy, count_w - 12.0 * s, l.foot), 1);
            let parts = crumbs(&tab.dir);
            let widths: Vec<f32> = parts.iter().map(|(name, _)| ui.cx.gfx.text_width(name, 11.5 * s, 400) + 22.0 * s).collect();
            let room = l.w - l.side - count_w - 16.0 * s;
            // Leave out the top of a long path, never the folder itself.
            let mut skip = 0;
            while skip + 1 < parts.len() && widths[skip..].iter().sum::<f32>() > room {
                skip += 1;
            }
            let mut x = l.side + 10.0 * s;
            ui.cx.gfx.push_clip(rect(l.side, fy, room + 10.0 * s, l.foot));
            for (i, ((name, path), w)) in parts.iter().zip(&widths).enumerate().skip(skip) {
                let r = rect(x, fy + 3.0 * s, w - 14.0 * s, l.foot - 6.0 * s);
                let lastp = i + 1 == parts.len();
                if !lastp && ui.hover(r) {
                    let c = ui.ink(0.08);
                    ui.cx.gfx.fill_rrect(r, 5.0 * s, c);
                }
                let fg = ui.ink(if lastp { 0.85 } else { 0.55 });
                ui.text(name, 11.5, 400, rect(x + 4.0 * s, fy, w - 22.0 * s + 2.0, l.foot), -1, fg);
                if !lastp {
                    let c = ui.ink(0.35);
                    ui.glyph('\u{E76C}', 6.5, rect(x + w - 14.0 * s, fy, 14.0 * s, l.foot), c);
                    if ui.clicked(r) {
                        acts.push(Act::Go(path.clone()));
                    }
                }
                x += w;
            }
            ui.cx.gfx.pop_clip();

            // Quick Look, over everything.
            if let Some(q) = &self.quick {
                if let Some(it) = tab.items.iter().find(|it| it.path == q.path) {
                    let icon = icon_for(&mut self.icons, &mut self.asked, self.generation, ui.cx, it, drives, true, (56.0 * s) as i32);
                    let mut info = if drives { "Drive".to_string() } else { it.kind() };
                    if !it.dir || drives {
                        info = format!("{info} · {}", dirlist::size_text(it.size));
                    }
                    if let Some(t) = it.modified {
                        info = format!("{info} · {}", dirlist::date_text(t));
                    }
                    quicklook::draw(&mut ui, q, &it.name, &info, icon.as_ref(), rect(0.0, 0.0, l.w, l.h));
                }
            }
            self.tabs[self.cur].scroll = scroll;
        }
        surf.end(&cx.gfx);
        self.surf = Some(surf);
        self.inp.end_frame();

        if let Some(icons) = view {
            self.icon_view = icons;
            self.save(cx);
            self.reveal_cursor(cx.s);
            self.dirty = true;
        }
        if let Some(i) = close_tab {
            self.end_rename(cx, true);
            self.tabs.remove(i);
            if self.cur > i || self.cur >= self.tabs.len() {
                self.cur = self.cur.saturating_sub(1);
            }
            self.dirty = true;
        } else if let Some(i) = switch_tab {
            self.end_rename(cx, true);
            self.quick = None;
            self.cur = i;
            self.dirty = true;
        }
        for a in acts {
            self.act(cx, a);
        }
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        droptarget::unregister(self.hwnd);
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The icon of an item, asking for it on first use.
#[allow(clippy::too_many_arguments)]
fn icon_for(icons: &mut HashMap<String, Option<ID2D1Bitmap>>, asked: &mut Vec<String>, generation: u32, cx: &Ctx, item: &Item, drives: bool, big: bool, px: i32) -> Option<ID2D1Bitmap> {
    let (key, source) = icon_source(item, drives);
    let key = format!("{}{key}", if big { 'b' } else { 's' });
    if let Some(found) = icons.get(&key) {
        return found.clone();
    }
    icons.insert(key.clone(), None);
    cx.icon_loader.request(icons::icon_id(ICON_CONSUMER, generation, asked.len()), &source, px);
    asked.push(key);
    None
}

/// Text of a field with its selection and caret.
fn draw_field(ui: &mut Ui, f: &Field, r: D2D_RECT_F, size: f32, focused: bool) {
    let s = ui.s();
    let text = f.string();
    let width = |ui: &mut Ui, n: usize| {
        let part: String = f.text[..n.min(f.text.len())].iter().collect();
        ui.cx.gfx.text_width(&part, size * s, 400)
    };
    if focused {
        let (a, b) = f.range();
        if a != b {
            let (xa, xb) = (width(ui, a), width(ui, b));
            ui.cx.gfx.fill_rect(rect(r.left + xa, r.top + 4.0 * s, (xb - xa).min(r.right - r.left - xa), r.bottom - r.top - 8.0 * s), rgba(ACCENT.r, ACCENT.g, ACCENT.b, 0.35));
        }
    }
    let ink = ui.ink(0.92);
    ui.text(&text, size, 400, r, -1, ink);
    if focused {
        let x = (r.left + width(ui, f.caret)).min(r.right - 1.0);
        ui.cx.gfx.line(x, r.top + 4.0 * s, x, r.bottom - 4.0 * s, 1.2 * s, ink);
    }
}

/// A field in a box of its own (renaming).
fn edit_box(ui: &mut Ui, f: &Field, r: D2D_RECT_F, size: f32) {
    let s = ui.s();
    let bg = if ui.cx.dark { rgba(0.10, 0.10, 0.11, 1.0) } else { rgba(1.0, 1.0, 1.0, 1.0) };
    ui.cx.gfx.fill_rrect(r, 4.0 * s, bg);
    ui.cx.gfx.stroke_rrect(r, 4.0 * s, 1.5 * s, ACCENT);
    draw_field(ui, f, rect(r.left + 4.0 * s, r.top, r.right - r.left - 8.0 * s, r.bottom - r.top), size, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_kept_tidy() {
        assert_eq!(tidy("C:\\Users\\me\\"), "C:\\Users\\me");
        assert_eq!(tidy("C:"), "C:\\");
        assert_eq!(tidy("C:\\"), "C:\\");
        assert_eq!(tidy("D:/a/b"), "D:\\a\\b");
        assert_eq!(tidy(THIS_PC), THIS_PC);
    }

    #[test]
    fn the_path_bar_leads_down_to_the_folder() {
        let c = crumbs("C:\\Users\\me");
        let names: Vec<&str> = c.iter().map(|(n, _)| n.as_str()).collect();
        let paths: Vec<&str> = c.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(names, ["This PC", "C:", "Users", "me"]);
        assert_eq!(paths, [THIS_PC, "C:\\", "C:\\Users", "C:\\Users\\me"]);
        assert_eq!(crumbs("D:\\").len(), 2);
        assert_eq!(crumbs(TRASH), [("Recycle Bin".to_string(), TRASH.to_string())]);
    }

    #[test]
    fn a_field_edits_at_the_caret() {
        // Renaming "notes.txt": the name is selected, the extension is not.
        let mut f = Field::with("notes.txt", 5);
        f.insert('a');
        f.insert('b');
        assert_eq!(f.string(), "ab.txt");
        f.backspace();
        assert_eq!(f.string(), "a.txt");
        f.key(VK_END.0, false, false);
        f.insert('!');
        assert_eq!(f.string(), "a.txt!");
        f.key(VK_HOME.0, true, false);
        f.backspace();
        assert_eq!(f.string(), "");
        f.backspace();
        assert_eq!(f.string(), "");
    }

    #[test]
    fn each_kind_of_file_shares_one_icon() {
        let file = |name: &str| Item { name: name.into(), lower: name.to_lowercase(), path: format!("C:\\x\\{name}"), ..Default::default() };
        assert_eq!(icon_source(&file("a.TXT"), false).0, ".txt");
        assert_eq!(icon_source(&file("b.txt"), false).0, ".txt");
        // Programs and shortcuts each have their own.
        assert_eq!(icon_source(&file("App.exe"), false).0, "c:\\x\\app.exe");
        assert_eq!(icon_source(&file("README"), false).0, "<file>");
        let dir = Item { dir: true, ..file("src") };
        assert_eq!(icon_source(&dir, false).0, "<dir>");
    }
}
