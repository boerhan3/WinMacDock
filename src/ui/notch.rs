//! The notch: a black island hanging from the middle of the menu bar that
//! shows what is playing. Resting the pointer on it opens it into a small
//! panel with the cover, the title, the time line and the playback buttons.
//! When the song changes it widens for a moment to show the new title.
//!
//! It also shows, for a moment, the volume or the screen brightness after
//! they change and the battery when the charger is plugged in or out (or
//! the battery runs low). With nothing playing it appears just for that.
//!
//! It is a window of its own, owned by the bar. While closed the window is
//! exactly the notch; it grows to the panel's size only while that is open
//! or moving, so it never swallows clicks meant for what lies below.

use std::sync::Arc;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Ctx};
use crate::render::anim::{lerp, Spring};
use crate::render::gfx::Surface;
use crate::util::{lp_x, lp_y, rect, rgba, WM_MOUSELEAVE};
use crate::win::sysctl::{Art, Job, MediaCmd, MediaInfo};

/// Moves the level bars (and the time line) while something plays.
const TIMER_BARS: usize = 41;
/// Opens the notch once the pointer has rested on it.
const TIMER_HOVER: usize = 42;
/// Closes it a moment after the pointer left, so a slip does not.
const TIMER_LEAVE: usize = 43;
/// Ends the look at a new song's title.
const TIMER_PEEK: usize = 44;
/// Ends a volume, brightness or battery note.
const TIMER_HUD: usize = 45;

/// Sizes in logical pixels.
const CLOSED_W: f32 = 176.0;
const PEEK_W: f32 = 320.0;
const HUD_W: f32 = 290.0;
const OPEN_W: f32 = 348.0;
/// The panel without and with a time line.
const OPEN_H: f32 = 136.0;
const OPEN_H_TIMED: f32 = 156.0;
/// Radius of the curves that join the notch to the screen edge.
const EAR: f32 = 7.0;
const BARS: usize = 4;

/// A short note about something that just changed.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hud {
    Volume { level: f32, muted: bool },
    Brightness(f32),
    /// Battery percent, and whether the charger is plugged in.
    Power { percent: u8, plugged: bool },
}

impl Hud {
    /// How long it stays, in milliseconds.
    fn lasts(&self) -> u32 {
        match self {
            Hud::Power { .. } => 3200,
            _ => 1600,
        }
    }
}

/// What the battery note says.
fn power_text(percent: u8, plugged: bool) -> &'static str {
    match (plugged, percent) {
        (true, 100..) => "Fully charged",
        (true, _) => "Charging",
        (false, ..=10) => "Battery very low",
        (false, ..=20) => "Low battery",
        (false, _) => "On battery",
    }
}

fn volume_glyph(level: f32, muted: bool) -> char {
    match level {
        _ if muted => '\u{E74F}',
        l if l < 0.01 => '\u{E992}',
        l if l < 0.34 => '\u{E993}',
        l if l < 0.67 => '\u{E994}',
        _ => '\u{E995}',
    }
}

/// How large the window is: just the notch, the wider notch, or the panel.
#[derive(Clone, Copy, PartialEq)]
enum Size {
    Closed,
    Peek,
    Open,
}

pub struct Notch {
    hwnd: HWND,
    surf: Option<Surface>,
    shown: bool,
    size: Size,
    /// 0 closed, 1 open.
    open: Spring,
    want_open: bool,
    /// 0 usual width, 1 widened to show a new title.
    peek: Spring,
    /// The song the notch last showed.
    song: Option<String>,
    /// The note shown (kept while it fades), and 0 → 1 as it shows.
    hud: Option<Hud>,
    hud_k: Spring,
    tracking: bool,
    /// The playback button under the pointer.
    hover: Option<usize>,
    /// The cover as received, and its bitmap.
    art_src: Option<Arc<Art>>,
    art: Option<ID2D1Bitmap>,
    phase: f32,
    ticking: bool,
    dirty: bool,
    bar_shown: bool,
    /// Middle of the bar and its top, on screen; the bar's height.
    anchor: (i32, i32, i32),
}

/// A song has a time line when its player tells its length.
fn timed(m: &MediaInfo) -> bool {
    m.len > 1.0
}

/// The three playback buttons of the open panel, from the panel's left edge.
fn buttons(s: f32, timed: bool) -> [D2D_RECT_F; 3] {
    let (w, size, gap) = (OPEN_W * s, 34.0 * s, 14.0 * s);
    let x0 = (w - size * 3.0 - gap * 2.0) / 2.0;
    let y = if timed { 110.0 } else { 90.0 } * s;
    std::array::from_fn(|i| rect(x0 + i as f32 * (size + gap), y, size, size))
}

/// The time line's track: left, right and middle height, from the panel's left edge.
fn track(s: f32) -> (f32, f32, f32) {
    (58.0 * s, (OPEN_W - 58.0) * s, 92.0 * s)
}

/// Height of level bar `i` (0..1) at `phase`; they move out of step.
fn level(i: usize, phase: f32) -> f32 {
    let p = phase * (1.0 + i as f32 * 0.37) + i as f32 * 1.9;
    0.25 + 0.75 * (0.5 + 0.5 * p.sin()) * (0.6 + 0.4 * (p * 0.43).cos().abs())
}

/// Seconds as "3:07" (or "1:02:03").
fn clock(secs: f32) -> String {
    let t = secs.max(0.0) as u32;
    match t / 3600 {
        0 => format!("{}:{:02}", t / 60, t % 60),
        h => format!("{h}:{:02}:{:02}", t / 60 % 60, t % 60),
    }
}

impl Notch {
    pub fn new(owner: HWND) -> Self {
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP, Some(owner));
        Self {
            hwnd,
            surf: None,
            shown: false,
            size: Size::Closed,
            open: Spring::new(0.0, 380.0, 30.0),
            want_open: false,
            peek: Spring::new(0.0, 300.0, 30.0),
            song: None,
            hud: None,
            hud_k: Spring::new(0.0, 300.0, 30.0),
            tracking: false,
            hover: None,
            art_src: None,
            art: None,
            phase: 0.0,
            ticking: false,
            dirty: true,
            bar_shown: false,
            anchor: (0, 0, 0),
        }
    }

    /// Where the bar is (its middle, its top, its height) and whether it shows.
    pub fn place(&mut self, mid_x: i32, top: i32, h: i32, shown: bool) {
        if self.anchor != (mid_x, top, h) || self.bar_shown != shown {
            self.anchor = (mid_x, top, h);
            self.bar_shown = shown;
            self.dirty = true;
        }
    }

    pub fn changed(&mut self) {
        self.dirty = true;
    }

    /// Show a note for a moment (not while the panel is open: it is in use).
    pub fn show_hud(&mut self, hud: Hud) {
        if self.want_open || !self.bar_shown {
            return;
        }
        self.hud = Some(hud);
        self.hud_k.set(1.0);
        self.dirty = true;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_HUD, hud.lasts(), None);
        }
    }

    /// The note is on screen or on its way.
    fn hud_on(&self) -> bool {
        self.hud.is_some() && (self.hud_k.target > 0.0 || self.hud_k.active() || self.hud_k.v > 0.001)
    }

    /// The window size the present state calls for.
    fn wanted(&self) -> Size {
        if self.want_open || self.open.active() || self.open.v > 0.001 {
            Size::Open
        } else if self.peek.target > 0.0 || self.peek.active() || self.peek.v > 0.001 || self.hud_on() {
            Size::Peek
        } else {
            Size::Closed
        }
    }

    pub fn needs_frame(&self) -> bool {
        // A frame after closing gives the window its small size back.
        self.dirty || self.open.active() || self.peek.active() || self.hud_k.active() || (self.shown && self.size != self.wanted())
    }

    fn hide(&mut self) {
        if self.shown {
            self.shown = false;
            self.want_open = false;
            self.hover = None;
            self.open.snap(0.0);
            self.peek.snap(0.0);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = KillTimer(Some(self.hwnd), TIMER_PEEK);
            }
        }
        self.hud = None;
        self.hud_k.snap(0.0);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_HUD);
        }
        self.song = None;
        self.tick_bars(false);
    }

    fn tick_bars(&mut self, on: bool) {
        if on != self.ticking {
            self.ticking = on;
            unsafe {
                if on {
                    SetTimer(Some(self.hwnd), TIMER_BARS, 90, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), TIMER_BARS);
                }
            }
        }
    }

    fn set_open(&mut self, open: bool) {
        if self.want_open != open {
            self.want_open = open;
            self.dirty = true;
        }
        if open {
            // The panel says more than the look at the title (or a note) did.
            self.peek.set(0.0);
            self.hud_k.set(0.0);
        } else {
            self.hover = None;
        }
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, media: &mut Option<MediaInfo>, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        let s = cx.s;
        let has_time = media.as_ref().is_some_and(timed);
        // Pointer positions from the panel's left edge (the window is wider by the ears).
        let (x, y) = (lp_x(lp) as f32 - EAR * s, lp_y(lp) as f32);
        match msg {
            WM_MOUSEMOVE => {
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_LEAVE);
                }
                if !self.want_open && media.is_some() {
                    // On the notch itself, which sits in the middle of a window
                    // that may still be large while it closes.
                    let body = match self.size {
                        Size::Closed => CLOSED_W,
                        Size::Peek => PEEK_W,
                        Size::Open => OPEN_W,
                    } * s;
                    let half = lerp(CLOSED_W, PEEK_W, self.peek.v.clamp(0.0, 1.0)) * s / 2.0;
                    if (x - body / 2.0).abs() <= half && y <= self.anchor.2 as f32 {
                        unsafe {
                            SetTimer(Some(hwnd), TIMER_HOVER, 140, None);
                        }
                    }
                } else {
                    let hover = buttons(s, has_time).iter().position(|b| x >= b.left && x < b.right && y >= b.top && y < b.bottom);
                    if hover != self.hover {
                        self.hover = hover;
                        self.dirty = true;
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_HOVER);
                    SetTimer(Some(hwnd), TIMER_LEAVE, 220, None);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_HOVER => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_HOVER);
                }
                if self.tracking {
                    self.set_open(true);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_LEAVE => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_LEAVE);
                }
                if !self.tracking {
                    self.set_open(false);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_PEEK => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_PEEK);
                }
                self.peek.set(0.0);
                self.dirty = true;
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_HUD => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_HUD);
                }
                self.hud_k.set(0.0);
                self.dirty = true;
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_BARS => {
                self.phase += 0.55;
                self.dirty = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (t0, t1, ty) = track(s);
                if !self.want_open {
                    // A tap (touch has no hover) opens it too; with nothing playing there is nothing to open.
                    if media.is_some() {
                        self.set_open(true);
                    }
                } else if let Some(i) = self.hover {
                    let cmd = [MediaCmd::Previous, MediaCmd::PlayPause, MediaCmd::Next][i];
                    cx.sys.send(Job::Media2(cmd));
                    if let (MediaCmd::PlayPause, Some(m)) = (cmd, media.as_mut()) {
                        // Show the answer at once; the player confirms shortly.
                        m.pos = m.now();
                        m.read_at = Some(std::time::Instant::now());
                        m.playing = !m.playing;
                    }
                    self.dirty = true;
                } else if let Some(m) = media.as_mut().filter(|_| has_time && (y - ty).abs() <= 10.0 * s && x >= t0 - 4.0 * s && x <= t1 + 4.0 * s) {
                    // A click on the time line jumps there.
                    let to = ((x - t0) / (t1 - t0)).clamp(0.0, 1.0) * m.len;
                    cx.sys.send(Job::MediaSeek(to));
                    m.pos = to;
                    m.read_at = Some(std::time::Instant::now());
                    self.dirty = true;
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    pub fn frame(&mut self, cx: &mut Ctx, media: Option<&MediaInfo>, dt: f32) {
        self.dirty = false;
        let m = media.filter(|_| cx.cfg.menubar.notch && self.bar_shown);
        if !self.hud_on() {
            self.hud = None;
        }
        let hud = self.hud.filter(|_| self.bar_shown);
        if m.is_none() && hud.is_none() {
            self.hide();
            return;
        }
        if m.is_none() {
            // Only a note: nothing to open, no song to remember.
            self.want_open = false;
            self.song = None;
        }
        let s = cx.s;

        // A new song: widen for a moment to show its title.
        if let Some(m) = m.filter(|m| self.song.as_deref() != Some(m.title.as_str())) {
            self.song = Some(m.title.clone());
            if !self.want_open {
                self.peek.set(1.0);
                unsafe {
                    SetTimer(Some(self.hwnd), TIMER_PEEK, 3200, None);
                }
            }
        }

        self.open.set(if self.want_open { 1.0 } else { 0.0 });
        if !cx.animate {
            self.open.snap(self.open.target);
            self.peek.snap(self.peek.target);
        }
        if !cx.animate {
            self.hud_k.snap(self.hud_k.target);
        }
        self.open.tick(dt);
        self.peek.tick(dt);
        self.hud_k.tick(dt);
        let t = self.open.v.clamp(0.0, 1.0);
        let pk = self.peek.v.clamp(0.0, 1.0);
        let hk = if hud.is_some() { self.hud_k.v.clamp(0.0, 1.0) } else { 0.0 };
        let has_time = m.is_some_and(timed);
        let open_h = if has_time { OPEN_H_TIMED } else { OPEN_H } * s;

        // The window: as large as the state needs, never larger.
        let (mid_x, top, bar_h) = self.anchor;
        let size = self.wanted();
        let ear = EAR * s;
        let (bw_, bh_) = match size {
            Size::Closed => (CLOSED_W * s, bar_h as f32),
            Size::Peek => (PEEK_W * s, bar_h as f32),
            Size::Open => (OPEN_W * s, OPEN_H_TIMED * s),
        };
        let (ww, wh) = ((bw_ + ear * 2.0).ceil() as i32, bh_.ceil() as i32);
        if size != self.size || !self.shown || self.surf.as_ref().is_none_or(|f| f.w != ww as u32 || f.h != wh as u32) {
            self.size = size;
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), mid_x - ww / 2, top, ww, wh, SWP_NOACTIVATE);
            }
            match &mut self.surf {
                Some(surf) => surf.resize(&cx.gfx, ww as u32, wh as u32),
                None => self.surf = Surface::new(&cx.gfx, self.hwnd, ww as u32, wh as u32).ok(),
            }
        }

        let art = m.and_then(|m| m.art.as_ref());
        if !art.is_some_and(|a| self.art_src.as_ref().is_some_and(|b| Arc::ptr_eq(a, b))) {
            self.art_src = art.cloned();
            self.art = art.and_then(|a| cx.gfx.create_bitmap(a.side, a.side, &a.pixels));
        }
        self.tick_bars(m.is_some_and(|m| m.playing));

        let Some(surf) = &self.surf else { return };
        let (ww, wh) = (ww as f32, wh as f32);
        let closed_w = lerp(lerp(CLOSED_W, PEEK_W, pk), HUD_W.max(lerp(CLOSED_W, PEEK_W, pk)), hk) * s;
        let w = lerp(closed_w, OPEN_W * s, t).min(ww - ear * 2.0);
        let h = lerp(bar_h as f32, open_h, t).min(wh);
        let radius = lerp(10.0 * s, 24.0 * s, t);
        let x0 = (ww - w) / 2.0;
        // With nothing playing the notch is there only for the note: it fades with it.
        let black = rgba(0.0, 0.0, 0.0, if m.is_some() { 1.0 } else { hk });
        let white = |a: f32| rgba(1.0, 1.0, 1.0, a);
        let tint = art.map_or([1.0; 3], |a| a.tint);
        let accent = |a: f32| rgba(tint[0], tint[1], tint[2], a);

        surf.begin(&cx.gfx);
        // Square at the top (it hangs from the screen edge), round below.
        cx.gfx.fill_rrect(rect(x0, -radius, w, h + radius), radius, black);
        // The ears: the notch flows out of the edge instead of meeting it at a corner.
        cx.gfx.fill_rect(rect(x0 - ear, 0.0, ear, ear), black);
        cx.gfx.punch_circle(x0 - ear, ear, ear);
        cx.gfx.fill_rect(rect(x0 + w, 0.0, ear, ear), black);
        cx.gfx.punch_circle(x0 + w + ear, ear, ear);
        cx.gfx.push_clip(rect(x0, 0.0, w, h));

        if let Some(m) = m {
            // Closed: a small cover on the left, the level bars on the right.
            let closed = (1.0 - t * 2.5).clamp(0.0, 1.0);
            // The song steps aside while a note shows.
            let mf = (1.0 - hk * 2.0).clamp(0.0, 1.0).max(t);
            // Open: fades in over the second half of the way.
            let opened = ((t - 0.45) / 0.55).clamp(0.0, 1.0);
            let bh = bar_h as f32;

            // The cover glides from its small place to its large one.
            let small = (bh - 10.0 * s).max(8.0);
            let side = lerp(small, 60.0 * s, t);
            let (ax, ay) = (x0 + lerp(10.0 * s, 16.0 * s, t), lerp((bh - small) / 2.0, 16.0 * s, t));
            let ar = rect(ax, ay, side, side);
            let round = lerp(4.0 * s, 10.0 * s, t);
            match &self.art {
                Some(bmp) => {
                    cx.gfx.bitmap(bmp, ar, mf);
                    // Round the picture's corners: a black frame whose inner edge is the rounded square.
                    let k = round;
                    cx.gfx.stroke_rrect(rect(ax - k / 2.0, ay - k / 2.0, side + k, side + k), round + k / 2.0, k, black);
                }
                None => {
                    cx.gfx.fill_rrect(ar, round, white(0.14 * mf));
                    cx.gfx.glyph('\u{E8D6}', side * 0.5, ar, white(0.75 * mf));
                }
            }

            // Level bars: right end of the closed notch, top right of the panel.
            let (bw, gap) = (3.0 * s, 2.5 * s);
            let max_h = lerp(small * 0.8, 18.0 * s, t);
            let bx = x0 + w - lerp(12.0 * s, 20.0 * s, t) - (bw + gap) * BARS as f32 + gap;
            let by = lerp(bh / 2.0, 30.0 * s, t);
            for i in 0..BARS {
                let lv = if m.playing { level(i, self.phase) } else { 0.22 };
                let hh = (max_h * lv).max(bw);
                let c = if m.playing { accent(0.95 * mf) } else { white(0.45 * mf) };
                cx.gfx.fill_rrect(rect(bx + i as f32 * (bw + gap), by - hh / 2.0, bw, hh), bw / 2.0, c);
            }

            if closed > 0.0 {
                let tx = ax + small + 8.0 * s;
                let room = bx - 8.0 * s - tx;
                if room > 20.0 * s {
                    // Widened for a new song there is room for the artist too.
                    let both;
                    let text = if pk > 0.5 && !m.artist.is_empty() {
                        both = format!("{} — {}", m.title, m.artist);
                        both.as_str()
                    } else {
                        m.title.as_str()
                    };
                    cx.gfx.text(text, 11.5 * s, 500, rect(tx, 0.0, room, bh), -1, white(0.85 * closed * mf));
                }
            }
            if opened > 0.0 {
                let tx = x0 + 90.0 * s;
                let room = w - 90.0 * s - 20.0 * s - (bw + gap) * BARS as f32 - 14.0 * s;
                cx.gfx.text(&m.title, 14.0 * s, 600, rect(tx, 20.0 * s, room, 22.0 * s), -1, white(0.96 * opened));
                let artist = if m.artist.is_empty() { "Now playing" } else { m.artist.as_str() };
                cx.gfx.text(artist, 12.5 * s, 400, rect(tx, 43.0 * s, room, 20.0 * s), -1, white(0.6 * opened));

                if has_time {
                    let (t0, t1, ty) = track(s);
                    let now = m.now();
                    let done = (now / m.len).clamp(0.0, 1.0);
                    let th = 4.0 * s;
                    cx.gfx.fill_rrect(rect(x0 + t0, ty - th / 2.0, t1 - t0, th), th / 2.0, white(0.2 * opened));
                    cx.gfx.fill_rrect(rect(x0 + t0, ty - th / 2.0, ((t1 - t0) * done).max(th), th), th / 2.0, accent(0.95 * opened));
                    cx.gfx.text(&clock(now), 10.5 * s, 400, rect(x0 + 10.0 * s, ty - 9.0 * s, t0 - 18.0 * s, 18.0 * s), 1, white(0.6 * opened));
                    cx.gfx.text(&format!("-{}", clock(m.len - now)), 10.5 * s, 400, rect(x0 + t1 + 8.0 * s, ty - 9.0 * s, t0 - 18.0 * s, 18.0 * s), -1, white(0.6 * opened));
                }

                let glyphs = ['\u{E892}', if m.playing { '\u{E769}' } else { '\u{E768}' }, '\u{E893}'];
                for (i, b) in buttons(s, has_time).iter().enumerate() {
                    let b = rect(x0 + b.left, b.top, b.right - b.left, b.bottom - b.top);
                    if self.hover == Some(i) {
                        cx.gfx.fill_circle((b.left + b.right) / 2.0, (b.top + b.bottom) / 2.0, 17.0 * s, white(0.16 * opened));
                    }
                    cx.gfx.glyph(glyphs[i], if i == 1 { 18.0 * s } else { 15.0 * s }, b, white(0.95 * opened));
                }
            }
        }

        if let Some(h) = hud {
            // The note fades in once the notch has widened, and out first.
            let a = ((hk - 0.35) / 0.65).clamp(0.0, 1.0) * (1.0 - t * 10.0).clamp(0.0, 1.0);
            if a > 0.0 {
                self.draw_hud(cx, h, x0, w, bar_h as f32, a);
            }
        }
        cx.gfx.pop_clip();
        surf.end(&cx.gfx);

        if !self.shown {
            self.shown = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }
}

impl Notch {
    /// A note across the closed notch: an icon on the left, then a level bar
    /// (volume, brightness) or what the battery is doing and its percent.
    fn draw_hud(&self, cx: &mut Ctx, h: Hud, x0: f32, w: f32, bh: f32, a: f32) {
        let s = cx.s;
        let white = |k: f32| rgba(1.0, 1.0, 1.0, k * a);
        let icon = rect(x0 + 12.0 * s, 0.0, 24.0 * s, bh);
        let right = x0 + w - 14.0 * s;
        let bar = |cx: &mut Ctx, v: f32| {
            let (bx, bw, th) = (x0 + 46.0 * s, w - 46.0 * s - 58.0 * s, 5.0 * s);
            let y = bh / 2.0 - th / 2.0;
            cx.gfx.fill_rrect(rect(bx, y, bw, th), th / 2.0, white(0.22));
            if v > 0.0 {
                cx.gfx.fill_rrect(rect(bx, y, (bw * v.clamp(0.0, 1.0)).max(th), th), th / 2.0, white(0.95));
            }
            let pct = format!("{}", (v.clamp(0.0, 1.0) * 100.0).round() as u32);
            cx.gfx.text(&pct, 11.5 * s, 600, rect(right - 40.0 * s, 0.0, 40.0 * s, bh), 1, white(0.85));
        };
        match h {
            Hud::Volume { level, muted } => {
                cx.gfx.glyph(volume_glyph(level, muted), 14.0 * s, icon, white(0.95));
                bar(cx, if muted { 0.0 } else { level });
            }
            Hud::Brightness(v) => {
                cx.gfx.glyph('\u{E706}', 14.0 * s, icon, white(0.95));
                bar(cx, v);
            }
            Hud::Power { percent, plugged } => {
                let green = rgba(0.20, 0.82, 0.35, a);
                let red = rgba(1.0, 0.27, 0.23, a);
                let c = if plugged { green } else if percent <= 20 { red } else { white(0.95) };
                // A small battery: outline, cap, fill to the level, a bolt while plugged in.
                let (bw, bht) = (22.0 * s, 11.0 * s);
                let (bx, by) = (icon.left, bh / 2.0 - bht / 2.0);
                cx.gfx.stroke_rrect(rect(bx, by, bw, bht), 3.0 * s, 1.2 * s, white(0.55));
                cx.gfx.fill_rrect(rect(bx + bw + 1.0 * s, by + bht * 0.3, 1.8 * s, bht * 0.4), 0.9 * s, white(0.55));
                let inset = 2.0 * s;
                let level = (percent as f32 / 100.0).clamp(0.06, 1.0);
                cx.gfx.fill_rrect(rect(bx + inset, by + inset, (bw - inset * 2.0) * level, bht - inset * 2.0), 1.5 * s, c);
                if plugged {
                    cx.gfx.glyph('\u{E945}', 9.0 * s, rect(bx, by, bw, bht), white(1.0));
                }
                let tx = bx + bw + 12.0 * s;
                cx.gfx.text(power_text(percent, plugged), 12.0 * s, 500, rect(tx, 0.0, right - 48.0 * s - tx, bh), -1, white(0.92));
                cx.gfx.text(&format!("{percent}%"), 12.0 * s, 600, rect(right - 48.0 * s, 0.0, 48.0 * s, bh), 1, c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_reads_like_a_clock() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(187.9), "3:07");
        assert_eq!(clock(3723.0), "1:02:03");
        assert_eq!(clock(-4.0), "0:00");
    }

    #[test]
    fn the_panel_holds_its_controls() {
        for timed in [false, true] {
            let h = if timed { OPEN_H_TIMED } else { OPEN_H };
            for b in buttons(1.0, timed) {
                assert!(b.left >= 0.0 && b.right <= OPEN_W && b.bottom <= h - 8.0);
            }
        }
        let (t0, t1, ty) = track(1.0);
        assert!(t0 > 0.0 && t1 < OPEN_W && ty + 10.0 < buttons(1.0, true)[0].top + 4.0);
    }

    #[test]
    fn notes_say_the_right_thing() {
        assert_eq!(power_text(100, true), "Fully charged");
        assert_eq!(power_text(64, true), "Charging");
        assert_eq!(power_text(64, false), "On battery");
        assert_eq!(power_text(20, false), "Low battery");
        assert_eq!(power_text(9, false), "Battery very low");
        assert_eq!(volume_glyph(0.8, true), '\u{E74F}');
        assert_eq!(volume_glyph(0.0, false), '\u{E992}');
        assert_eq!(volume_glyph(0.5, false), '\u{E994}');
        assert_eq!(volume_glyph(1.0, false), '\u{E995}');
        assert!(Hud::Power { percent: 50, plugged: true }.lasts() > Hud::Brightness(0.5).lasts());
    }

    #[test]
    fn level_bars_stay_in_range() {
        for i in 0..BARS {
            for k in 0..200 {
                let v = level(i, k as f32 * 0.55);
                assert!((0.0..=1.0).contains(&v));
            }
        }
    }
}
