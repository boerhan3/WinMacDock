//! The notch: a black island hanging from the middle of the menu bar that
//! shows what is playing. Resting the pointer on it opens it into a small
//! panel with the cover, the title and the playback buttons.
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

/// Moves the level bars while something plays.
const TIMER_BARS: usize = 41;
/// Opens the notch once the pointer has rested on it.
const TIMER_HOVER: usize = 42;

/// Sizes in logical pixels.
const CLOSED_W: f32 = 176.0;
const OPEN_W: f32 = 348.0;
const OPEN_H: f32 = 136.0;
const BARS: usize = 4;

pub struct Notch {
    hwnd: HWND,
    surf: Option<Surface>,
    shown: bool,
    /// The window has the open panel's size (else the closed notch's).
    big: bool,
    /// 0 closed, 1 open.
    open: Spring,
    want_open: bool,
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

/// The three playback buttons of the open panel, in window pixels.
fn buttons(s: f32) -> [D2D_RECT_F; 3] {
    let (w, size, gap) = (OPEN_W * s, 34.0 * s, 14.0 * s);
    let x0 = (w - size * 3.0 - gap * 2.0) / 2.0;
    std::array::from_fn(|i| rect(x0 + i as f32 * (size + gap), 90.0 * s, size, size))
}

/// Height of level bar `i` (0..1) at `phase`; they move out of step.
fn level(i: usize, phase: f32) -> f32 {
    let p = phase * (1.0 + i as f32 * 0.37) + i as f32 * 1.9;
    0.25 + 0.75 * (0.5 + 0.5 * p.sin()) * (0.6 + 0.4 * (p * 0.43).cos().abs())
}

impl Notch {
    pub fn new(owner: HWND) -> Self {
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP, Some(owner));
        Self {
            hwnd,
            surf: None,
            shown: false,
            big: false,
            open: Spring::new(0.0, 380.0, 30.0),
            want_open: false,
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

    pub fn needs_frame(&self) -> bool {
        // One more frame after closing: it gives the window its small size back.
        self.dirty || self.open.active() || (self.big && !self.want_open)
    }

    fn hide(&mut self) {
        if self.shown {
            self.shown = false;
            self.want_open = false;
            self.hover = None;
            self.open.snap(0.0);
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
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
        if !open {
            self.hover = None;
        }
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, media: &mut Option<MediaInfo>, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        let s = cx.s;
        match msg {
            WM_MOUSEMOVE => {
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                let (x, y) = (lp_x(lp) as f32, lp_y(lp) as f32);
                if !self.want_open {
                    // On the closed notch (which sits in the middle of a window
                    // that may still be large while it closes).
                    let half = CLOSED_W * s / 2.0;
                    let mid = if self.big { OPEN_W * s / 2.0 } else { half };
                    if (x - mid).abs() <= half && y <= self.anchor.2 as f32 {
                        unsafe {
                            SetTimer(Some(hwnd), TIMER_HOVER, 140, None);
                        }
                    }
                } else {
                    let hover = buttons(s).iter().position(|b| x >= b.left && x < b.right && y >= b.top && y < b.bottom);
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
                }
                self.set_open(false);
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
            WM_TIMER if wp.0 == TIMER_BARS => {
                self.phase += 0.55;
                self.dirty = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                if !self.want_open {
                    // A tap (touch has no hover) opens it too.
                    self.set_open(true);
                } else if let Some(i) = self.hover {
                    let cmd = [MediaCmd::Previous, MediaCmd::PlayPause, MediaCmd::Next][i];
                    cx.sys.send(Job::Media2(cmd));
                    if let (MediaCmd::PlayPause, Some(m)) = (cmd, media.as_mut()) {
                        // Show the answer at once; the player confirms shortly.
                        m.playing = !m.playing;
                    }
                    self.dirty = true;
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    pub fn frame(&mut self, cx: &mut Ctx, media: Option<&MediaInfo>, dt: f32) {
        self.dirty = false;
        let Some(m) = media.filter(|_| cx.cfg.menubar.notch && self.bar_shown) else {
            self.hide();
            return;
        };
        let s = cx.s;
        self.open.set(if self.want_open { 1.0 } else { 0.0 });
        if !cx.animate {
            self.open.snap(self.open.target);
        }
        self.open.tick(dt);
        let t = self.open.v.clamp(0.0, 1.0);

        // The window: the panel's size while open or moving, else the notch's.
        let (mid_x, top, bar_h) = self.anchor;
        let big = self.want_open || self.open.active() || t > 0.001;
        let (ww, wh) = if big { ((OPEN_W * s).ceil() as i32, (OPEN_H * s).ceil() as i32) } else { ((CLOSED_W * s).ceil() as i32, bar_h) };
        if big != self.big || !self.shown || self.surf.as_ref().is_none_or(|f| f.w != ww as u32 || f.h != wh as u32) {
            self.big = big;
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), mid_x - ww / 2, top, ww, wh, SWP_NOACTIVATE);
            }
            match &mut self.surf {
                Some(surf) => surf.resize(&cx.gfx, ww as u32, wh as u32),
                None => self.surf = Surface::new(&cx.gfx, self.hwnd, ww as u32, wh as u32).ok(),
            }
        }

        if !m.art.as_ref().is_some_and(|a| self.art_src.as_ref().is_some_and(|b| Arc::ptr_eq(a, b))) {
            self.art_src = m.art.clone();
            self.art = m.art.as_ref().and_then(|a| cx.gfx.create_bitmap(a.side, a.side, &a.pixels));
        }
        self.tick_bars(m.playing);

        let Some(surf) = &self.surf else { return };
        let (ww, wh) = (ww as f32, wh as f32);
        let w = lerp(CLOSED_W * s, OPEN_W * s, t).min(ww);
        let h = lerp(bar_h as f32, OPEN_H * s, t).min(wh);
        let radius = lerp(10.0 * s, 24.0 * s, t);
        let x0 = (ww - w) / 2.0;
        let black = rgba(0.0, 0.0, 0.0, 1.0);
        let white = |a: f32| rgba(1.0, 1.0, 1.0, a);

        surf.begin(&cx.gfx);
        // Square at the top (it hangs from the screen edge), round below.
        cx.gfx.fill_rrect(rect(x0, -radius, w, h + radius), radius, black);
        cx.gfx.push_clip(rect(x0, 0.0, w, h));

        // Closed: a small cover on the left, the level bars on the right.
        let closed = (1.0 - t * 2.5).clamp(0.0, 1.0);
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
                cx.gfx.bitmap(bmp, ar, 1.0);
                // Round the picture's corners: a black frame whose inner edge is the rounded square.
                let k = round;
                cx.gfx.stroke_rrect(rect(ax - k / 2.0, ay - k / 2.0, side + k, side + k), round + k / 2.0, k, black);
            }
            None => {
                cx.gfx.fill_rrect(ar, round, white(0.14));
                cx.gfx.glyph('\u{E8D6}', side * 0.5, ar, white(0.75));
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
            cx.gfx.fill_rrect(rect(bx + i as f32 * (bw + gap), by - hh / 2.0, bw, hh), bw / 2.0, white(if m.playing { 0.9 } else { 0.45 }));
        }

        if closed > 0.0 {
            let tx = ax + small + 8.0 * s;
            let room = bx - 8.0 * s - tx;
            if room > 20.0 * s {
                cx.gfx.text(&m.title, 11.5 * s, 500, rect(tx, 0.0, room, bh), -1, white(0.85 * closed));
            }
        }
        if opened > 0.0 {
            let tx = x0 + 90.0 * s;
            let room = w - 90.0 * s - 20.0 * s - (bw + gap) * BARS as f32 - 14.0 * s;
            cx.gfx.text(&m.title, 14.0 * s, 600, rect(tx, 20.0 * s, room, 22.0 * s), -1, white(0.96 * opened));
            let artist = if m.artist.is_empty() { "Now playing" } else { m.artist.as_str() };
            cx.gfx.text(artist, 12.5 * s, 400, rect(tx, 43.0 * s, room, 20.0 * s), -1, white(0.6 * opened));
            let glyphs = ['\u{E892}', if m.playing { '\u{E769}' } else { '\u{E768}' }, '\u{E893}'];
            for (i, b) in buttons(s).iter().enumerate() {
                let b = rect(x0 + b.left, b.top, b.right - b.left, b.bottom - b.top);
                if self.hover == Some(i) {
                    cx.gfx.fill_circle((b.left + b.right) / 2.0, (b.top + b.bottom) / 2.0, 17.0 * s, white(0.16 * opened));
                }
                cx.gfx.glyph(glyphs[i], if i == 1 { 18.0 * s } else { 15.0 * s }, b, white(0.95 * opened));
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
