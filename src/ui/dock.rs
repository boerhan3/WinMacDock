//! The Dock: pinned + running apps, cursor magnification, launch bounce,
//! running indicators and name labels.

use std::time::Instant;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{ABE_BOTTOM, ABE_LEFT, ABE_RIGHT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Cmd, Ctx};
use crate::render::anim::Spring;
use crate::render::gfx::Surface;
use crate::ui::menu::{Anchor, Menu, MenuItem};
use crate::util::{WM_MOUSELEAVE, lp_x, lp_y, rect, rgba, shell_open};
use crate::win::glass::Glass;
use crate::win::droptarget::{self, Dropped, DND_DROP, DND_LEAVE, DND_OVER, WM_APP_DND};
use crate::win::{appbar, icons, recent};
use crate::win::tracker::{self, AppKey};

pub const MENU_TAG_DOCK: u32 = 1;
const BOUNCE_PERIOD: f32 = 0.55;

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    /// The time and the weather.
    Clock,
    Launchpad,
    /// Our own file manager.
    Finder,
    App,
    Sep,
    /// A minimized window, shown as a small picture of it.
    MinWin,
    Downloads,
    Trash,
}

struct Item {
    kind: Kind,
    key: AppKey,
    /// What to hand to the shell to start the app / load its icon.
    launch: String,
    name: String,
    icon: Option<ID2D1Bitmap>,
    /// MinWin: the window, and its app's icon (drawn as a badge).
    win: isize,
    badge: Option<ID2D1Bitmap>,
    pinned: bool,
    running: bool,
    removing: bool,
    /// 0 → 1 as the item grows into the Dock.
    appear: Spring,
    /// Start time and, once known, the time (seconds) the bounce ends.
    bounce: Option<(Instant, Option<f32>)>,
    /// Horizontal offset (px) easing to 0 after the item changed places.
    slide: Spring,
}

/// An icon being dragged to a new place (or out of the Dock).
#[derive(Clone, Copy)]
struct Drag {
    idx: usize,
    start: (f32, f32),
    pos: (f32, f32),
    /// Moved far enough to count as a drag rather than a click.
    active: bool,
}

/// The screen edge the Dock sits on.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Side {
    Bottom,
    Left,
    Right,
}

impl Side {
    fn of(cx: &Ctx) -> Self {
        match cx.cfg.dock.position.to_lowercase().as_str() {
            "left" => Side::Left,
            "right" => Side::Right,
            _ => Side::Bottom,
        }
    }
}

/// The Dock is laid out as if it lay along the bottom edge: "along" runs
/// along the screen edge, "across" grows towards that edge. `Geo` turns
/// those into window pixels for the edge the Dock is really on.
#[derive(Clone, Copy)]
struct Geo {
    side: Side,
    /// Window size across the edge.
    thick: f32,
}

impl Geo {
    /// A point.
    fn pt(self, a: f32, c: f32) -> (f32, f32) {
        match self.side {
            Side::Bottom => (a, c),
            Side::Left => (self.thick - c, a),
            Side::Right => (c, a),
        }
    }

    /// A box (along, across, length along, length across) as x, y, w, h.
    fn rc(self, a: f32, c: f32, la: f32, lc: f32) -> (f32, f32, f32, f32) {
        match self.side {
            Side::Bottom => (a, c, la, lc),
            Side::Left => (self.thick - c - lc, a, lc, la),
            Side::Right => (c, a, lc, la),
        }
    }

    /// Window pixels back to (along, across).
    fn logical(self, x: f32, y: f32) -> (f32, f32) {
        match self.side {
            Side::Bottom => (x, y),
            Side::Left => (y, self.thick - x),
            Side::Right => (y, x),
        }
    }
}

struct Metrics {
    icon: f32,
    gap: f32,
    pad_x: f32,
    pad_bottom: f32,
    panel_h: f32,
    margin: f32,
    max_scale: f32,
    extra: f32,
}

#[derive(Default)]
struct Lay {
    /// Panel x, y, w, h in window pixels.
    panel: (f32, f32, f32, f32),
    /// Per item: left edge, width, scale.
    slots: Vec<(f32, f32, f32)>,
}

pub struct Dock {
    glass: Glass,
    pub hwnd: HWND,
    surf: Surface,
    items: Vec<Item>,
    mag: Spring,
    cursor: f32,
    hover: bool,
    tracking: bool,
    hover_idx: Option<usize>,
    label: Spring,
    label_text: String,
    label_pos: (f32, f32),
    lay: Lay,
    dirty: bool,
    /// The display the Dock is on; it moves to whichever display the
    /// pointer pushes against the Dock's edge of, like macOS.
    mon: RECT,
    side: Side,
    win_x: i32,
    win_y: i32,
    /// Window size across the screen edge (its height for a Dock at the bottom).
    thick: i32,
    /// Invisible strips along the Dock's edge of the other displays.
    edges: Vec<(HWND, RECT)>,
    /// The Dock moves to the display the pointer pushes against (one Dock
    /// for all displays); off when every display has its own.
    follow: bool,
    shown: bool,
    /// The file manager's window is open (its tile shows the dot).
    finder_open: bool,
    autohide: bool,
    /// Intelligent hiding: hide only while a window is in the Dock's place.
    smart: bool,
    covered: bool,
    /// 0 = fully shown, 1 = slid off the screen edge.
    hide: Spring,
    /// When to slide away after the pointer left.
    hide_at: Option<Instant>,
    held: bool,
    drag: Option<Drag>,
    /// Touch mode: a small handle at the screen edge opens a hidden Dock.
    touch: bool,
    handle: Option<(HWND, Surface)>,
    /// Finger on the Dock: where and when it came down.
    press: Option<(f32, f32, Instant)>,
    /// When the weather was last asked for.
    weather_at: Option<Instant>,
    /// Something is in the Recycle Bin (its tile shows the full bin).
    trash_full: bool,
    /// When the Dock's space was last claimed again (see `ensure_reserved`).
    reserved_at: Option<Instant>,
    /// The cat and the music bars on top of the panel.
    fun: crate::ui::dockfun::Fun,
    /// The interval FUN_TIMER runs at now.
    fun_ms: u32,
}

const FUN_TIMER: usize = 21;

fn metrics(cx: &Ctx) -> Metrics {
    let s = cx.s;
    let icon = cx.cfg.dock.icon_size.clamp(24.0, 96.0) * s;
    let max_scale = cx.cfg.dock.magnification.clamp(1.0, 2.5);
    Metrics {
        icon,
        gap: 4.0 * s,
        pad_x: 6.0 * s,
        pad_bottom: 10.0 * s,
        panel_h: icon + 16.0 * s,
        margin: 6.0 * s,
        max_scale,
        extra: icon * (max_scale - 1.0),
    }
}

/// A window `thick` pixels deep along `side` of display `m`: x, y, w, h.
fn place(side: Side, m: RECT, thick: i32) -> (i32, i32, i32, i32) {
    match side {
        Side::Bottom => (m.left, m.bottom - thick, m.right - m.left, thick),
        Side::Left => (m.left, m.top, thick, m.bottom - m.top),
        Side::Right => (m.right - thick, m.top, thick, m.bottom - m.top),
    }
}

fn dock_tint(dark: bool) -> u32 {
    if dark { 0x60_22_22_24 } else { 0x60_F2_F2_F2 }
}

impl Dock {
    /// A Dock on display `mon`; with `follow` it moves to whichever display
    /// the pointer pushes against. `primary`: the one with the cat.
    pub fn on(cx: &mut Ctx, mon: RECT, follow: bool, primary: bool) -> windows::core::Result<Self> {
        let m = metrics(cx);
        let side = Side::of(cx);
        // Room for the name label: above a Dock at the bottom, beside one at a side.
        let room = if side == Side::Bottom { 44.0 } else { 250.0 };
        let thick = (m.margin + m.panel_h + m.extra + room * cx.s).ceil() as i32;
        let (win_x, win_y, win_w, win_h) = place(side, mon, thick);
        let glass = Glass::new(dock_tint(cx.dark));
        let hwnd = app::create_window(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            Some(glass.hwnd),
        );
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(hwnd, None, win_x, win_y, win_w, win_h, SWP_NOACTIVATE | SWP_NOZORDER);
        }
        let surf = Surface::new(&cx.gfx, hwnd, win_w as u32, win_h as u32)?;
        let mut dock = Self {
            glass,
            hwnd,
            surf,
            items: Vec::new(),
            mag: Spring::new(0.0, 420.0, 36.0),
            cursor: if side == Side::Bottom { win_w } else { win_h } as f32 / 2.0,
            hover: false,
            tracking: false,
            hover_idx: None,
            label: Spring::new(0.0, 500.0, 44.0),
            label_text: String::new(),
            label_pos: (0.0, 0.0),
            lay: Lay::default(),
            dirty: true,
            mon,
            side,
            win_x,
            win_y,
            thick,
            edges: Vec::new(),
            follow,
            shown: false,
            finder_open: false,
            autohide: cx.cfg.dock.autohide,
            smart: cx.cfg.dock.smart_hide,
            covered: true,
            hide: Spring::new(if cx.cfg.dock.autohide { 1.0 } else { 0.0 }, 300.0, 34.0),
            hide_at: None,
            held: false,
            drag: None,
            touch: cx.touch,
            handle: None,
            press: None,
            weather_at: None,
            trash_full: false,
            reserved_at: None,
            fun: if primary { crate::ui::dockfun::Fun::new(cx) } else { crate::ui::dockfun::Fun::new(cx).without_mascot() },
            fun_ms: crate::ui::dockfun::TICK_MS,
        };
        if dock.fun.enabled() {
            unsafe {
                SetTimer(Some(dock.hwnd), FUN_TIMER, crate::ui::dockfun::TICK_MS, None);
            }
        }
        dock.rebuild(cx);
        dock.tick_clock(cx);
        // Files dropped on the Dock open in an app or go to the Recycle Bin.
        droptarget::register(dock.glass.hwnd, dock.hwnd);
        droptarget::register(dock.hwnd, dock.hwnd);
        dock.set_visible(true);
        dock.reserve(cx);
        dock.make_edges();
        dock.update_handle(cx);
        Ok(dock)
    }

    /// Touch mode was switched on or off.
    pub fn set_touch(&mut self, cx: &Ctx) {
        self.touch = cx.touch;
        self.update_handle(cx);
    }

    /// Show the touch handle exactly while there is a hidden Dock to open.
    fn update_handle(&mut self, cx: &Ctx) {
        let want = self.touch && self.hides() && self.shown && self.hide.target > 0.5;
        if !want {
            if let Some((h, _)) = self.handle.take() {
                unsafe {
                    let _ = DestroyWindow(h);
                }
            }
            return;
        }
        if self.handle.is_some() {
            return;
        }
        let s = cx.s;
        // A strip centred on the Dock's edge, with a bar drawn near that edge.
        let (long, thin) = ((220.0 * s) as i32, (26.0 * s) as i32);
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP, None);
        let m = self.mon;
        let (x, y, w, h) = match self.side {
            Side::Bottom => (m.left + (m.right - m.left - long) / 2, m.bottom - thin, long, thin),
            Side::Left => (m.left, m.top + (m.bottom - m.top - long) / 2, thin, long),
            Side::Right => (m.right - thin, m.top + (m.bottom - m.top - long) / 2, thin, long),
        };
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        match Surface::new(&cx.gfx, hwnd, w as u32, h as u32) {
            Ok(surf) => {
                let geo = Geo { side: self.side, thick: thin as f32 };
                let (bl, bt) = (140.0 * s, 6.0 * s);
                let (bx, by, bw, bh) = geo.rc((long as f32 - bl) / 2.0, thin as f32 - 11.0 * s, bl, bt);
                surf.begin(&cx.gfx);
                cx.gfx.fill_rrect(rect(bx - 1.5 * s, by - 1.5 * s, bw + 3.0 * s, bh + 3.0 * s), bt, rgba(0.0, 0.0, 0.0, 0.4));
                cx.gfx.fill_rrect(rect(bx, by, bw, bh), bt / 2.0, rgba(1.0, 1.0, 1.0, 0.9));
                surf.end(&cx.gfx);
                self.handle = Some((hwnd, surf));
            }
            Err(_) => unsafe {
                let _ = DestroyWindow(hwnd);
            },
        }
    }

    /// Slide a hidden Dock up for a finger; it stays a few seconds.
    fn touch_open(&mut self) {
        self.hide.set(0.0);
        self.hide_at = Some(Instant::now() + std::time::Duration::from_secs(5));
        self.dirty = true;
        self.raise();
    }

    /// Finger or pen. Handling these messages keeps Windows from turning
    /// them into mouse messages, whose hover logic does not suit a finger.
    fn on_pointer(&mut self, cx: &mut Ctx, menu: &mut Menu, msg: u32, lp: LPARAM) -> Option<LRESULT> {
        let (x, y) = self.geo().logical((lp_x(lp) - self.win_x) as f32, (lp_y(lp) - self.win_y) as f32);
        match msg {
            WM_POINTERDOWN => {
                if self.hides() && self.hide.target > 0.5 {
                    self.press = None;
                    self.touch_open();
                } else {
                    self.enter(x);
                    self.press = Some((x, y, Instant::now()));
                }
            }
            WM_POINTERUPDATE => {
                // Sliding along the Dock magnifies what is under the finger.
                if self.press.is_some() {
                    self.enter(x);
                }
            }
            WM_POINTERUP => {
                if let Some((sx, sy, at)) = self.press.take() {
                    self.cursor = x;
                    let lay = self.layout(cx);
                    self.hover_idx = lay.slots.iter().position(|&(l, w, _)| x >= l && x < l + w).filter(|&i| self.items[i].kind != Kind::Sep);
                    let moved = (x - sx).hypot(y - sy) > 14.0 * cx.s;
                    let top = lay.panel.1 - metrics(cx).extra;
                    if y >= top - 10.0 * cx.s {
                        if !moved && at.elapsed().as_millis() >= crate::win::touch::HOLD_MS {
                            self.context_menu(cx, menu);
                        } else {
                            self.click(cx, menu);
                        }
                    }
                    self.leave();
                }
            }
            WM_POINTERCAPTURECHANGED => {
                if self.press.take().is_some() {
                    self.leave();
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    /// The display the Dock is on.
    pub fn monitor(&self) -> RECT {
        self.mon
    }

    /// The display's size along the Dock's edge.
    fn len(&self) -> i32 {
        if self.side == Side::Bottom { self.mon.right - self.mon.left } else { self.mon.bottom - self.mon.top }
    }

    fn geo(&self) -> Geo {
        Geo { side: self.side, thick: self.thick as f32 }
    }

    /// Screen pixels of a point given as (along, across).
    fn screen(&self, a: f32, c: f32) -> (i32, i32) {
        let (x, y) = self.geo().pt(a, c);
        (self.win_x + x as i32, self.win_y + y as i32)
    }

    /// How far along the Dock a screen point is.
    fn along(&self, x: i32, y: i32) -> f32 {
        if self.side == Side::Bottom { (x - self.win_x) as f32 } else { (y - self.win_y) as f32 }
    }

    /// Keep maximized windows clear of a Dock that does not hide.
    fn reserve(&self, cx: &Ctx) {
        appbar::unregister(self.glass.hwnd);
        if !cx.cfg.dock.autohide {
            let (m, t) = (self.mon, Self::reserved_height(cx));
            let (edge, rc) = match self.side {
                Side::Bottom => (ABE_BOTTOM, RECT { top: m.bottom - t, ..m }),
                Side::Left => (ABE_LEFT, RECT { right: m.left + t, ..m }),
                Side::Right => (ABE_RIGHT, RECT { left: m.right - t, ..m }),
            };
            appbar::register(self.glass.hwnd, edge, rc);
        }
    }

    /// Make sure maximized windows still stop at a Dock that does not hide;
    /// claim the space again if Windows dropped it (it can, right after the
    /// space was claimed). Returns true when it had to.
    pub fn ensure_reserved(&mut self, cx: &Ctx) -> bool {
        if cx.cfg.dock.autohide {
            return false;
        }
        let (m, t) = (self.mon, Self::reserved_height(cx));
        let work = crate::win::monitors::work_at((m.left + m.right) / 2, (m.top + m.bottom) / 2);
        let lost = match self.side {
            Side::Bottom => work.bottom > m.bottom - t,
            Side::Left => work.left < m.left + t,
            Side::Right => work.right > m.right - t,
        };
        // Claiming it makes Windows lay the screen out again; never loop on that.
        if lost && self.reserved_at.is_none_or(|at| at.elapsed().as_secs() >= 5) {
            self.reserved_at = Some(Instant::now());
            self.reserve(cx);
            return true;
        }
        false
    }

    /// Thin catchers along the Dock's edge of every other display: pushing
    /// the pointer there brings the Dock over.
    fn make_edges(&mut self) {
        unsafe {
            for (h, _) in self.edges.drain(..) {
                let _ = DestroyWindow(h);
            }
            if !self.follow {
                return;
            }
            let all = crate::win::monitors::list();
            for &m in &all {
                if m == self.mon {
                    continue;
                }
                // A side that another display continues past can't be pushed
                // against: the pointer just crosses over.
                let mid = (m.top + m.bottom) / 2;
                let beyond = match self.side {
                    Side::Bottom => None,
                    Side::Left => Some(m.left - 1),
                    Side::Right => Some(m.right),
                };
                if beyond.is_some_and(|x| all.iter().any(|o| x >= o.left && x < o.right && mid >= o.top && mid < o.bottom)) {
                    continue;
                }
                let h = app::create_window(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST, None);
                // Alpha 1: invisible, yet it still receives the mouse.
                let _ = SetLayeredWindowAttributes(h, COLORREF(0), 1, LWA_ALPHA);
                let (x, y, w, ht) = place(self.side, m, 2);
                let _ = SetWindowPos(h, Some(HWND_TOPMOST), x, y, w, ht, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                self.edges.push((h, m));
            }
        }
    }

    /// Move the Dock to another display.
    fn move_to(&mut self, cx: &mut Ctx, mon: RECT) {
        if mon == self.mon {
            return;
        }
        self.mon = mon;
        let (x, y, w, h) = place(self.side, mon, self.thick);
        (self.win_x, self.win_y) = (x, y);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
        }
        self.surf.resize(&cx.gfx, w as u32, h as u32);
        self.reserve(cx);
        self.make_edges();
        self.raise();
        self.lay = Lay::default();
        self.dirty = true;
        if let Some((h, _)) = self.handle.take() {
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
        self.update_handle(cx);
    }

    /// Put the Dock above other topmost windows (e.g. Launchpad).
    pub fn raise(&self) {
        unsafe {
            for h in [self.glass.hwnd, self.hwnd] {
                let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }

    pub fn shutdown(&mut self) {
        appbar::unregister(self.glass.hwnd);
        droptarget::unregister(self.glass.hwnd);
        droptarget::unregister(self.hwnd);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), FUN_TIMER);
            if let Some((h, _)) = self.handle.take() {
                let _ = DestroyWindow(h);
            }
            for (h, _) in self.edges.drain(..) {
                let _ = DestroyWindow(h);
            }
        }
    }

    fn icon_px(cx: &Ctx) -> i32 {
        let m = metrics(cx);
        (m.icon * m.max_scale).ceil() as i32
    }

    pub fn set_finder_open(&mut self, open: bool) {
        self.finder_open = open;
        if let Some(it) = self.items.iter_mut().find(|i| i.kind == Kind::Finder) {
            it.running = open;
            self.dirty = true;
        }
    }

    /// Rebuild the item list from the config (pinned apps), then add running apps.
    pub fn rebuild(&mut self, cx: &mut Ctx) {
        let px = Self::icon_px(cx);
        let mut items = Vec::new();
        if cx.cfg.dock.clock_weather {
            items.push(Item::fixed(Kind::Clock, &clock_label(), None));
            self.weather_at = None;
        }
        items.push(Item::fixed(Kind::Launchpad, "Launchpad", None));
        if cx.cfg.finder.enabled {
            let mut it = Item::fixed(Kind::Finder, "Finder", None);
            it.running = self.finder_open;
            items.push(it);
        }
        for p in cx.cfg.dock.pinned.clone() {
            let lower = p.to_lowercase();
            let key = if let Some(id) = lower.strip_prefix("shell:appsfolder\\") {
                AppKey { aumid: Some(id.to_string()), exe: icons::link_target(&p) }
            } else if lower.ends_with(".lnk") {
                AppKey { aumid: None, exe: icons::link_target(&p) }
            } else {
                AppKey { aumid: None, exe: Some(lower) }
            };
            // Skip apps that are not installed on this machine.
            let Some(icon) = icons::load(&cx.gfx, &p, px) else { continue };
            items.push(Item {
                kind: Kind::App,
                key,
                name: icons::display_name(&p),
                launch: p,
                icon: Some(icon),
                win: 0,
                badge: None,
                pinned: true,
                running: false,
                removing: false,
                appear: Spring::new(1.0, 260.0, 26.0),
                bounce: None,
            slide: Spring::new(0.0, 420.0, 36.0),
            });
        }
        items.push(Item::fixed(Kind::Sep, "", None));
        if cx.cfg.dock.downloads {
            if let Some(dir) = recent::downloads_dir() {
                items.push(Item::fixed(Kind::Downloads, "Downloads", icons::load(&cx.gfx, &dir, px)));
            }
        }
        self.trash_full = crate::win::trash::is_full();
        items.push(Item::fixed(Kind::Trash, "Recycle Bin", crate::win::trash::icon(&cx.gfx, self.trash_full, px)));
        self.items = items;
        self.autohide = cx.cfg.dock.autohide;
        self.smart = cx.cfg.dock.smart_hide;
        self.check_covered(cx);
        self.hide.set(if self.hides() && !self.hover { 1.0 } else { 0.0 });
        self.sync(cx, false);
    }

    /// Reconcile items with the tracker's window list.
    pub fn sync(&mut self, cx: &mut Ctx, animate: bool) {
        let px = Self::icon_px(cx);
        for it in self.items.iter_mut().filter(|i| i.kind == Kind::App) {
            it.running = cx.tracker.is_running(&it.key);
            if it.running {
                it.removing = false;
                it.appear.set(1.0);
            } else if !it.pinned {
                it.removing = true;
                it.appear.set(0.0);
                if !(animate && cx.animate) {
                    it.appear.snap(0.0);
                }
            }
        }
        let new_keys: Vec<AppKey> = cx
            .tracker
            .wins
            .iter()
            .map(|w| w.key.clone())
            .filter(|k| !self.items.iter().any(|it| it.kind == Kind::App && it.key.matches(k)))
            .collect();
        for key in new_keys {
            if self.items.iter().any(|it| it.kind == Kind::App && it.key.matches(&key)) {
                continue; // several windows of the same new app
            }
            let mut launch = key.launch_target();
            if launch.is_empty() {
                continue;
            }
            let mut icon = icons::load(&cx.gfx, &launch, px);
            if icon.is_none() {
                if let Some(id) = &key.aumid {
                    launch = format!("shell:AppsFolder\\{id}");
                    icon = icons::load(&cx.gfx, &launch, px);
                }
            }
            let start = if animate && cx.animate { 0.0 } else { 1.0 };
            let mut appear = Spring::new(start, 260.0, 26.0);
            appear.set(1.0);
            let sep = self.items.iter().position(|i| i.kind == Kind::Sep).unwrap_or(self.items.len());
            self.items.insert(
                sep,
                Item {
                    kind: Kind::App,
                    name: icons::display_name(&launch),
                    key,
                    launch,
                    icon,
                    win: 0,
                    badge: None,
                    pinned: false,
                    running: true,
                    removing: false,
                    appear,
                    bounce: None,
            slide: Spring::new(0.0, 420.0, 36.0),
                },
            );
        }
        self.sync_minimized(cx, animate);
        self.items.retain(|it| !(it.removing && !it.appear.active() && it.appear.v < 0.02));
        self.dirty = true;
    }

    /// Minimized windows sit right of the separator, each as a small picture.
    fn sync_minimized(&mut self, cx: &mut Ctx, animate: bool) {
        let px = Self::icon_px(cx);
        let minimized: Vec<(HWND, AppKey)> = if cx.cfg.dock.minimized {
            cx.tracker.wins.iter().filter(|w| unsafe { IsIconic(w.hwnd).as_bool() }).map(|w| (w.hwnd, w.key.clone())).collect()
        } else {
            Vec::new()
        };
        for it in self.items.iter_mut().filter(|i| i.kind == Kind::MinWin) {
            if minimized.iter().any(|(h, _)| h.0 as isize == it.win) {
                // The picture may arrive a moment after the window is gone.
                if it.icon.is_none() {
                    it.icon = crate::ui::minfx::thumb(HWND(it.win as *mut _));
                }
            } else if !it.removing {
                it.removing = true;
                it.appear.set(0.0);
                if !(animate && cx.animate) {
                    it.appear.snap(0.0);
                }
            }
        }
        for (hwnd, key) in minimized {
            if self.items.iter().any(|it| it.kind == Kind::MinWin && it.win == hwnd.0 as isize && !it.removing) {
                continue;
            }
            let app_icon = self.items.iter().find(|it| it.kind == Kind::App && it.key.matches(&key)).and_then(|it| it.icon.clone()).or_else(|| icons::load(&cx.gfx, &key.launch_target(), px));
            // Without a picture (the app can't be captured) a plain tile stands in.
            let mut it = Item::fixed(Kind::MinWin, &recent::short(&tracker::title(hwnd), 48), crate::ui::minfx::thumb(hwnd));
            it.win = hwnd.0 as isize;
            it.badge = app_icon;
            it.key = key;
            it.appear = Spring::new(if animate && cx.animate { 0.0 } else { 1.0 }, 260.0, 26.0);
            it.appear.set(1.0);
            let at = self.items.iter().position(|i| i.kind == Kind::Sep).map_or(self.items.len(), |i| i + 1);
            self.items.insert(at, it);
        }
        crate::ui::minfx::prune_thumbs();
    }

    pub fn set_pinned(&mut self, cx: &mut Ctx, launch: &str, pinned: bool) {
        if let Some(it) = self.items.iter_mut().find(|i| i.kind == Kind::App && i.launch == launch) {
            it.pinned = pinned;
        }
        cx.cfg.dock.pinned.retain(|p| p != launch);
        if pinned {
            cx.cfg.dock.pinned.push(launch.to_string());
        }
        cx.cfg.save();
        self.sync(cx, true);
    }

    pub fn set_visible(&mut self, show: bool) {
        if self.shown == show {
            return;
        }
        self.shown = show;
        self.glass.show(show);
        if !show {
            // No frames are drawn while hidden, so the handle must go now.
            if let Some((h, _)) = self.handle.take() {
                unsafe {
                    let _ = DestroyWindow(h);
                }
            }
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
        self.dirty = true;
    }

    pub fn theme_changed(&mut self, cx: &Ctx) {
        self.glass.set_tint(dock_tint(cx.dark));
        self.dirty = true;
    }

    /// Screen position of an app's icon center (for minimize animations).
    /// Where the icon sits once the Dock is fully shown (an auto-hidden Dock
    /// slides up for the effect, see `peek`).
    pub fn icon_center(&self, cx: &Ctx, key: &AppKey) -> Option<(i32, i32)> {
        let i = self.items.iter().position(|it| it.kind == Kind::App && it.key.matches(key))?;
        let (left, w, _) = *self.lay.slots.get(i)?;
        let m = metrics(cx);
        let py = self.thick as f32 - m.margin - m.panel_h;
        Some(self.screen(left + w / 2.0, py + m.panel_h / 2.0))
    }

    /// Show an auto-hidden Dock for a moment (a window is minimizing into it).
    pub fn peek(&mut self) {
        if self.hides() && !self.hover && self.shown {
            self.hide.set(0.0);
            self.hide_at = Some(Instant::now() + std::time::Duration::from_millis(1300));
            self.dirty = true;
        }
    }

    /// Pixels the Dock occupies at its edge of the screen.
    pub fn reserved_height(cx: &Ctx) -> i32 {
        let m = metrics(cx);
        (m.panel_h + m.margin * 2.0).ceil() as i32
    }

    fn layout(&self, cx: &Ctx) -> Lay {
        let m = metrics(cx);
        // At a side, the Dock is centred in what the menu bar leaves.
        let top = if self.side != Side::Bottom && cx.cfg.menubar.enabled { (cx.cfg.menubar.height.clamp(20.0, 48.0) * cx.s).round() } else { 0.0 };
        let w = self.len() as f32 - top;
        let slot_w: Vec<f32> = self
            .items
            .iter()
            .map(|it| {
                let a = it.appear.v.clamp(0.0, 1.15);
                if it.kind == Kind::Sep { 14.0 * cx.s * a } else { (m.icon + m.gap) * a }
            })
            .collect();
        let rest_total: f32 = slot_w.iter().sum();
        let rest_start = top + (w - rest_total) / 2.0;
        let amt = self.mag.v.max(0.0);
        let radius = 2.6 * (m.icon + m.gap);

        // Scale from the distance between the cursor and each icon's resting center.
        let mut slots = Vec::with_capacity(self.items.len());
        let mut acc = rest_start;
        for (it, &sw) in self.items.iter().zip(&slot_w) {
            let center = acc + sw / 2.0;
            let d = (self.cursor - center).abs();
            let fall = if d < radius { 0.5 * (1.0 + (std::f32::consts::PI * d / radius).cos()) } else { 0.0 };
            let scale = if it.kind == Kind::Sep { 1.0 } else { 1.0 + (m.max_scale - 1.0) * amt * fall };
            slots.push((0.0, sw * scale, scale));
            acc += sw;
        }

        // Anchor: the resting point under the cursor stays under the cursor.
        let u = self.cursor.clamp(rest_start, rest_start + rest_total);
        let (mut rest_acc, mut mag_acc) = (rest_start, 0.0);
        for (i, &sw) in slot_w.iter().enumerate() {
            if u >= rest_acc + sw {
                mag_acc += slots[i].1;
                rest_acc += sw;
            } else {
                if sw > 0.0 {
                    mag_acc += (u - rest_acc) / sw * slots[i].1;
                }
                break;
            }
        }
        let start = u - mag_acc;
        let mut x = start;
        for slot in slots.iter_mut() {
            slot.0 = x;
            x += slot.1;
        }
        let total = x - start;
        let panel_y = self.thick as f32 - m.margin - m.panel_h + self.hide.v.max(0.0) * (m.panel_h + m.margin + 2.0);
        Lay { panel: (start - m.pad_x, panel_y, total + m.pad_x * 2.0, m.panel_h), slots }
    }

    /// Does the Dock slide away when the pointer leaves it?
    fn hides(&self) -> bool {
        self.autohide && (!self.smart || self.covered)
    }

    /// Intelligent hiding: look whether a window overlaps the Dock's place.
    pub fn check_covered(&mut self, cx: &Ctx) {
        if !(self.autohide && self.smart) {
            return;
        }
        let m = metrics(cx);
        // The panel's place while shown, in screen pixels.
        let (pa, _, pl, _) = self.layout(cx).panel;
        let (x, y, w, h) = self.geo().rc(pa, self.thick as f32 - m.margin - m.panel_h, pl, m.panel_h + m.margin);
        let (left, top) = (self.win_x + x as i32, self.win_y + y as i32);
        let (right, bottom) = (left + w as i32, top + h as i32);
        // Windows have an invisible border of a few pixels for resizing.
        let edge = (8.0 * cx.s) as i32;
        let covered = cx.tracker.wins.iter().any(|w| unsafe {
            let mut r = RECT::default();
            IsWindowVisible(w.hwnd).as_bool()
                && !IsIconic(w.hwnd).as_bool()
                && GetWindowRect(w.hwnd, &mut r).is_ok()
                && r.bottom - edge > top
                && r.top + edge < bottom
                && r.left + edge < right
                && r.right - edge > left
        });
        if covered == self.covered {
            return;
        }
        self.covered = covered;
        if !covered {
            self.hide_at = None;
            self.hide.set(0.0);
        } else if !self.hover && !self.held {
            self.hide_at = Some(Instant::now() + std::time::Duration::from_millis(400));
        }
        self.dirty = true;
    }

    fn set_click_through(&self, on: bool) {
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let t = WS_EX_TRANSPARENT.0 as isize;
            let new = if on { ex | t } else { ex & !t };
            if new != ex {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, new);
            }
        }
    }

    fn enter(&mut self, x: f32) {
        self.hover = true;
        self.cursor = x;
        self.mag.set(1.0);
        self.hide.set(0.0);
        self.hide_at = None;
        self.set_click_through(false);
        self.dirty = true;
    }

    fn leave(&mut self) {
        if !self.hover {
            return;
        }
        self.hover = false;
        self.tracking = false;
        self.hover_idx = None;
        self.mag.set(0.0);
        self.label.set(0.0);
        if self.hides() {
            self.hide_at = Some(Instant::now() + std::time::Duration::from_millis(700));
        }
        self.set_click_through(true);
        self.dirty = true;
    }

    fn in_zone(&self, cx: &Ctx, x: f32, y: f32) -> bool {
        let m = metrics(cx);
        let (px, py, pw, _) = self.lay.panel;
        let edge = 6.0 * cx.s;
        // With auto-hide, the whole screen edge keeps the Dock up.
        if self.hides() && y >= self.thick as f32 - 3.0 * cx.s {
            return true;
        }
        x >= px - edge && x <= px + pw + edge && y >= py - m.extra * self.mag.v.clamp(0.0, 1.0) - edge
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, menu: &mut Menu, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if let Some(&(_, mon)) = self.edges.iter().find(|e| e.0 == hwnd) {
            // Pointer pushed against the edge of another display: come over.
            if msg == WM_MOUSEMOVE && self.drag.is_none() && !menu.visible {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.move_to(cx, mon);
                self.enter(self.along(pt.x, pt.y));
            }
            // Everything else (hit testing above all) goes the default way, or
            // Windows would never send the pointer's moves here.
            return (msg == WM_MOUSEMOVE).then_some(LRESULT(0));
        }
        let on_handle = self.handle.as_ref().is_some_and(|h| h.0 == hwnd);
        if on_handle || hwnd == self.glass.hwnd || hwnd == self.hwnd {
            if let Some(r) = self.on_pointer(cx, menu, msg, lp) {
                return Some(r);
            }
        }
        if on_handle {
            // With the mouse (touch controls set to "always on").
            if msg == WM_LBUTTONUP {
                self.touch_open();
            }
            return None;
        }
        if hwnd == self.glass.hwnd {
            if msg == WM_MOUSEMOVE && !self.hover {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                self.enter(self.along(pt.x, pt.y));
            }
            return None;
        }
        if hwnd != self.hwnd {
            return None;
        }
        match msg {
            WM_LBUTTONDOWN => {
                let (x, y) = self.geo().logical(lp_x(lp) as f32, lp_y(lp) as f32);
                if let Some(i) = self.hover_idx.filter(|&i| self.items.get(i).is_some_and(|it| it.kind == Kind::App)) {
                    self.drag = Some(Drag { idx: i, start: (x, y), pos: (x, y), active: false });
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE if self.drag.is_some() => {
                let (x, y) = self.geo().logical(lp_x(lp) as f32, lp_y(lp) as f32);
                self.drag_to(cx, x, y);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE if self.drag.is_some() => Some(LRESULT(0)),
            WM_CAPTURECHANGED => {
                if let Some(d) = self.drag.take() {
                    if d.active {
                        self.drop_item(cx, d);
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let (x, y) = self.geo().logical(lp_x(lp) as f32, lp_y(lp) as f32);
                if !self.in_zone(cx, x, y) {
                    self.leave();
                    return Some(LRESULT(0));
                }
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                self.enter(x);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                // The pointer may have moved onto our own popup menu; keep the Dock up then.
                if !menu.visible {
                    self.leave();
                } else {
                    self.tracking = false;
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                match self.drag.take() {
                    Some(d) => {
                        unsafe {
                            let _ = ReleaseCapture();
                        }
                        if d.active {
                            self.drop_item(cx, d);
                        } else {
                            self.click(cx, menu);
                        }
                    }
                    None => self.click(cx, menu),
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                self.context_menu(cx, menu);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == FUN_TIMER => {
                // Nothing to animate while the Dock is out of sight; look less
                // often then, and while the cat sits still in silence.
                let visible = self.shown && self.hide.v < 0.98;
                if visible && self.fun.tick() {
                    self.dirty = true;
                }
                let want = if visible { self.fun.interval() } else { 1000 };
                if want != self.fun_ms {
                    self.fun_ms = want;
                    unsafe {
                        SetTimer(Some(self.hwnd), FUN_TIMER, want, None);
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_DND => Some(LRESULT(self.drag_files(cx, wp.0, lp) as isize)),
            _ => None,
        }
    }

    fn click(&mut self, cx: &mut Ctx, menu: &mut Menu) {
        let Some(i) = self.hover_idx else { return };
        let Some(it) = self.items.get_mut(i) else { return };
        match it.kind {
            Kind::Launchpad => cx.cmds.push(Cmd::Launchpad),
            Kind::Finder => cx.cmds.push(Cmd::OpenFinder(None)),
            Kind::Downloads => self.downloads_menu(cx, menu),
            Kind::Clock => cx.cmds.push(Cmd::Launch("https://www.msn.com/weather/forecast".into())),
            Kind::MinWin => cx.cmds.push(Cmd::Activate(HWND(it.win as *mut _))),
            Kind::Trash => cx.cmds.push(Cmd::Launch("shell:RecycleBinFolder".into())),
            Kind::Sep => {}
            Kind::App => {
                // The window list may be a moment old; a closed window can't be activated.
                cx.tracker.refresh();
                let wins: Vec<HWND> = cx.tracker.windows_of(&it.key).map(|w| w.hwnd).collect();
                let shift = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) } < 0;
                if wins.is_empty() || shift {
                    // Not running, or Shift+click: start it (a new window if it runs).
                    shell_open(&it.launch);
                    if cx.animate {
                        it.bounce = Some((Instant::now(), None));
                    }
                } else {
                    let live = unsafe { GetForegroundWindow() };
                    let fg = if tracker::window_pid(live) == std::process::id() { cx.tracker.fg } else { live };
                    let front_is_ours = wins.contains(&fg) && unsafe { !IsIconic(fg).as_bool() };
                    if !front_is_ours {
                        // Like macOS: the app comes forward with all of its windows.
                        tracker::bring_all_to_front(&wins);
                    } else {
                        // The app is in front: hide all of its windows (the
                        // front one with the genie). Previews show on hover.
                        cx.cmds.push(Cmd::MinimizeAll(fg, wins));
                    }
                }
                self.dirty = true;
            }
        }
    }

    /// App key of item `i` and where its preview should hang: the point of
    /// the panel's inner face level with the icon, and the Dock's edge.
    pub fn preview_target(&self, i: usize) -> Option<(AppKey, (i32, i32, Side))> {
        let it = self.items.get(i).filter(|it| it.kind == Kind::App && it.running)?;
        let (left, w, _) = *self.lay.slots.get(i)?;
        let (x, y) = self.screen(left + w / 2.0, self.lay.panel.1);
        Some((it.key.clone(), (x, y, self.side)))
    }

    /// How far out an icon must be pulled to take it out of the Dock.
    fn remove_distance(cx: &Ctx) -> f32 {
        metrics(cx).panel_h * 1.6
    }

    fn drag_removes(&self, cx: &Ctx, d: &Drag) -> bool {
        self.items.get(d.idx).is_some_and(|it| it.pinned) && d.start.1 - d.pos.1 > Self::remove_distance(cx)
    }

    /// Pointer moved while an icon is held: follow it and make room.
    fn drag_to(&mut self, cx: &Ctx, x: f32, y: f32) {
        let Some(mut d) = self.drag else { return };
        d.pos = (x, y);
        if !d.active && ((x - d.start.0).abs() > 6.0 * cx.s || (y - d.start.1).abs() > 6.0 * cx.s) {
            d.active = true;
            self.label.set(0.0);
        }
        if d.active {
            self.cursor = x;
            self.mag.set(1.0);
            // Apps live between Launchpad (and Finder) and the separator.
            let first = self.items.iter().rposition(|it| matches!(it.kind, Kind::Launchpad | Kind::Finder)).map_or(0, |i| i + 1);
            let sep = self.items.iter().position(|it| it.kind == Kind::Sep).unwrap_or(self.items.len());
            let center = |lay: &Lay, j: usize| lay.slots.get(j).map(|&(l, w, _)| l + w / 2.0);
            loop {
                let i = d.idx;
                let Some(&(_, w, _)) = self.lay.slots.get(i) else { break };
                if i + 1 < sep && center(&self.lay, i + 1).is_some_and(|c| x > c) {
                    self.items.swap(i, i + 1);
                    self.lay.slots.swap(i, i + 1);
                    // The neighbour moved one slot left: start it where it was.
                    self.items[i].slide.v += w;
                    d.idx = i + 1;
                } else if i > first && center(&self.lay, i - 1).is_some_and(|c| x < c) {
                    self.items.swap(i, i - 1);
                    self.lay.slots.swap(i, i - 1);
                    self.items[i].slide.v -= w;
                    d.idx = i - 1;
                } else {
                    break;
                }
            }
        }
        self.drag = Some(d);
        self.dirty = true;
    }

    /// Icon let go: keep the new order, or take it out of the Dock.
    fn drop_item(&mut self, cx: &mut Ctx, d: Drag) {
        if self.drag_removes(cx, &d) {
            let launch = self.items[d.idx].launch.clone();
            cx.cmds.push(Cmd::Unpin(launch));
        } else if let Some(it) = self.items.get_mut(d.idx) {
            // Dragging a running app into place keeps it in the Dock, like macOS.
            it.pinned = true;
            cx.cfg.dock.pinned = self.items.iter().filter(|it| it.kind == Kind::App && it.pinned).map(|it| it.launch.clone()).collect();
            cx.cfg.save();
        }
        if !self.in_zone(cx, d.pos.0, d.pos.1) {
            self.leave();
        }
        self.dirty = true;
    }

    /// Keep the Dock shown (e.g. while its menu is open), then let auto-hide resume.
    pub fn set_held(&mut self, cx: &Ctx, on: bool) {
        if self.held == on {
            return;
        }
        self.held = on;
        if !on && self.hover {
            // The pointer may have left while the menu was up (that leave was
            // ignored); without this the Dock would stay magnified.
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &mut pt);
            }
            let (x, y) = self.geo().logical(pt.x as f32, pt.y as f32);
            if !self.in_zone(cx, x, y) {
                self.leave();
            }
        }
        if on {
            self.hide_at = None;
            self.hide.set(0.0);
        } else if self.hides() && !self.hover {
            self.hide_at = Some(Instant::now() + std::time::Duration::from_millis(700));
        }
        self.dirty = true;
    }

    fn pinned_now(cx: &Ctx) -> Vec<String> {
        cx.cfg.dock.pinned.clone()
    }

    /// The running app under the pointer, if any.
    pub fn hovered_app(&self) -> Option<(AppKey, (i32, i32, Side))> {
        if !self.hover || self.drag.is_some_and(|d| d.active) {
            return None;
        }
        self.preview_target(self.hover_idx?)
    }

    fn context_menu(&mut self, cx: &mut Ctx, menu: &mut Menu) {
        let mut items = Vec::new();
        if let Some(i) = self.hover_idx {
            let it = &self.items[i];
            if it.kind == Kind::App {
                // Jump list: recent files this app opens.
                let exe = it.key.exe.clone().or_else(|| icons::link_target(&it.launch)).unwrap_or_else(|| it.launch.clone());
                let files = recent::for_app(&exe, 5);
                if !files.is_empty() {
                    items.push(MenuItem::disabled("Recent"));
                    for f in files {
                        items.push(MenuItem::new(&recent::short(&f.name, 40), Cmd::Launch(f.path)));
                    }
                    items.push(MenuItem::sep());
                }
                items.push(MenuItem::new(if it.running { "New Window" } else { "Open" }, Cmd::Launch(it.launch.clone())));
                items.push(MenuItem::sep());
                if it.pinned {
                    items.push(MenuItem::new("Remove from Dock", Cmd::Unpin(it.launch.clone())));
                } else {
                    items.push(MenuItem::new("Keep in Dock", Cmd::Pin(it.launch.clone())));
                }
                if it.running {
                    items.push(MenuItem::sep());
                    items.push(MenuItem::new("Quit", Cmd::CloseApp(it.key.clone())));
                }
            } else if it.kind == Kind::MinWin {
                items.push(MenuItem::new("Restore", Cmd::Activate(HWND(it.win as *mut _))));
            } else if it.kind == Kind::Finder {
                items.push(MenuItem::new("Open Finder", Cmd::OpenFinder(None)));
                items.push(MenuItem::new("Home", Cmd::OpenFinder(Some(crate::ui::finder::home()))));
                if let Some(dir) = recent::downloads_dir() {
                    items.push(MenuItem::new("Downloads", Cmd::OpenFinder(Some(dir))));
                }
                if it.running {
                    items.push(MenuItem::sep());
                    items.push(MenuItem::new("Close", Cmd::CloseFinder));
                }
            } else if it.kind == Kind::Downloads {
                if let Some(dir) = recent::downloads_dir() {
                    items.push(MenuItem::new("Open Downloads", Cmd::Launch(dir)));
                }
            } else if it.kind == Kind::Trash {
                items.push(MenuItem::new("Open", Cmd::Launch("shell:RecycleBinFolder".into())));
                items.push(MenuItem::new("Empty Recycle Bin", Cmd::EmptyTrash));
            }
        }
        if items.is_empty() {
            items.push(MenuItem::check("Turn Hiding On", Cmd::ToggleDockHiding, self.autohide));
            items.push(MenuItem::new("Dock Settings…", Cmd::OpenSettings));
            items.push(MenuItem::sep());
            items.push(MenuItem::new("Quit WinMacDock", Cmd::QuitSelf));
        }
        let (x, y, anchor) = self.menu_anchor(cx);
        self.label.set(0.0);
        menu.show(cx, items, x, y, anchor, MENU_TAG_DOCK);
    }

    /// Once a minute: the clock tile changes, and the weather is asked for
    /// again every half hour.
    pub fn tick_clock(&mut self, cx: &Ctx) {
        let Some(it) = self.items.iter_mut().find(|i| i.kind == Kind::Clock) else { return };
        it.name = clock_label();
        if self.weather_at.is_none_or(|t| t.elapsed().as_secs() >= 30 * 60) {
            self.weather_at = Some(Instant::now());
            let d = &cx.cfg.dock;
            let fixed = (d.latitude != 0.0 || d.longitude != 0.0).then_some((d.latitude, d.longitude));
            crate::win::weather::refresh(cx.main, fixed);
        }
        self.dirty = true;
    }

    /// The Recycle Bin may have changed: show the empty or full bin.
    pub fn trash_check(&mut self, cx: &Ctx) {
        let full = crate::win::trash::is_full();
        if full == self.trash_full {
            return;
        }
        self.trash_full = full;
        let px = Self::icon_px(cx);
        if let Some(it) = self.items.iter_mut().find(|i| i.kind == Kind::Trash) {
            it.icon = crate::win::trash::icon(&cx.gfx, full, px);
            self.dirty = true;
        }
    }

    /// New weather arrived.
    pub fn weather_changed(&mut self) {
        if let Some(it) = self.items.iter_mut().find(|i| i.kind == Kind::Clock) {
            it.name = clock_label();
            self.dirty = true;
        }
    }

    /// The Downloads stack: the newest files, newest first, above the Dock.
    fn downloads_menu(&mut self, cx: &mut Ctx, menu: &mut Menu) {
        let Some(dir) = recent::downloads_dir() else { return };
        let mut items: Vec<MenuItem> = recent::downloads(12).into_iter().map(|f| MenuItem::new(&recent::short(&f.name, 44), Cmd::Launch(f.path))).collect();
        if items.is_empty() {
            items.push(MenuItem::disabled("No downloads"));
        }
        items.push(MenuItem::sep());
        // Says where it opens: our Finder, or File Explorer when that is turned off.
        let label = if cx.cfg.finder.enabled { "Open in Finder" } else { "Open in File Explorer" };
        items.push(MenuItem::new(label, Cmd::Launch(dir)));
        let (x, y, anchor) = self.menu_anchor(cx);
        self.label.set(0.0);
        menu.show(cx, items, x, y, anchor, MENU_TAG_DOCK);
    }

    /// Where a menu opens: next to the hovered item (or the pointer), away
    /// from the screen edge, in screen pixels.
    fn menu_anchor(&self, cx: &Ctx) -> (i32, i32, Anchor) {
        let a = self.hover_idx.and_then(|i| self.lay.slots.get(i)).map_or(self.cursor, |&(l, w, _)| l + w / 2.0);
        let (x, y) = self.screen(a, self.lay.panel.1 - 10.0 * cx.s);
        let anchor = match self.side {
            Side::Bottom => Anchor::Above,
            Side::Left => Anchor::RightOf,
            Side::Right => Anchor::LeftOf,
        };
        (x, y, anchor)
    }

    /// Item at a place along the Dock, if any.
    fn item_at(&self, cx: &Ctx, x: f32) -> Option<usize> {
        let lay = self.layout(cx);
        lay.slots.iter().position(|&(l, w, _)| x >= l && x < l + w).filter(|&i| self.items[i].kind != Kind::Sep)
    }

    /// Files dragged over the Dock (see `droptarget`); returns the DROPEFFECT.
    fn drag_files(&mut self, cx: &mut Ctx, what: usize, lp: LPARAM) -> u32 {
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
        match what {
            DND_OVER => {
                let (sx, sy) = droptarget::unpack(lp);
                let x = self.along(sx, sy);
                self.enter(x);
                match self.item_at(cx, x).map(|i| self.items[i].kind) {
                    Some(Kind::App) => DROPEFFECT_COPY.0,
                    Some(Kind::Trash) => DROPEFFECT_MOVE.0,
                    _ => DROPEFFECT_NONE.0,
                }
            }
            DND_DROP => {
                let d = unsafe { Box::from_raw(lp.0 as *mut Dropped) };
                let x = self.along(d.x, d.y);
                // Lay the icons out for where the pointer is now, as they are drawn.
                self.cursor = x;
                let target = self.item_at(cx, x);
                self.leave();
                let Some(i) = target else { return DROPEFFECT_NONE.0 };
                let it = &mut self.items[i];
                match it.kind {
                    Kind::App => {
                        open_with(&it.launch, &d.files);
                        if cx.animate && !it.running {
                            it.bounce = Some((Instant::now(), None));
                        }
                        DROPEFFECT_COPY.0
                    }
                    Kind::Trash => {
                        // To the Recycle Bin, like the Trash on a Mac; it can be put back.
                        crate::win::fsops::run(cx.main, cx.main, crate::win::fsops::Op::Trash(d.files.clone()));
                        DROPEFFECT_MOVE.0
                    }
                    _ => DROPEFFECT_NONE.0,
                }
            }
            DND_LEAVE => {
                self.leave();
                DROPEFFECT_NONE.0
            }
            _ => DROPEFFECT_NONE.0,
        }
    }

    pub fn needs_frame(&self) -> bool {
        self.shown
            && (self.dirty
                || self.mag.active()
                || self.label.active()
                || self.hide.active()
                || self.hide_at.is_some()
                || self.drag.is_some_and(|d| d.active)
                || self.items.iter().any(|it| it.appear.active() || it.slide.active() || it.bounce.is_some()))
    }

    pub fn frame(&mut self, cx: &mut Ctx, dt: f32) {
        if !self.shown {
            return;
        }
        self.dirty = false;
        self.mag.tick(dt);
        self.label.tick(dt);
        if self.hide_at.is_some_and(|t| Instant::now() >= t) {
            self.hide_at = None;
            if !self.hover && !self.held && self.hides() {
                self.hide.set(1.0);
            }
        }
        self.hide.tick(dt);
        self.update_handle(cx);
        let mut gone = false;
        for it in self.items.iter_mut() {
            it.slide.tick(dt);
            it.appear.tick(dt);
            gone |= it.removing && !it.appear.active() && it.appear.v < 0.02;
        }
        if gone {
            self.items.retain(|it| !(it.removing && !it.appear.active() && it.appear.v < 0.02));
        }

        let m = metrics(cx);
        let s = cx.s;
        let lay = self.layout(cx);
        let (px, py, pw, ph) = lay.panel;

        // Which item is under the cursor (in the magnified layout).
        let hit = if self.hover {
            lay.slots
                .iter()
                .position(|&(l, w, _)| self.cursor >= l && self.cursor < l + w)
                .filter(|&i| self.items[i].kind != Kind::Sep)
        } else {
            None
        };
        // No name label while an icon is being dragged.
        let hit = if self.drag.is_some_and(|d| d.active) { None } else { hit };
        if hit != self.hover_idx {
            self.hover_idx = hit;
            match hit {
                Some(i) => {
                    // Beside a Dock at a side there is only so much room.
                    self.label_text = if self.side == Side::Bottom { self.items[i].name.clone() } else { recent::short(&self.items[i].name, 28) };
                    self.label.set(1.0);
                }
                None => self.label.set(0.0),
            }
        }

        let geo = self.geo();
        // The panel in window pixels.
        let (wx, wy, ww, wh) = geo.rc(px, py, pw, ph);
        if self.hides() && self.hide.v > 0.985 && !self.hide.active() {
            // Hidden: leave an invisible 2px strip at the screen edge to catch the pointer.
            self.glass.set_opacity(0.0);
            // The whole edge reveals the Dock: its place cannot be seen while hidden.
            let (x, y, w, h) = place(self.side, self.mon, 2);
            self.glass.set_rect(x, y, w, h, 0);
        } else {
            self.glass.set_opacity(1.0);
            self.glass.set_rect(self.win_x + wx.round() as i32, self.win_y + wy.round() as i32, ww.round() as i32, wh.round() as i32, (20.0 * s) as i32);
        }

        self.surf.begin(&cx.gfx);
        let edge = if cx.dark { rgba(1.0, 1.0, 1.0, 0.16) } else { rgba(1.0, 1.0, 1.0, 0.55) };
        cx.gfx.stroke_rrect(rect(wx.round() + 0.5, wy.round() + 0.5, ww.round() - 1.0, wh.round() - 1.0), 20.0 * s, 1.0, edge);

        if self.fun.enabled() {
            // On the panel's upper end, whichever way the Dock lies.
            self.fun.draw(cx, wx, wy, ww, self.side != Side::Bottom);
        }

        let bottom = py + ph - m.pad_bottom;
        let now = Instant::now();
        for (i, it) in self.items.iter_mut().enumerate() {
            let (left, w, scale) = lay.slots[i];
            let a = it.appear.v.clamp(0.0, 1.0);
            if it.kind == Kind::Sep {
                let c = if cx.dark { rgba(1.0, 1.0, 1.0, 0.22 * a) } else { rgba(0.0, 0.0, 0.0, 0.2 * a) };
                let ((x0, y0), (x1, y1)) = (geo.pt(left + w / 2.0, py + 9.0 * s), geo.pt(left + w / 2.0, py + ph - 9.0 * s));
                cx.gfx.line(x0, y0, x1, y1, 1.0, c);
                continue;
            }

            // Launch bounce: parabolic hops until the app's window shows up.
            let mut lift = 0.0;
            if let Some((t0, end)) = it.bounce {
                let t = now.duration_since(t0).as_secs_f32();
                let end = end.or_else(|| {
                    (it.running || t > 8.0).then(|| ((t / BOUNCE_PERIOD).ceil().max(1.0)) * BOUNCE_PERIOD)
                });
                match end {
                    Some(e) if t >= e => it.bounce = None,
                    _ => {
                        it.bounce = Some((t0, end));
                        let p = (t / BOUNCE_PERIOD).fract();
                        lift = 4.0 * p * (1.0 - p) * m.icon * 0.5;
                    }
                }
            }

            let dragged = self.drag.is_some_and(|d| d.active && d.idx == i);
            let size = m.icon * scale * it.appear.v.clamp(0.0, 1.1);
            let left = left + it.slide.v;
            let x = left + (w - size) / 2.0;
            if dragged {
                // Its place stays open; the icon itself is drawn at the pointer below.
                continue;
            }
            let mut y = bottom - size - lift;
            // At rest, land on whole pixels so icons stay crisp (moving icons
            // keep sub-pixel positions for smooth motion).
            let (x, size) = if (scale - 1.0).abs() < 0.002 && !it.appear.active() && it.slide.v.abs() < 0.5 && lift == 0.0 {
                y = y.round();
                (x.round(), size.round())
            } else {
                (x, size)
            };
            // From here on x and y are window pixels.
            let across = y;
            let (x, y, _, _) = geo.rc(x, y, size, size);
            let r = rect(x, y, size, size);
            match (&it.icon, it.kind) {
                (_, Kind::Launchpad) => draw_launchpad(cx, x, y, size, a),
                (_, Kind::Finder) => draw_finder(cx, x, y, size, a),
                (_, Kind::Clock) => draw_clock(cx, x, y, size, a),
                (thumb, Kind::MinWin) => {
                    // The window's picture, fitted into the icon's square, with
                    // its app's icon in the corner.
                    let (pw, ph) = thumb.as_ref().map_or((16.0, 10.0), |b| unsafe {
                        let sz = b.GetSize();
                        (sz.width.max(1.0), sz.height.max(1.0))
                    });
                    let k = (size / pw).min(size * 0.86 / ph);
                    let (tw, th) = (pw * k, ph * k);
                    let tr = rect(x + (size - tw) / 2.0, y + (size - th) / 2.0, tw, th);
                    match thumb {
                        Some(bmp) => cx.gfx.bitmap(bmp, tr, a),
                        None => cx.gfx.fill_rrect(tr, 3.0 * s, if cx.dark { rgba(0.26, 0.26, 0.28, a) } else { rgba(0.93, 0.93, 0.95, a) }),
                    }
                    cx.gfx.stroke_rrect(tr, 2.0 * s, 1.0, rgba(0.0, 0.0, 0.0, 0.25 * a));
                    if let Some(b) = &it.badge {
                        let bs = size * 0.46;
                        cx.gfx.bitmap(b, rect(x + size - bs, y + size - bs, bs, bs), a);
                    }
                }
                (Some(bmp), _) => cx.gfx.bitmap(bmp, r, a),
                (None, _) => cx.gfx.fill_rrect(r, size * 0.22, rgba(0.5, 0.5, 0.55, 0.8 * a)),
            }
            if it.running {
                let c = if cx.dark { rgba(1.0, 1.0, 1.0, 0.85 * a) } else { rgba(0.0, 0.0, 0.0, 0.6 * a) };
                let (dx, dy) = geo.pt(left + w / 2.0, py + ph - 5.0 * s);
                cx.gfx.fill_circle(dx, dy, 2.0 * s, c);
            }
            if self.hover_idx == Some(i) {
                self.label_pos = (left + w / 2.0, across);
            }
        }

        // The icon being dragged follows the pointer.
        if let Some(d) = self.drag.filter(|d| d.active) {
            if let Some(it) = self.items.get(d.idx) {
                let size = m.icon * m.max_scale.max(1.2);
                let (x, y, _, _) = geo.rc(d.pos.0 - size / 2.0, (d.pos.1 - size / 2.0).max(0.0), size, size);
                let removing = self.drag_removes(cx, &d);
                let a = if removing { 0.55 } else { 0.95 };
                match &it.icon {
                    Some(bmp) => cx.gfx.bitmap(bmp, rect(x, y, size, size), a),
                    None => cx.gfx.fill_rrect(rect(x, y, size, size), size * 0.22, rgba(0.5, 0.5, 0.55, 0.8 * a)),
                }
                if removing {
                    let r = rect((x + size / 2.0 - 40.0 * s).max(0.0), (y - 30.0 * s).max(0.0), 80.0 * s, 24.0 * s);
                    cx.gfx.fill_rrect(r, 7.0 * s, rgba(0.16, 0.16, 0.17, 0.92));
                    cx.gfx.text("Remove", 12.5 * s, 600, r, 0, rgba(1.0, 1.0, 1.0, 0.95));
                }
            }
        }

        // Name label above the hovered icon (beside it for a Dock at a side).
        let la = self.label.v.clamp(0.0, 1.0);
        if la > 0.01 && !self.label_text.is_empty() {
            let tw = cx.gfx.text_width(&self.label_text, 13.0 * s, 400);
            let (lw, lh) = (tw + 22.0 * s, 26.0 * s);
            let off = 8.0 * s + (1.0 - la) * 4.0 * s;
            let r = if self.side == Side::Bottom {
                let lx = (self.label_pos.0 - lw / 2.0).clamp(4.0, self.len() as f32 - lw - 4.0);
                rect(lx, (self.label_pos.1 - lh - off).max(0.0), lw, lh)
            } else {
                let (x, y, w, h) = geo.rc(self.label_pos.0 - lh / 2.0, (self.label_pos.1 - off - lw).max(0.0), lh, lw);
                rect(x, y, w, h)
            };
            let (bg, fg) = if cx.dark {
                (rgba(0.16, 0.16, 0.17, 0.92 * la), rgba(1.0, 1.0, 1.0, 0.95 * la))
            } else {
                (rgba(0.96, 0.96, 0.96, 0.94 * la), rgba(0.0, 0.0, 0.0, 0.9 * la))
            };
            cx.gfx.fill_rrect(r, 7.0 * s, bg);
            cx.gfx.stroke_rrect(r, 7.0 * s, 1.0, rgba(0.5, 0.5, 0.5, 0.35 * la));
            cx.gfx.text(&self.label_text, 13.0 * s, 400, r, 0, fg);
        }
        self.surf.end(&cx.gfx);
        self.lay = lay;
    }
}

impl Item {
    fn fixed(kind: Kind, name: &str, icon: Option<ID2D1Bitmap>) -> Self {
        Self {
            kind,
            key: AppKey::default(),
            launch: String::new(),
            name: name.into(),
            icon,
            win: 0,
            badge: None,
            pinned: true,
            running: false,
            removing: false,
            appear: Spring::new(1.0, 260.0, 26.0),
            bounce: None,
            slide: Spring::new(0.0, 420.0, 36.0),
        }
    }
}

/// "Fri 18 Dec · Partly cloudy", the clock tile's label.
fn clock_label() -> String {
    let date = crate::win::status::date_text().1;
    match crate::win::weather::current() {
        Some(w) => format!("{date} · {}", w.sky.name(w.day)),
        None => date,
    }
}

/// The clock tile: the time over the weather (or the date until it is known).
fn draw_clock(cx: &mut Ctx, x: f32, y: f32, size: f32, a: f32) {
    let inset = size * 0.06;
    let tile = rect(x + inset, y + inset, size - inset * 2.0, size - inset * 2.0);
    let weather = crate::win::weather::current();
    let night = weather.is_some_and(|w| !w.day);
    let (top, bottom) = if night { (rgba(0.10, 0.12, 0.30, a), rgba(0.22, 0.20, 0.42, a)) } else { (rgba(0.16, 0.48, 0.92, a), rgba(0.40, 0.72, 0.98, a)) };
    cx.gfx.gradient_rrect(tile, size * 0.22, &[top, top, bottom, bottom]);
    cx.gfx.stroke_rrect(tile, size * 0.22, 1.0, rgba(1.0, 1.0, 1.0, 0.18 * a));
    let (hour, minute) = crate::win::status::hour_minute(cx.cfg.menubar.clock_24h);
    let white = rgba(1.0, 1.0, 1.0, a);
    cx.gfx.text(&format!("{hour}:{minute:02}"), size * 0.27, 600, rect(x, y + size * 0.13, size, size * 0.34), 0, white);
    let row = rect(x, y + size * 0.50, size, size * 0.34);
    match weather {
        Some(w) => {
            let deg = if cx.cfg.dock.fahrenheit { w.temp * 9.0 / 5.0 + 32.0 } else { w.temp };
            draw_sky(cx, w.sky, w.day, x + size * 0.32, y + size * 0.67, size * 0.13, a);
            cx.gfx.text(&format!("{}°", deg.round() as i32), size * 0.21, 500, rect(x + size * 0.46, row.top, size * 0.44, size * 0.34), 0, white);
        }
        None => {
            cx.gfx.text(&crate::win::status::date_text().0, size * 0.19, 500, row, 0, rgba(1.0, 1.0, 1.0, 0.85 * a));
        }
    }
}

/// A small weather picture centred on (cx0, cy0), about 2r wide.
fn draw_sky(cx: &Ctx, sky: crate::win::weather::Sky, day: bool, cx0: f32, cy0: f32, r: f32, a: f32) {
    use crate::win::weather::Sky;
    let g = &cx.gfx;
    let sun = |x: f32, y: f32, k: f32| {
        if day {
            let c = rgba(1.0, 0.84, 0.25, a);
            g.fill_circle(x, y, r * 0.5 * k, c);
            for i in 0..8 {
                let (sn, cs) = (i as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
                g.line(x + cs * r * 0.68 * k, y + sn * r * 0.68 * k, x + cs * r * 0.95 * k, y + sn * r * 0.95 * k, (r * 0.14).max(1.0), c);
            }
        } else {
            g.fill_circle(x, y, r * 0.62 * k, rgba(0.98, 0.95, 0.80, a));
            g.fill_circle(x + r * 0.3 * k, y - r * 0.2 * k, r * 0.52 * k, rgba(0.14, 0.14, 0.34, a));
        }
    };
    let cloud = |y: f32, c: windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F| {
        g.fill_circle(cx0 - r * 0.42, y + r * 0.12, r * 0.38, c);
        g.fill_circle(cx0 + r * 0.05, y - r * 0.12, r * 0.50, c);
        g.fill_circle(cx0 + r * 0.50, y + r * 0.14, r * 0.34, c);
        g.fill_rrect(rect(cx0 - r * 0.50, y + r * 0.05, r * 1.05, r * 0.45), r * 0.2, c);
    };
    let white = rgba(1.0, 1.0, 1.0, a);
    let grey = rgba(0.86, 0.89, 0.94, a);
    match sky {
        Sky::Clear => sun(cx0, cy0, 1.0),
        Sky::Partly => {
            sun(cx0 + r * 0.35, cy0 - r * 0.3, 0.75);
            cloud(cy0 + r * 0.15, white);
        }
        Sky::Cloudy => cloud(cy0, white),
        Sky::Fog => {
            for i in 0..3 {
                let y = cy0 + (i as f32 - 1.0) * r * 0.5;
                g.line(cx0 - r * 0.8, y, cx0 + r * 0.8, y, (r * 0.2).max(1.0), grey);
            }
        }
        Sky::Rain | Sky::Snow | Sky::Storm => {
            cloud(cy0 - r * 0.3, grey);
            for i in 0..3 {
                let x = cx0 + (i as f32 - 1.0) * r * 0.45;
                match sky {
                    Sky::Rain => g.line(x + r * 0.1, cy0 + r * 0.4, x - r * 0.1, cy0 + r * 0.9, (r * 0.14).max(1.0), rgba(0.75, 0.90, 1.0, a)),
                    Sky::Snow => g.fill_circle(x, cy0 + r * 0.7, r * 0.13, white),
                    _ if i == 1 => {
                        let c = rgba(1.0, 0.85, 0.25, a);
                        g.line(x + r * 0.15, cy0 + r * 0.3, x - r * 0.12, cy0 + r * 0.65, (r * 0.16).max(1.0), c);
                        g.line(x - r * 0.12, cy0 + r * 0.65, x + r * 0.12, cy0 + r * 0.65, (r * 0.16).max(1.0), c);
                        g.line(x + r * 0.12, cy0 + r * 0.65, x - r * 0.15, cy0 + r * 1.0, (r * 0.16).max(1.0), c);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Our own Launchpad glyph: a rounded tile with a 3×3 grid of colored dots.
fn draw_launchpad(cx: &Ctx, x: f32, y: f32, size: f32, a: f32) {
    let inset = size * 0.06;
    let tile = rect(x + inset, y + inset, size - inset * 2.0, size - inset * 2.0);
    cx.gfx.fill_rrect(tile, size * 0.22, rgba(0.20, 0.21, 0.25, a));
    cx.gfx.stroke_rrect(tile, size * 0.22, 1.0, rgba(1.0, 1.0, 1.0, 0.18 * a));
    const COLORS: [(f32, f32, f32); 9] = [
        (1.00, 0.33, 0.30),
        (1.00, 0.62, 0.10),
        (1.00, 0.84, 0.10),
        (0.25, 0.80, 0.40),
        (0.20, 0.75, 0.90),
        (0.10, 0.52, 1.00),
        (0.55, 0.40, 0.95),
        (0.95, 0.35, 0.65),
        (0.75, 0.76, 0.80),
    ];
    let cell = (size - inset * 2.0) / 4.0;
    for (i, (r, g, b)) in COLORS.iter().enumerate() {
        let cxp = x + inset + cell * (1.0 + (i % 3) as f32);
        let cyp = y + inset + cell * (1.0 + (i / 3) as f32);
        let d = cell * 0.36;
        cx.gfx.fill_rrect(rect(cxp - d, cyp - d, d * 2.0, d * 2.0), d * 0.45, rgba(*r, *g, *b, a));
    }
}

/// Our file manager's glyph: a blue tile with a folder on it.
fn draw_finder(cx: &Ctx, x: f32, y: f32, size: f32, a: f32) {
    let inset = size * 0.06;
    let side = size - inset * 2.0;
    let tile = rect(x + inset, y + inset, side, side);
    cx.gfx.gradient_rrect(tile, size * 0.22, &[rgba(0.30, 0.68, 1.0, a), rgba(0.05, 0.42, 0.95, a)]);
    cx.gfx.stroke_rrect(tile, size * 0.22, 1.0, rgba(1.0, 1.0, 1.0, 0.22 * a));
    // The folder: a tab behind, the front over it.
    let (fx, fy, fw, fh) = (x + inset + side * 0.20, y + inset + side * 0.27, side * 0.60, side * 0.46);
    cx.gfx.fill_rrect(rect(fx, fy, fw * 0.46, fh * 0.5), side * 0.05, rgba(1.0, 1.0, 1.0, 0.75 * a));
    cx.gfx.fill_rrect(rect(fx, fy + fh * 0.16, fw, fh * 0.84), side * 0.06, rgba(1.0, 1.0, 1.0, 0.96 * a));
}

impl Drop for Dock {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Open `files` in the app started by `launch` (an .exe or a shortcut). Store
/// apps can't take files this way, so each file opens in its own default app.
fn open_with(launch: &str, files: &[String]) {
    if launch.to_lowercase().starts_with("shell:appsfolder") {
        for f in files {
            shell_open(f);
        }
        return;
    }
    let args = files.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(" ");
    crate::util::shell_open_args(launch, &args);
}

/// The Docks: one on every display, or (when set so, or with one display)
/// a single Dock that moves to the display the pointer pushes against.
pub struct Docks {
    list: Vec<Dock>,
    /// The Dock whose menu is open (it stays shown while it is).
    menu_owner: usize,
}

impl Docks {
    pub fn new(cx: &mut Ctx) -> windows::core::Result<Self> {
        let mons = crate::win::monitors::list();
        let mut list = Vec::new();
        if cx.cfg.dock.all_displays && mons.len() > 1 {
            for (i, &m) in mons.iter().enumerate() {
                match Dock::on(cx, m, false, i == 0) {
                    Ok(d) => list.push(d),
                    // The main display's Dock must be there; another one may fail alone.
                    Err(e) if i == 0 => return Err(e),
                    Err(e) => crate::util::log(&format!("dock on display {i}: {e}")),
                }
            }
        } else {
            list.push(Dock::on(cx, mons[0], true, true)?);
        }
        Ok(Self { list, menu_owner: 0 })
    }

    pub fn shutdown(&mut self) {
        self.list.iter_mut().for_each(Dock::shutdown);
    }

    pub fn set_touch(&mut self, cx: &Ctx) {
        self.list.iter_mut().for_each(|d| d.set_touch(cx));
    }

    /// Make sure every Dock that does not hide still has its space.
    pub fn ensure_reserved(&mut self, cx: &Ctx) -> bool {
        self.list.iter_mut().fold(false, |any, d| d.ensure_reserved(cx) | any)
    }

    pub fn raise(&self) {
        self.list.iter().for_each(Dock::raise);
    }

    pub fn set_finder_open(&mut self, open: bool) {
        self.list.iter_mut().for_each(|d| d.set_finder_open(open));
    }

    pub fn rebuild(&mut self, cx: &mut Ctx) {
        self.list.iter_mut().for_each(|d| d.rebuild(cx));
    }

    pub fn sync(&mut self, cx: &mut Ctx, animate: bool) {
        self.list.iter_mut().for_each(|d| d.sync(cx, animate));
    }

    pub fn set_pinned(&mut self, cx: &mut Ctx, launch: &str, pinned: bool) {
        self.list.iter_mut().for_each(|d| d.set_pinned(cx, launch, pinned));
    }

    pub fn theme_changed(&mut self, cx: &Ctx) {
        self.list.iter_mut().for_each(|d| d.theme_changed(cx));
    }

    pub fn check_covered(&mut self, cx: &Ctx) {
        self.list.iter_mut().for_each(|d| d.check_covered(cx));
    }

    pub fn tick_clock(&mut self, cx: &Ctx) {
        self.list.iter_mut().for_each(|d| d.tick_clock(cx));
    }

    pub fn trash_check(&mut self, cx: &Ctx) {
        self.list.iter_mut().for_each(|d| d.trash_check(cx));
    }

    pub fn weather_changed(&mut self) {
        self.list.iter_mut().for_each(Dock::weather_changed);
    }

    /// Hide the Dock of the display a fullscreen app is on (if any); show the others.
    pub fn update_visibility(&mut self, cx: &Ctx, fullscreen: Option<RECT>) {
        for d in &mut self.list {
            let show = fullscreen.is_none_or(|m| m != d.monitor());
            d.set_visible(show);
            d.check_covered(cx);
            if show {
                // Other always-on-top windows may have been raised over the Dock.
                d.raise();
            }
        }
    }

    /// Where a window minimizes to: its app's icon in the Dock of its own
    /// display (shown for a moment if it hides).
    pub fn genie_target(&mut self, cx: &Ctx, hwnd: HWND, key: &AppKey) -> Option<(i32, i32)> {
        let mon = crate::win::monitors::of_window(hwnd);
        let i = self.list.iter().position(|d| d.monitor() == mon).unwrap_or(0);
        let d = self.list.get_mut(i)?;
        let dest = d.icon_center(cx, key);
        if dest.is_some() {
            d.peek();
        }
        dest
    }

    pub fn set_held(&mut self, cx: &Ctx, on: bool) {
        let owner = self.menu_owner;
        for (i, d) in self.list.iter_mut().enumerate() {
            d.set_held(cx, on && i == owner);
        }
    }

    pub fn hovered_app(&self) -> Option<(AppKey, (i32, i32, Side))> {
        self.list.iter().find_map(Dock::hovered_app)
    }

    pub fn needs_frame(&self) -> bool {
        self.list.iter().any(Dock::needs_frame)
    }

    pub fn frame(&mut self, cx: &mut Ctx, dt: f32) {
        self.list.iter_mut().for_each(|d| d.frame(cx, dt));
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, menu: &mut Menu, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let pinned = Dock::pinned_now(cx);
        let had_menu = menu.visible && menu.owner_tag == MENU_TAG_DOCK;
        for i in 0..self.list.len() {
            let r = self.list[i].on_msg(cx, menu, hwnd, msg, wp, lp);
            if menu.visible && menu.owner_tag == MENU_TAG_DOCK && !had_menu {
                self.menu_owner = i;
            }
            if r.is_some() {
                // Pinned apps put in another order on one Dock: the others follow.
                if self.list.len() > 1 && Dock::pinned_now(cx) != pinned {
                    for (j, d) in self.list.iter_mut().enumerate() {
                        if j != i {
                            d.rebuild(cx);
                        }
                    }
                }
                return r;
            }
        }
        None
    }
}
