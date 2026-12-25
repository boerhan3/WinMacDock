//! The Settings window (styled after macOS System Settings). Every change
//! is saved to config.toml and applied immediately.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Cmd, Ctx};
use crate::config::Section;
use crate::render::gfx::Surface;
use crate::ui::widgets::{Input, Ui, ACCENT};
use crate::win::{aerial, gallery};
use crate::util::{from_wide, rect, rgba};
use crate::win::{autostart, icons};

pub const CLASS: PCWSTR = w!("WinMacDockSettings");
/// A file picked in a dialog; `lParam` is a `Box<(u32, String)>` (purpose, path).
pub const WM_APP_PICKED: u32 = WM_APP + 11;
const PICK_APP: u32 = 1;

const W: f32 = 800.0;
const H: f32 = 540.0;
const SIDEBAR: f32 = 210.0;
const TITLE_H: f32 = 52.0;

const SECTIONS: [(char, &str); 6] = [
    ('\u{E713}', "General"),
    ('\u{E8A9}', "Dock"),
    ('\u{E700}', "Menu Bar"),
    ('\u{E721}', "Spotlight"),
    ('\u{E8A7}', "Window Buttons"),
    ('\u{E771}', "Wallpaper"),
];

const HOTKEYS: [(&str, &str); 4] = [("alt+space", "Alt+Space"), ("ctrl+space", "Ctrl+Space"), ("alt+shift+space", "Alt+Shift+Space"), ("ctrl+alt+space", "Ctrl+Alt+Space")];

/// What the Settings window needs to know about other parts of the app.
pub struct Extra {
    /// (exe, tooltip) of apps currently showing tray icons.
    pub tray_apps: Vec<(String, String)>,
    pub hotkey_ok: bool,
}

pub struct Settings {
    pub hwnd: HWND,
    surf: Option<Surface>,
    inp: Input,
    pub visible: bool,
    section: usize,
    dirty: bool,
    size: (i32, i32),
    scroll: f32,
    content_h: f32,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    names: HashMap<String, String>,
    /// A change made by dragging a slider, applied when the drag ends.
    pending: Option<Section>,
    active: bool,
    gallery: GalleryUi,
}

/// Window procedure of the Settings window: removes the system frame
/// (keeping the shadow, rounded corners and snap) and makes the top strip
/// draggable, then hands everything else to the shared procedure.
pub unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if wp.0 != 0 => LRESULT(0),
        WM_NCHITTEST => {
            let s = GetDpiForWindow(hwnd) as f32 / 96.0;
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let in_buttons = (pt.x as f32) < 80.0 * s && (pt.y as f32) < 40.0 * s;
            if (pt.y as f32) < TITLE_H * s && !in_buttons {
                LRESULT(HTCAPTION as isize)
            } else {
                LRESULT(HTCLIENT as isize)
            }
        }
        _ => app::wndproc(hwnd, msg, wp, lp),
    }
}

impl Settings {
    pub fn new(cx: &Ctx) -> Self {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
                CLASS,
                w!("WinMacDock Settings"),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_THICKFRAME,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(cx.hinst),
                None,
            )
            .expect("settings window")
        };
        unsafe {
            // Mica behind the whole window; we leave the sidebar transparent.
            let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            let backdrop = DWMSBT_MAINWINDOW;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as *const _, 4);
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as *const _, 4);
        }
        Self {
            hwnd,
            surf: None,
            inp: Input::default(),
            visible: false,
            section: 0,
            dirty: false,
            size: (0, 0),
            scroll: 0.0,
            content_h: 0.0,
            icons: HashMap::new(),
            names: HashMap::new(),
            pending: None,
            active: false,
            gallery: GalleryUi::default(),
        }
    }

    pub fn show(&mut self, cx: &mut Ctx) {
        let (w, h) = ((W * cx.s) as i32, (H * cx.s) as i32);
        unsafe {
            let dark = BOOL(cx.dark as i32);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            if !self.visible {
                let _ = SetWindowPos(self.hwnd, None, (cx.sw - w) / 2, (cx.sh - h) / 2, w, h, SWP_NOZORDER | SWP_FRAMECHANGED);
            }
            let _ = ShowWindow(self.hwnd, if IsIconic(self.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(self.hwnd);
        }
        if self.surf.is_none() {
            self.surf = Surface::new(&cx.gfx, self.hwnd, w as u32, h as u32).ok();
            self.size = (w, h);
        }
        self.visible = true;
        self.active = true;
        self.dirty = true;
    }

    pub fn hide(&mut self) {
        self.visible = false;
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        // Free the surface and icons while closed.
        self.surf = None;
        self.icons.clear();
        // The previews too; they are read again from disk next time.
        aerial::forget();
        self.gallery.forget();
    }

    pub fn theme_changed(&mut self, cx: &Ctx) {
        unsafe {
            let dark = BOOL(cx.dark as i32);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        }
        self.dirty = true;
    }

    pub fn refresh(&mut self) {
        self.dirty = self.visible;
    }

    pub fn on_msg(&mut self, cx: &mut Ctx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if hwnd != self.hwnd {
            return None;
        }
        if self.inp.on_msg(hwnd, msg, wp, lp) {
            self.dirty = true;
            return Some(LRESULT(0));
        }
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_ACTIVATE as isize)),
            WM_ACTIVATE => {
                self.active = (wp.0 & 0xFFFF) as u32 != WA_INACTIVE;
                self.dirty = true;
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.hide();
                Some(LRESULT(0))
            }
            WM_SIZE => {
                let (w, h) = ((lp.0 & 0xFFFF) as i32, ((lp.0 >> 16) & 0xFFFF) as i32);
                if w > 0 && h > 0 {
                    if let Some(surf) = &mut self.surf {
                        surf.resize(&cx.gfx, w as u32, h as u32);
                    }
                    self.size = (w, h);
                    self.dirty = true;
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if wp.0 as u16 == windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0 => {
                self.hide();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    /// A file chosen in a dialog came back.
    pub fn picked(&mut self, cx: &mut Ctx, purpose: u32, path: String) {
        match purpose {
            PICK_APP => {
                if !cx.cfg.dock.pinned.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                    cx.cfg.dock.pinned.push(path);
                    cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    /// News from the wallpaper gallery's threads.
    pub fn gallery_event(&mut self, cx: &mut Ctx, ev: gallery::Event) {
        let g = &mut self.gallery;
        match ev {
            gallery::Event::List(Ok(l)) => g.entries = l,
            gallery::Event::List(Err(why)) => g.problem = why,
            gallery::Event::Preview(id, w, h, px) => {
                if let Some(bmp) = cx.gfx.create_bitmap(w, h, &px) {
                    g.previews.insert(id, (bmp, w as f32, h as f32));
                }
            }
            gallery::Event::Applied(id, done) => {
                g.busy = None;
                match done {
                    Ok(()) => {
                        cx.cfg.wallpaper.picture = id;
                        cx.cfg.wallpaper.rotate = false;
                        stop_film(cx);
                    }
                    Err(why) => g.problem = why,
                }
            }
            gallery::Event::Rotating(done) => {
                g.preparing = false;
                match done {
                    Ok(()) => stop_film(cx),
                    Err(why) => {
                        g.problem = why;
                        cx.cfg.wallpaper.rotate = false;
                        cx.cfg.save();
                    }
                }
            }
        }
        self.dirty = self.visible;
    }

    /// News from the animated wallpapers' threads.
    pub fn aerial_event(&mut self, cx: &mut Ctx, ev: aerial::Event) {
        let a = &mut self.gallery.films;
        match ev {
            aerial::Event::List(Ok(l)) => a.list = l,
            aerial::Event::List(Err(why)) => a.problem = why,
            aerial::Event::Preview(id, w, h, px) => {
                if self.visible {
                    if let Some(bmp) = cx.gfx.create_bitmap(w, h, &px) {
                        a.previews.insert(id, (bmp, w as f32, h as f32));
                    }
                }
            }
            aerial::Event::Progress(id, got, total) => {
                if let Some(b) = a.busy.as_mut().filter(|b| b.id == id) {
                    (b.got, b.total) = (got, total);
                }
            }
            aerial::Event::Done(id, done) => {
                a.rescan();
                // A download stopped earlier may end after a newer one began.
                if a.busy.as_ref().is_none_or(|b| b.id != id) {
                    self.dirty = self.visible;
                    return;
                }
                a.busy = None;
                match done {
                    Ok(path) => play_film(cx, &id, path),
                    Err(why) => a.problem = why,
                }
            }
        }
        self.dirty = self.visible;
    }

    pub fn needs_frame(&self) -> bool {
        self.visible && (self.dirty || self.inp.dragging())
    }

    pub fn frame(&mut self, cx: &mut Ctx, extra: &Extra) {
        if !self.visible {
            return;
        }
        self.dirty = false;
        let Some(surf) = self.surf.take() else { return };
        let s = cx.s;
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        surf.begin(&cx.gfx);
        {
            let mut ui = Ui { cx, inp: &mut self.inp, a: 1.0 };
            // Content pane (the sidebar stays see-through to the Mica backdrop).
            let content_bg = if ui.cx.dark { rgba(0.12, 0.12, 0.13, 1.0) } else { rgba(0.97, 0.97, 0.97, 1.0) };
            ui.cx.gfx.fill_rect(rect(SIDEBAR * s, 0.0, w - SIDEBAR * s, h), content_bg);
            let line = ui.ink(0.1);
            ui.cx.gfx.line(SIDEBAR * s, 0.0, SIDEBAR * s, h, 1.0, line);

            // Window buttons: close and minimize.
            let lights = [(1.0, 0.37, 0.34), (1.0, 0.74, 0.18), (0.55, 0.55, 0.57)];
            let hover_lights = ui.hover(rect(0.0, 0.0, 80.0 * s, 40.0 * s));
            for (i, (r, g, b)) in lights.iter().enumerate() {
                let x = 20.0 * s + i as f32 * 20.0 * s;
                let c = if self.active || hover_lights { rgba(*r, *g, *b, if i == 2 { 0.5 } else { 1.0 }) } else { ui.ink(0.2) };
                ui.cx.gfx.fill_circle(x, 20.0 * s, 6.0 * s, c);
                if i < 2 && ui.clicked(rect(x - 9.0 * s, 11.0 * s, 18.0 * s, 18.0 * s)) {
                    if i == 0 {
                        ui.cx.cmds.push(Cmd::CloseSettings);
                    } else {
                        unsafe {
                            let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                        }
                    }
                }
            }

            // Sidebar.
            for (i, (g, name)) in SECTIONS.iter().enumerate() {
                let r = rect(10.0 * s, TITLE_H * s + i as f32 * 32.0 * s, (SIDEBAR - 20.0) * s, 30.0 * s);
                let sel = i == self.section;
                if sel {
                    ui.cx.gfx.fill_rrect(r, 6.0 * s, ACCENT);
                } else if ui.hover(r) {
                    let c = ui.ink(0.07);
                    ui.cx.gfx.fill_rrect(r, 6.0 * s, c);
                }
                let fg = if sel { rgba(1.0, 1.0, 1.0, 1.0) } else { ui.ink(0.88) };
                ui.glyph(*g, 13.0, rect(r.left + 6.0 * s, r.top, 24.0 * s, 30.0 * s), fg);
                ui.text(name, 13.0, if sel { 600 } else { 400 }, rect(r.left + 36.0 * s, r.top, r.right - r.left - 40.0 * s, 30.0 * s), -1, fg);
                if !sel && ui.clicked(r) {
                    self.section = i;
                    self.scroll = 0.0;
                }
            }

            // Section title.
            let x0 = SIDEBAR * s + 28.0 * s;
            let cw = w - x0 - 28.0 * s;
            ui.label(SECTIONS[self.section].1, 20.0, 700, rect(x0, 14.0 * s, cw, 32.0 * s), -1);

            // Scrollable body.
            let body = rect(SIDEBAR * s + 1.0, TITLE_H * s + 4.0 * s, w - SIDEBAR * s - 1.0, h - TITLE_H * s - 4.0 * s);
            let wheel = ui.inp.wheel;
            if wheel != 0.0 && ui.hover(body) {
                self.scroll = (self.scroll - wheel * 60.0 * s).clamp(0.0, (self.content_h - (body.bottom - body.top)).max(0.0));
            }
            ui.cx.gfx.push_clip(body);
            let top = body.top + 8.0 * s - self.scroll;
            let mut f = Form { x: x0, w: cw, y: top };
            let mut pending = None;
            match self.section {
                0 => general(&mut ui, &mut f),
                1 => dock(&mut ui, &mut f, &mut self.icons, &mut self.names, &mut pending),
                2 => menubar(&mut ui, &mut f, extra),
                3 => spotlight(&mut ui, &mut f, extra),
                4 => traffic(&mut ui, &mut f),
                _ => wallpaper(&mut ui, &mut f, &mut self.gallery),
            }
            ui.cx.gfx.pop_clip();
            self.content_h = f.y + self.scroll - body.top + 20.0 * s;
            if pending.is_some() {
                self.pending = pending;
            }
            if !ui.inp.dragging() {
                if let Some(sec) = self.pending.take() {
                    ui.cx.cmds.push(Cmd::ConfigChanged(sec));
                }
            }
            ui.inp.end_frame();
        }
        surf.end(&cx.gfx);
        self.surf = Some(surf);
    }
}

// ------------------------------------------------------------------ layout

/// Running layout cursor for a section's rows.
struct Form {
    x: f32,
    w: f32,
    y: f32,
}

impl Form {
    /// Start a group of `rows` rows of height `row_h`; returns the group's rect.
    fn group(&mut self, ui: &mut Ui, rows: usize, row_h: f32) -> windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
        let s = ui.s();
        let r = rect(self.x, self.y, self.w, rows as f32 * row_h * s);
        let bg = if ui.cx.dark { rgba(1.0, 1.0, 1.0, 0.05) } else { rgba(1.0, 1.0, 1.0, 1.0) };
        ui.cx.gfx.fill_rrect(r, 10.0 * s, bg);
        let edge = ui.ink(0.08);
        ui.cx.gfx.stroke_rrect(r, 10.0 * s, 1.0, edge);
        for i in 1..rows {
            let y = r.top + i as f32 * row_h * s;
            ui.separator(r.left + 14.0 * s, r.right - 14.0 * s, y);
        }
        self.y = r.bottom + 18.0 * s;
        r
    }

    fn caption(&mut self, ui: &mut Ui, text: &str) {
        let s = ui.s();
        ui.dim_label(text, 12.0, rect(self.x + 4.0 * s, self.y, self.w, 22.0 * s), -1);
        self.y += 24.0 * s;
    }

    fn note(&mut self, ui: &mut Ui, text: &str) {
        let s = ui.s();
        ui.dim_label(text, 11.5, rect(self.x + 4.0 * s, self.y - 12.0 * s, self.w - 8.0 * s, 20.0 * s), -1);
        self.y += 12.0 * s;
    }
}

/// Label on the left of row `i` in group `g`; returns the row's vertical centre.
fn row_label(ui: &mut Ui, g: &windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F, i: usize, row_h: f32, label: &str) -> f32 {
    let s = ui.s();
    let top = g.top + i as f32 * row_h * s;
    ui.label(label, 13.0, 400, rect(g.left + 14.0 * s, top, (g.right - g.left) * 0.55, row_h * s), -1);
    top + row_h * s / 2.0
}

fn switch_row(ui: &mut Ui, g: &windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F, i: usize, label: &str, value: &mut bool) -> bool {
    let s = ui.s();
    let cy = row_label(ui, g, i, 44.0, label);
    if ui.switch(g.right - 52.0 * s, cy - 11.0 * s, *value) {
        *value = !*value;
        return true;
    }
    false
}

// ---------------------------------------------------------------- sections

fn general(ui: &mut Ui, f: &mut Form) {
    let s = ui.s();
    let g = f.group(ui, 2, 44.0);
    let mut on = autostart::enabled();
    if switch_row(ui, &g, 0, "Start WinMacDock when you sign in", &mut on) {
        autostart::set(on);
    }
    let mut fast = autostart::fast_startup();
    if switch_row(ui, &g, 1, "Skip Windows' startup delay after sign-in", &mut fast) {
        autostart::set_fast_startup(fast);
    }
    f.note(ui, "Without the delay, all your startup apps (WinMacDock included) launch right away.");

    f.caption(ui, "Files");
    let g = f.group(ui, 1, 44.0);
    let mut own = ui.cx.cfg.finder.enabled;
    if switch_row(ui, &g, 0, "Use WinMacDock's file manager", &mut own) {
        ui.cx.cfg.finder.enabled = own;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    f.note(ui, "Folders opened from the Dock, Spotlight and Launchpad open in Finder, a light file manager");
    f.note(ui, "built into WinMacDock. Off: they open in Windows' File Explorer. Windows itself is not changed.");

    f.caption(ui, "Appearance");
    let g = f.group(ui, 2, 44.0);
    row_label(ui, &g, 0, 44.0, "Light or dark");
    ui.dim_label("Follows Windows", 12.5, rect(g.left, g.top, g.right - g.left - 14.0 * s, 44.0 * s), 1);
    row_label(ui, &g, 1, 44.0, "Animations");
    ui.dim_label("Follow Windows “Animation effects”", 12.5, rect(g.left, g.top + 44.0 * s, g.right - g.left - 14.0 * s, 44.0 * s), 1);

    f.caption(ui, "Touchscreen");
    let g = f.group(ui, 1, 44.0);
    let cy = row_label(ui, &g, 0, 44.0, "Touch controls");
    let cur = match ui.cx.cfg.touch.mode.as_str() {
        "on" => 1,
        "off" => 2,
        _ => 0,
    };
    if let Some(i) = ui.segmented(rect(g.right - 284.0 * s, cy - 14.0 * s, 270.0 * s, 28.0 * s), &["Automatic", "Always", "Off"], cur) {
        ui.cx.cfg.touch.mode = ["auto", "on", "off"][i].into();
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Touch));
    }
    f.note(ui, "Adds a Dock handle at the bottom edge, larger window buttons, and search and keyboard");
    f.note(ui, "buttons in the menu bar. Automatic shows them while you use a finger or pen.");

    f.caption(ui, "Advanced");
    let g = f.group(ui, 2, 44.0);
    row_label(ui, &g, 0, 44.0, "Configuration file");
    if ui.button(rect(g.right - 124.0 * s, g.top + 8.0 * s, 110.0 * s, 28.0 * s), "Open File", false) {
        ui.cx.cmds.push(Cmd::OpenConfig);
    }
    row_label(ui, &g, 1, 44.0, "Restore all settings to their defaults");
    if ui.button(rect(g.right - 124.0 * s, g.top + 52.0 * s, 110.0 * s, 28.0 * s), "Reset", false) {
        let keep = ui.cx.cfg.dock.pinned.clone();
        ui.cx.cfg = crate::config::Config::default();
        ui.cx.cfg.dock.pinned = keep;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::All));
    }

    let r = rect(f.x, f.y, 160.0 * s, 30.0 * s);
    if ui.button(r, "Quit WinMacDock", false) {
        ui.cx.cmds.push(Cmd::QuitSelf);
    }
    ui.dim_label(concat!("Version ", env!("CARGO_PKG_VERSION")), 12.0, rect(f.x + 176.0 * s, f.y, 200.0 * s, 30.0 * s), -1);
    f.y += 40.0 * s;
}

fn dock(ui: &mut Ui, f: &mut Form, icons_cache: &mut HashMap<String, Option<ID2D1Bitmap>>, names: &mut HashMap<String, String>, pending: &mut Option<Section>) {
    let s = ui.s();
    let g = f.group(ui, 6, 48.0);
    let cy = row_label(ui, &g, 0, 48.0, "Size");
    let sr = rect(g.right - 234.0 * s, cy - 10.0 * s, 220.0 * s, 20.0 * s);
    let size_t = (ui.cx.cfg.dock.icon_size - 32.0) / 48.0;
    if let Some(v) = ui.slider(10, sr, size_t, None) {
        ui.cx.cfg.dock.icon_size = (32.0 + v * 48.0).round();
        *pending = Some(Section::Dock);
    }
    let cy = row_label(ui, &g, 1, 48.0, "Magnification");
    let sr = rect(g.right - 234.0 * s, cy - 10.0 * s, 220.0 * s, 20.0 * s);
    let mag_t = (ui.cx.cfg.dock.magnification - 1.0) / 1.5;
    if let Some(v) = ui.slider(11, sr, mag_t, None) {
        ui.cx.cfg.dock.magnification = ((1.0 + v * 1.5) * 20.0).round() / 20.0;
        *pending = Some(Section::Dock);
    }
    let cy = row_label(ui, &g, 2, 48.0, "Position on screen");
    const SIDES: [&str; 3] = ["left", "bottom", "right"];
    let cur = SIDES.iter().position(|p| p.eq_ignore_ascii_case(&ui.cx.cfg.dock.position)).unwrap_or(1);
    if let Some(i) = ui.segmented(rect(g.right - 254.0 * s, cy - 14.0 * s, 240.0 * s, 28.0 * s), &["Left", "Bottom", "Right"], cur) {
        ui.cx.cfg.dock.position = SIDES[i].into();
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let cy = row_label(ui, &g, 3, 48.0, "Automatically hide and show the Dock");
    let mut hide = ui.cx.cfg.dock.autohide;
    if ui.switch(g.right - 52.0 * s, cy - 11.0 * s, hide) {
        hide = !hide;
        ui.cx.cfg.dock.autohide = hide;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let cy = row_label(ui, &g, 4, 48.0, "Only hide when a window is in the way");
    let smart = ui.cx.cfg.dock.smart_hide;
    if ui.switch(g.right - 52.0 * s, cy - 11.0 * s, smart && hide) && hide {
        ui.cx.cfg.dock.smart_hide = !smart;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let cy = row_label(ui, &g, 5, 48.0, "Show the Dock on every display");
    let all = ui.cx.cfg.dock.all_displays;
    if ui.switch(g.right - 52.0 * s, cy - 11.0 * s, all) {
        ui.cx.cfg.dock.all_displays = !all;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    f.note(ui, "With it off there is one Dock, which moves to the display you push the pointer against.");
    f.y += 14.0 * s;

    let g = f.group(ui, 1, 44.0);
    let mut v = ui.cx.cfg.dock.downloads;
    if switch_row(ui, &g, 0, "Show Downloads next to the Recycle Bin", &mut v) {
        ui.cx.cfg.dock.downloads = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let g = f.group(ui, 1, 44.0);
    let mut v = ui.cx.cfg.dock.minimized;
    if switch_row(ui, &g, 0, "Show minimized windows in the Dock", &mut v) {
        ui.cx.cfg.dock.minimized = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let on = ui.cx.cfg.dock.clock_weather;
    let g = f.group(ui, if on { 2 } else { 1 }, 44.0);
    let mut v = on;
    if switch_row(ui, &g, 0, "Clock and weather in the Dock", &mut v) {
        ui.cx.cfg.dock.clock_weather = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    if on {
        let cy = row_label(ui, &g, 1, 44.0, "Temperature");
        let cur = ui.cx.cfg.dock.fahrenheit as usize;
        if let Some(i) = ui.segmented(rect(g.right - 134.0 * s, cy - 14.0 * s, 120.0 * s, 28.0 * s), &["°C", "°F"], cur) {
            ui.cx.cfg.dock.fahrenheit = i == 1;
            ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
        }
    }
    f.note(ui, "The weather comes from open-meteo.com, which is sent your position rounded to about 10 km.");
    f.y += 14.0 * s;
    let g = f.group(ui, 2, 44.0);
    let mut v = ui.cx.cfg.dock.mascot;
    if switch_row(ui, &g, 0, "Cat on the Dock", &mut v) {
        ui.cx.cfg.dock.mascot = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let mut v = ui.cx.cfg.dock.music_bars;
    if switch_row(ui, &g, 1, "Bars that move with the music", &mut v) {
        ui.cx.cfg.dock.music_bars = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    f.note(ui, "Drop files on an app in the Dock to open them there, or on the Recycle Bin to delete them.");

    f.caption(ui, "Apps in the Dock");
    let pinned = ui.cx.cfg.dock.pinned.clone();
    let rows = pinned.len().max(1);
    let g = f.group(ui, rows, 44.0);
    if pinned.is_empty() {
        ui.dim_label("No apps kept in the Dock", 12.5, rect(g.left + 14.0 * s, g.top, g.right - g.left, 44.0 * s), -1);
    }
    let mut change: Option<(usize, i32)> = None; // (index, -1 up / +1 down / 0 remove)
    for (i, p) in pinned.iter().enumerate() {
        let top = g.top + i as f32 * 44.0 * s;
        let icon = icons_cache.entry(p.clone()).or_insert_with(|| icons::load(&ui.cx.gfx, p, (28.0 * s) as i32));
        if let Some(bmp) = icon {
            ui.cx.gfx.bitmap(bmp, rect(g.left + 14.0 * s, top + 8.0 * s, 28.0 * s, 28.0 * s), 1.0);
        }
        let name = names.entry(p.clone()).or_insert_with(|| icons::display_name(p)).clone();
        ui.label(&name, 13.0, 400, rect(g.left + 52.0 * s, top, g.right - g.left - 170.0 * s, 44.0 * s), -1);
        let buttons = [('\u{E70E}', -1), ('\u{E70D}', 1), ('\u{E711}', 0)];
        for (k, (glyph, d)) in buttons.iter().enumerate() {
            let br = rect(g.right - 108.0 * s + k as f32 * 32.0 * s, top + 8.0 * s, 28.0 * s, 28.0 * s);
            let enabled = !((*d == -1 && i == 0) || (*d == 1 && i + 1 == pinned.len()));
            if enabled && ui.hover(br) {
                let c = ui.ink(0.1);
                ui.cx.gfx.fill_rrect(br, 6.0 * s, c);
            }
            let c = ui.ink(if enabled { 0.75 } else { 0.2 });
            ui.glyph(*glyph, 11.0, br, c);
            if enabled && ui.clicked(br) {
                change = Some((i, *d));
            }
        }
    }
    if let Some((i, d)) = change {
        let list = &mut ui.cx.cfg.dock.pinned;
        match d {
            0 => {
                list.remove(i);
            }
            -1 => list.swap(i, i - 1),
            _ => list.swap(i, i + 1),
        }
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Dock));
    }
    let r = rect(f.x, f.y - 6.0 * s, 120.0 * s, 30.0 * s);
    if ui.button(r, "Add App…", false) {
        pick_file(ui.cx.main, PICK_APP);
    }
    ui.dim_label("Tip: right-click an app in Launchpad or the Dock to add it.", 12.0, rect(f.x + 134.0 * s, f.y - 6.0 * s, f.w - 134.0 * s, 30.0 * s), -1);
    f.y += 40.0 * s;
}

fn menubar(ui: &mut Ui, f: &mut Form, extra: &Extra) {
    let s = ui.s();
    let g = f.group(ui, 10, 44.0);
    let mut v = ui.cx.cfg.menubar.enabled;
    if switch_row(ui, &g, 0, "Show the menu bar", &mut v) {
        ui.cx.cfg.menubar.enabled = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.clock_24h;
    if switch_row(ui, &g, 1, "Use a 24-hour clock", &mut v) {
        ui.cx.cfg.menubar.clock_24h = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.tray_icons;
    if switch_row(ui, &g, 2, "Show icons of other apps (system tray)", &mut v) {
        ui.cx.cfg.menubar.tray_icons = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.battery_percent;
    if switch_row(ui, &g, 3, "Show battery percentage", &mut v) {
        ui.cx.cfg.menubar.battery_percent = v;
        // Only a redraw is needed.
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::TrayFilter));
    }
    let mut v = ui.cx.cfg.menubar.system_monitor;
    if switch_row(ui, &g, 4, "Show CPU, memory and network speed", &mut v) {
        ui.cx.cfg.menubar.system_monitor = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.privacy_dots;
    if switch_row(ui, &g, 5, "Show when the microphone or camera is in use", &mut v) {
        ui.cx.cfg.menubar.privacy_dots = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.input_language;
    if switch_row(ui, &g, 6, "Show the keyboard language", &mut v) {
        ui.cx.cfg.menubar.input_language = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.notch;
    if switch_row(ui, &g, 7, "Show what is playing in a notch", &mut v) {
        ui.cx.cfg.menubar.notch = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.notch_hud;
    if switch_row(ui, &g, 8, "Show volume, brightness and battery in the notch", &mut v) {
        ui.cx.cfg.menubar.notch_hud = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }
    let mut v = ui.cx.cfg.menubar.notch_shelf;
    if switch_row(ui, &g, 9, "Keep a shelf of files in the notch", &mut v) {
        ui.cx.cfg.menubar.notch_shelf = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::MenuBar));
    }

    if ui.cx.cfg.menubar.tray_icons {
        f.caption(ui, "Show in the menu bar");
        let mut apps: Vec<(String, String)> = Vec::new();
        for (exe, tip) in &extra.tray_apps {
            if !exe.is_empty() && !apps.iter().any(|(e, _)| e == exe) {
                apps.push((exe.clone(), tip.clone()));
            }
        }
        if apps.is_empty() {
            let g = f.group(ui, 1, 44.0);
            ui.dim_label("No apps are showing tray icons right now.", 12.5, rect(g.left + 14.0 * s, g.top, g.right - g.left, 44.0 * s), -1);
            return;
        }
        let g = f.group(ui, apps.len(), 44.0);
        for (i, (exe, tip)) in apps.iter().enumerate() {
            let label = if tip.is_empty() { exe.clone() } else { format!("{} — {}", tip.lines().next().unwrap_or(""), exe) };
            let mut shown = !ui.cx.cfg.menubar.tray_hidden.iter().any(|x| x.eq_ignore_ascii_case(exe));
            if switch_row(ui, &g, i, &label, &mut shown) {
                let hidden = &mut ui.cx.cfg.menubar.tray_hidden;
                hidden.retain(|x| !x.eq_ignore_ascii_case(exe));
                if !shown {
                    hidden.push(exe.clone());
                }
                ui.cx.cmds.push(Cmd::ConfigChanged(Section::TrayFilter));
            }
        }
    }
}

fn spotlight(ui: &mut Ui, f: &mut Form, extra: &Extra) {
    let s = ui.s();
    let g = f.group(ui, 2, 52.0);
    let cy = row_label(ui, &g, 0, 52.0, "Search apps with a keyboard shortcut");
    let mut on = ui.cx.cfg.spotlight.enabled;
    if ui.switch(g.right - 52.0 * s, cy - 11.0 * s, on) {
        on = !on;
        ui.cx.cfg.spotlight.enabled = on;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Spotlight));
    }
    let cy = row_label(ui, &g, 1, 52.0, "Shortcut");
    let current = HOTKEYS.iter().position(|(k, _)| k.eq_ignore_ascii_case(&ui.cx.cfg.spotlight.hotkey)).unwrap_or(0);
    let labels: Vec<&str> = HOTKEYS.iter().map(|(_, l)| *l).collect();
    let seg = rect(g.left + 110.0 * s, cy - 14.0 * s, g.right - g.left - 124.0 * s, 28.0 * s);
    if let Some(i) = ui.segmented(seg, &labels, current) {
        ui.cx.cfg.spotlight.hotkey = HOTKEYS[i].0.into();
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Spotlight));
    }
    if ui.cx.cfg.spotlight.enabled {
        let (msg, color) = if extra.hotkey_ok {
            ("The shortcut is active.".to_string(), rgba(0.2, 0.7, 0.35, 1.0))
        } else {
            ("This shortcut is already used by another app. Pick another one.".to_string(), rgba(1.0, 0.35, 0.3, 1.0))
        };
        ui.text(&msg, 12.0, 400, rect(f.x + 4.0 * s, f.y - 12.0 * s, f.w, 20.0 * s), -1, color);
        f.y += 16.0 * s;
    }
    if ui.button(rect(f.x, f.y, 140.0 * s, 30.0 * s), "Open Spotlight", false) {
        ui.cx.cmds.push(Cmd::Spotlight);
    }
    f.y += 40.0 * s;
}

fn traffic(ui: &mut Ui, f: &mut Form) {
    let g = f.group(ui, 1, 44.0);
    let mut v = ui.cx.cfg.traffic_lights.enabled;
    if switch_row(ui, &g, 0, "Replace the window buttons with Mac-style buttons", &mut v) {
        ui.cx.cfg.traffic_lights.enabled = v;
        ui.cx.cmds.push(Cmd::ConfigChanged(Section::Traffic));
    }
    f.note(ui, "Red closes, yellow minimizes into the Dock, green zooms. Some apps that");
    f.note(ui, "don't report their buttons to Windows keep their own.");
}

/// What the Wallpaper page knows about the gallery.
#[derive(Default)]
pub struct GalleryUi {
    /// The list has been asked for.
    asked: bool,
    entries: Vec<gallery::Entry>,
    /// Previews by picture id, with their size.
    previews: HashMap<u32, (ID2D1Bitmap, f32, f32)>,
    /// The picture being fetched to become the wallpaper.
    busy: Option<u32>,
    /// All pictures are being fetched for the rotation.
    preparing: bool,
    /// What went wrong last.
    problem: String,
    /// Pictures (0) or Animated (1); not chosen yet: whichever is in use.
    tab: Option<usize>,
    films: AerialUi,
}

impl GalleryUi {
    /// Let go of the previews (Settings is closed); they are asked for again.
    fn forget(&mut self) {
        self.asked = false;
        self.previews.clear();
        self.films.asked = false;
        self.films.previews.clear();
        self.tab = None;
    }
}

/// A film on its way to this PC.
struct Download {
    id: String,
    got: u64,
    total: u64,
    stop: Arc<AtomicBool>,
}

/// What the Wallpaper page knows about the animated wallpapers.
#[derive(Default)]
struct AerialUi {
    asked: bool,
    list: Vec<aerial::Film>,
    /// Previews by film id, with their size.
    previews: HashMap<String, (ID2D1Bitmap, f32, f32)>,
    /// The films on disk, and the bytes they take.
    have: Vec<String>,
    bytes: u64,
    /// Which of `aerial::CATEGORIES` is shown.
    category: usize,
    busy: Option<Download>,
    problem: String,
}

impl AerialUi {
    fn rescan(&mut self) {
        (self.have, self.bytes) = aerial::downloaded();
    }
}

/// Play this film (it is on disk) as the wallpaper.
fn play_film(cx: &mut Ctx, id: &str, path: String) {
    let w = &mut cx.cfg.wallpaper;
    w.video = path;
    w.aerial = id.to_string();
    w.mode = "video".into();
    cx.cfg.save();
    cx.cmds.push(Cmd::ConfigChanged(Section::Wallpaper));
}

/// A picture is the wallpaper now: a film playing over it would hide it.
fn stop_film(cx: &mut Ctx) {
    if cx.cfg.wallpaper.mode != "off" {
        cx.cfg.wallpaper.mode = "off".into();
        cx.cmds.push(Cmd::ConfigChanged(Section::Wallpaper));
    }
    cx.cfg.save();
}

type Preview = (ID2D1Bitmap, f32, f32);

/// One picture of a grid: the preview cropped to `r` with round corners, a
/// ring when chosen, and its name below. True when it was clicked.
fn tile(ui: &mut Ui, r: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F, preview: Option<&Preview>, opacity: f32, selected: bool, name: &str) -> bool {
    let s = ui.s();
    let (tw, th) = (r.right - r.left, r.bottom - r.top);
    match preview {
        Some((bmp, bw, bh)) => {
            // Crop to the tile's shape, like the wallpaper itself fills the screen.
            let (ba, ta) = (bw / bh, tw / th);
            let src = if ba > ta {
                let keep = bh * ta;
                rect((bw - keep) / 2.0, 0.0, keep, *bh)
            } else {
                let keep = bw / ta;
                rect(0.0, (bh - keep) / 2.0, *bw, keep)
            };
            ui.cx.gfx.bitmap_part(bmp, r, src, opacity);
        }
        None => {
            let c = ui.ink(0.07);
            ui.cx.gfx.fill_rect(r, c);
        }
    }
    // The page's colour over the corners rounds the picture.
    let bg = if ui.cx.dark { rgba(0.12, 0.12, 0.13, 1.0) } else { rgba(0.97, 0.97, 0.97, 1.0) };
    let k = 8.0 * s;
    ui.cx.gfx.stroke_rrect(rect(r.left - k / 2.0, r.top - k / 2.0, tw + k, th + k), 8.0 * s + k / 2.0, k, bg);
    if selected {
        ui.cx.gfx.stroke_rrect(r, 8.0 * s, 3.0 * s, ACCENT);
    } else if ui.hover(r) {
        let c = ui.ink(0.35);
        ui.cx.gfx.stroke_rrect(r, 8.0 * s, 1.5 * s, c);
    }
    ui.label(name, 12.5, if selected { 600 } else { 400 }, rect(r.left, r.bottom + 4.0 * s, tw, 22.0 * s), 0);
    ui.clicked(r)
}

const ROTATE_MINUTES: [u32; 5] = [1, 5, 15, 30, 60];

fn wallpaper(ui: &mut Ui, f: &mut Form, g: &mut GalleryUi) {
    let s = ui.s();
    let tab = *g.tab.get_or_insert((ui.cx.cfg.wallpaper.mode == "video") as usize);
    if let Some(i) = ui.segmented(rect(f.x, f.y, 260.0 * s, 28.0 * s), &["Pictures", "Animated"], tab) {
        g.tab = Some(i);
    }
    f.y += 44.0 * s;
    if tab == 0 {
        pictures(ui, f, g);
    } else {
        animated(ui, f, &mut g.films);
    }
}

fn animated(ui: &mut Ui, f: &mut Form, a: &mut AerialUi) {
    let s = ui.s();
    if !a.asked {
        a.asked = true;
        a.problem.clear();
        a.rescan();
        aerial::load(ui.cx.main);
    }
    let playing = ui.cx.cfg.wallpaper.mode == "video";

    let grp = f.group(ui, 2, 44.0);
    let mut on = playing;
    if switch_row(ui, &grp, 0, "Play a film as the wallpaper", &mut on) {
        a.problem.clear();
        if !on {
            stop_film(ui.cx);
        } else if std::path::Path::new(&ui.cx.cfg.wallpaper.video).is_file() {
            let (id, path) = (ui.cx.cfg.wallpaper.aerial.clone(), ui.cx.cfg.wallpaper.video.clone());
            play_film(ui.cx, &id, path);
        } else {
            a.problem = "Choose a film below first.".into();
        }
    }
    let mut v = ui.cx.cfg.wallpaper.pause_on_battery;
    if switch_row(ui, &grp, 1, "Pause on battery power", &mut v) {
        ui.cx.cfg.wallpaper.pause_on_battery = v;
        ui.cx.cfg.save();
    }

    if let Some(b) = &a.busy {
        let name = a.list.iter().find(|x| x.id == b.id).map(|x| x.name.as_str()).unwrap_or("the film");
        let text = if b.stop.load(Ordering::Relaxed) {
            "Stopping…".to_string()
        } else if b.total == 0 {
            format!("Downloading {name}…")
        } else {
            format!("Downloading {name}: {} of {} MB", b.got >> 20, b.total >> 20)
        };
        ui.dim_label(&text, 11.5, rect(f.x + 4.0 * s, f.y - 12.0 * s, f.w - 100.0 * s, 20.0 * s), -1);
        if ui.button(rect(f.x + f.w - 76.0 * s, f.y - 14.0 * s, 76.0 * s, 24.0 * s), "Stop", false) {
            b.stop.store(true, Ordering::Relaxed);
        }
        f.y += 16.0 * s;
        let track = rect(f.x + 4.0 * s, f.y, f.w - 8.0 * s, 4.0 * s);
        let c = ui.ink(0.1);
        ui.cx.gfx.fill_rrect(track, 2.0 * s, c);
        if b.total > 0 {
            let done = (b.got as f32 / b.total as f32).clamp(0.0, 1.0);
            ui.cx.gfx.fill_rrect(rect(track.left, track.top, (f.w - 8.0 * s) * done, 4.0 * s), 2.0 * s, ACCENT);
        }
        f.y += 20.0 * s;
    } else {
        let status = if !a.problem.is_empty() {
            a.problem.as_str()
        } else if playing {
            "The film plays behind the desktop icons, and rests while a window covers them."
        } else {
            "Click a film to download it (about 50 MB to 1 GB, once) and play it as the wallpaper."
        };
        f.note(ui, status);
        if !a.problem.is_empty() && a.list.is_empty() {
            if ui.button(rect(f.x, f.y, 110.0 * s, 28.0 * s), "Try Again", false) {
                a.asked = false;
            }
            f.y += 40.0 * s;
        }
        f.y += 8.0 * s;
    }

    if let Some(i) = ui.segmented(rect(f.x, f.y, f.w, 28.0 * s), &aerial::CATEGORIES, a.category) {
        a.category = i;
    }
    f.y += 46.0 * s;
    let tw = (f.w - 2.0 * 14.0 * s) / 3.0;
    let th = (tw * 0.5625).round();
    let mut n = 0;
    for film in a.list.iter().filter(|x| x.category == a.category) {
        if n > 0 && n % 3 == 0 {
            f.y += th + 36.0 * s;
        }
        let r = rect(f.x + (n % 3) as f32 * (tw + 14.0 * s), f.y, tw, th);
        n += 1;
        let here = a.have.contains(&film.id);
        let coming = a.busy.as_ref().filter(|b| b.id == film.id).map(|b| if b.total > 0 { b.got as f32 / b.total as f32 } else { 0.0 });
        let selected = playing && ui.cx.cfg.wallpaper.aerial == film.id;
        let clicked = tile(ui, r, a.previews.get(&film.id), if coming.is_some() { 0.5 } else { 1.0 }, selected, &film.name);
        if let Some(done) = coming {
            let track = rect(r.left + 10.0 * s, r.bottom - 14.0 * s, tw - 20.0 * s, 4.0 * s);
            ui.cx.gfx.fill_rrect(track, 2.0 * s, rgba(0.0, 0.0, 0.0, 0.45));
            ui.cx.gfx.fill_rrect(rect(track.left, track.top, (tw - 20.0 * s) * done.clamp(0.0, 1.0), 4.0 * s), 2.0 * s, rgba(1.0, 1.0, 1.0, 0.95));
        } else if !here {
            // Not on this PC yet: a click downloads it.
            let dot = rect(r.right - 28.0 * s, r.top + 8.0 * s, 20.0 * s, 20.0 * s);
            ui.cx.gfx.fill_rrect(dot, 10.0 * s, rgba(0.0, 0.0, 0.0, 0.45));
            ui.glyph('\u{E896}', 10.0, dot, rgba(1.0, 1.0, 1.0, 0.95));
        }
        if clicked && a.busy.is_none() {
            a.problem.clear();
            if here {
                play_film(ui.cx, &film.id, aerial::file(&film.id).to_string_lossy().into_owned());
            } else {
                let stop = Arc::new(AtomicBool::new(false));
                a.busy = Some(Download { id: film.id.clone(), got: 0, total: 0, stop: stop.clone() });
                aerial::download(ui.cx.main, film.clone(), stop);
            }
        }
    }
    if a.list.is_empty() && a.problem.is_empty() {
        ui.dim_label("Loading the films…", 13.0, rect(f.x, f.y, f.w, 40.0 * s), 0);
        f.y += 40.0 * s;
    } else if n > 0 {
        f.y += th + 36.0 * s;
    }
    f.y += 14.0 * s;
    if a.bytes > 0 {
        let films = if a.have.len() == 1 { "1 film".to_string() } else { format!("{} films", a.have.len()) };
        f.note(ui, &format!("{films} on this PC, {} MB. Removing keeps the film you chose last.", a.bytes >> 20));
        f.y += 2.0 * s;
        if ui.button(rect(f.x, f.y, 200.0 * s, 28.0 * s), "Remove Downloaded Films", false) && a.busy.is_none() {
            // The chosen film stays, also while it is switched off.
            let chosen = ui.cx.cfg.wallpaper.aerial.clone();
            aerial::remove_films((!chosen.is_empty()).then_some(chosen.as_str()));
            a.rescan();
        }
        f.y += 46.0 * s;
    }
    f.note(ui, "The films are Apple's aerial screen savers and belong to Apple. They are downloaded");
    f.note(ui, "from Apple's own server to this PC only, when you choose them.");
}

fn pictures(ui: &mut Ui, f: &mut Form, g: &mut GalleryUi) {
    let s = ui.s();
    if !g.asked {
        g.asked = true;
        g.problem.clear();
        gallery::load(ui.cx.main);
    }

    let grp = f.group(ui, 2, 48.0);
    let mut on = ui.cx.cfg.wallpaper.rotate;
    let cy = row_label(ui, &grp, 0, 48.0, "Change wallpaper automatically");
    if ui.switch(grp.right - 52.0 * s, cy - 11.0 * s, on) && !g.preparing && !g.entries.is_empty() {
        on = !on;
        ui.cx.cfg.wallpaper.rotate = on;
        ui.cx.cfg.save();
        g.problem.clear();
        if on {
            g.preparing = true;
            gallery::rotate(ui.cx.main, g.entries.clone(), ui.cx.cfg.wallpaper.rotate_minutes);
        } else {
            // Back to one picture: the one chosen last, or the first.
            let id = ui.cx.cfg.wallpaper.picture;
            if let Some(e) = g.entries.iter().find(|e| e.id == id).or(g.entries.first()) {
                g.busy = Some(e.id);
                gallery::apply(ui.cx.main, e.clone());
            }
        }
    }
    let cy = row_label(ui, &grp, 1, 48.0, "Change every");
    let cur = ROTATE_MINUTES.iter().position(|m| *m >= ui.cx.cfg.wallpaper.rotate_minutes).unwrap_or(ROTATE_MINUTES.len() - 1);
    if let Some(i) = ui.segmented(rect(grp.right - 344.0 * s, cy - 14.0 * s, 330.0 * s, 28.0 * s), &["1 min", "5 min", "15 min", "30 min", "1 hour"], cur) {
        ui.cx.cfg.wallpaper.rotate_minutes = ROTATE_MINUTES[i];
        ui.cx.cfg.save();
        if on && !g.preparing && !g.entries.is_empty() {
            g.preparing = true;
            gallery::rotate(ui.cx.main, g.entries.clone(), ROTATE_MINUTES[i]);
        }
    }
    let status = if !g.problem.is_empty() {
        g.problem.clone()
    } else if g.preparing {
        "Downloading the gallery (about 19 MB, once)…".to_string()
    } else if g.busy.is_some() {
        "Downloading the wallpaper…".to_string()
    } else if on {
        "Windows changes the wallpaper by itself, also while WinMacDock is closed.".to_string()
    } else {
        "Click a picture to make it the wallpaper. It is downloaded once and kept.".to_string()
    };
    f.note(ui, &status);
    if !g.problem.is_empty() && g.entries.is_empty() {
        if ui.button(rect(f.x, f.y, 110.0 * s, 28.0 * s), "Try Again", false) {
            g.asked = false;
        }
        f.y += 40.0 * s;
    }

    f.y += 6.0 * s;
    f.caption(ui, "Wallpapers");
    // Room for the frame that rounds the pictures' corners.
    f.y += 8.0 * s;
    let tw = (f.w - 2.0 * 14.0 * s) / 3.0;
    let th = (tw * 0.5625).round();
    let chosen = if on || ui.cx.cfg.wallpaper.mode == "video" { 0 } else { ui.cx.cfg.wallpaper.picture };
    for (n, e) in g.entries.iter().enumerate() {
        if n > 0 && n % 3 == 0 {
            f.y += th + 36.0 * s;
        }
        let r = rect(f.x + (n % 3) as f32 * (tw + 14.0 * s), f.y, tw, th);
        let clicked = tile(ui, r, g.previews.get(&e.id), if g.busy == Some(e.id) { 0.5 } else { 1.0 }, chosen == e.id, &gallery::name(e.id));
        if clicked && g.busy.is_none() && !g.preparing {
            g.busy = Some(e.id);
            g.problem.clear();
            gallery::apply(ui.cx.main, e.clone());
        }
    }
    if g.entries.is_empty() && g.problem.is_empty() {
        ui.dim_label("Loading the gallery…", 13.0, rect(f.x, f.y, f.w, 40.0 * s), 0);
        f.y += 40.0 * s;
    } else if !g.entries.is_empty() {
        f.y += th + 36.0 * s;
    }
    f.y += 14.0 * s;
    f.note(ui, "The pictures belong to their authors. They come from the Muelle project's public");
    f.note(ui, "gallery on GitHub and are downloaded to this PC only when you choose them.");
}

// ----------------------------------------------------------------- dialogs

/// Show a file-open dialog on its own thread so the Dock keeps animating.
fn pick_file(main: HWND, purpose: u32) {
    let main = main.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let result = (|| -> windows::core::Result<String> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let (title, filters): (PCWSTR, Vec<(PCWSTR, PCWSTR)>) = (w!("Choose an app to keep in the Dock"), vec![(w!("Apps and shortcuts"), w!("*.exe;*.lnk"))]);
            if !filters.is_empty() {
                let specs: Vec<COMDLG_FILTERSPEC> = filters.iter().map(|(n, p)| COMDLG_FILTERSPEC { pszName: *n, pszSpec: *p }).collect();
                dlg.SetFileTypes(&specs)?;
            }
            dlg.SetTitle(title)?;
            // Shortcuts should come back as the .lnk itself, not their target.
            let opts = dlg.GetOptions()?;
            dlg.SetOptions(opts | FOS_NODEREFERENCELINKS | FOS_FILEMUSTEXIST)?;
            dlg.Show(None)?;
            let item = dlg.GetResult()?;
            let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = from_wide(p.as_wide());
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(path)
        })();
        if let Ok(path) = result {
            let b = Box::into_raw(Box::new((purpose, path)));
            if PostMessageW(Some(HWND(main as *mut _)), WM_APP_PICKED, WPARAM(0), LPARAM(b as isize)).is_err() {
                drop(Box::from_raw(b));
            }
        }
        CoUninitialize();
    });
}
