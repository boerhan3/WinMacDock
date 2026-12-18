//! Live wallpaper behind the desktop icons: a looping, muted video (one of
//! the aerial films chosen in Settings). Playback pauses whenever the
//! desktop is not visible.

use std::time::Instant;

use windows::core::{implement, Interface, Result, BSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{self, Ctx};
use crate::util;
use crate::win::desktop;

/// Frame interval while playing, and re-check interval while paused.
pub const ACTIVE_MS: u32 = 33;
pub const PAUSED_MS: u32 = 1000;

#[implement(IMFMediaEngineNotify)]
struct EngineNotify;

impl IMFMediaEngineNotify_Impl for EngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> Result<()> {
        // For the log: whether the film could be played at all.
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            util::log(&format!("live wallpaper: the film cannot be played (error {param1}, 0x{param2:08X})"));
        } else if event == MF_MEDIA_ENGINE_EVENT_LOADEDDATA.0 as u32 {
            util::log("live wallpaper: the film is ready");
        }
        Ok(())
    }
}

struct VideoMode {
    engine: IMFMediaEngine,
    _manager: IMFDXGIDeviceManager,
}

pub struct Wallpaper {
    hwnd: HWND,
    swap: IDXGISwapChain1,
    video: VideoMode,
    /// Each display, in swap-chain pixels (the window spans all of them).
    views: Vec<RECT>,
    /// Each display in screen pixels, for the "is it covered?" check.
    mons: Vec<RECT>,
    /// Size of the whole virtual screen in pixels.
    full: (i32, i32),
    last: Instant,
    paused: bool,
    pub locked: bool,
    ticks: u32,
}

impl Wallpaper {
    /// Returns `None` when the wallpaper is turned off or cannot start.
    pub fn new(cx: &Ctx) -> Option<Self> {
        let cfg = &cx.cfg.wallpaper;
        if cfg.mode != "video" || cfg.video.is_empty() {
            return None;
        }
        match Self::create(cx) {
            Ok(w) => Some(w),
            Err(e) => {
                util::log(&format!("live wallpaper unavailable: {e}"));
                None
            }
        }
    }

    fn create(cx: &Ctx) -> Result<Self> {
        let hwnd = app::create_window(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, None);
        let fail = |msg: &str| {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            windows::core::Error::new(E_FAIL, msg)
        };
        // One window across every display; each display gets its own full picture.
        let virt = crate::win::monitors::virtual_rect();
        let full = (virt.right - virt.left, virt.bottom - virt.top);
        if !desktop::attach(hwnd, full.0, full.1) {
            return Err(fail("desktop wallpaper layer not found"));
        }
        let mons = crate::win::monitors::list();
        let px = |v: i32| v;
        let (w, h) = (full.0.max(1) as u32, full.1.max(1) as u32);
        let views = mons
            .iter()
            .map(|m| RECT {
                left: px(m.left - virt.left),
                top: px(m.top - virt.top),
                right: px(m.right - virt.left),
                bottom: px(m.bottom - virt.top),
            })
            .collect();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let swap = unsafe { cx.gfx.factory.CreateSwapChainForHwnd(&cx.gfx.d3d, hwnd, &desc, None, None) }
            .map_err(|e| fail(&format!("swap chain: {e}")))?;
        let video = unsafe { start_video(cx, &cx.cfg.wallpaper.video) }.map_err(|e| fail(&format!("{e}")))?;
        let mut wp = Self { hwnd, swap, video, views, mons, full, last: Instant::now(), paused: false, locked: false, ticks: 0 };
        wp.render(cx);
        Ok(wp)
    }

    /// Explorer restarted: the desktop windows are new, attach again.
    pub fn reattach(&self, _cx: &Ctx) {
        desktop::attach(self.hwnd, self.full.0, self.full.1);
    }

    pub fn shutdown(&self) {
        unsafe {
            let _ = self.video.engine.Shutdown();
            let _ = DestroyWindow(self.hwnd);
        }
    }

    /// True when nothing of the desktop can be seen or power should be saved.
    fn should_pause(&self, cx: &Ctx, on_battery: bool) -> bool {
        if self.locked || (on_battery && cx.cfg.wallpaper.pause_on_battery) {
            return true;
        }
        // The desktop itself is in front (Win+D / Show Desktop keeps windows
        // maximized but puts the desktop on top): it is visible, keep animating.
        unsafe {
            let fg = GetForegroundWindow();
            let mut class = [0u16; 16];
            let n = GetClassNameW(fg, &mut class) as usize;
            if matches!(String::from_utf16_lossy(&class[..n]).as_str(), "Progman" | "WorkerW") {
                return false;
            }
        }
        // Pause only when every display is covered by a maximized or fullscreen window.
        let mut covered = vec![false; self.mons.len()];
        for win in &cx.tracker.wins {
            unsafe {
                if IsIconic(win.hwnd).as_bool() {
                    continue;
                }
                let mut r = RECT::default();
                if GetWindowRect(win.hwnd, &mut r).is_err() {
                    continue;
                }
                let zoomed = IsZoomed(win.hwnd).as_bool();
                for (i, m) in self.mons.iter().enumerate() {
                    let fills = r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
                    let on = zoomed && crate::win::monitors::of_window(win.hwnd) == *m;
                    covered[i] |= fills || on;
                }
            }
        }
        !covered.is_empty() && covered.iter().all(|&c| c)
    }

    /// Timer tick. Returns the interval (ms) until the next one.
    pub fn tick(&mut self, cx: &Ctx, on_battery: bool) -> u32 {
        self.ticks = self.ticks.wrapping_add(1);
        // Re-evaluate visibility about twice a second (every tick while paused).
        if self.paused || self.ticks % 15 == 0 {
            desktop::keep_order(self.hwnd);
            let pause = self.should_pause(cx, on_battery);
            if pause != self.paused {
                self.paused = pause;
                self.last = Instant::now();
                unsafe {
                    let _ = if pause { self.video.engine.Pause() } else { self.video.engine.Play() };
                }
            }
        }
        if self.paused {
            return PAUSED_MS;
        }
        self.last = Instant::now();
        self.render(cx);
        ACTIVE_MS
    }

    fn render(&mut self, _cx: &Ctx) {
        let v = &self.video;
        unsafe {
            if !v.engine.HasVideo().as_bool() || v.engine.OnVideoStreamTick().is_err() {
                return;
            }
            let Ok(back) = self.swap.GetBuffer::<ID3D11Texture2D>(0) else { return };
            let (mut vw, mut vh) = (0u32, 0u32);
            let _ = v.engine.GetNativeVideoSize(Some(&mut vw), Some(&mut vh));
            let mut ok = false;
            for dst in &self.views {
                // Crop to fill each display (like "Fill" for a still wallpaper).
                let (dw, dh) = ((dst.right - dst.left).max(1) as f32, (dst.bottom - dst.top).max(1) as f32);
                let mut src = MFVideoNormalizedRect { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 };
                if vw > 0 && vh > 0 {
                    let (va, sa) = (vw as f32 / vh as f32, dw / dh);
                    if va > sa {
                        let keep = sa / va;
                        src.left = (1.0 - keep) / 2.0;
                        src.right = 1.0 - src.left;
                    } else {
                        let keep = va / sa;
                        src.top = (1.0 - keep) / 2.0;
                        src.bottom = 1.0 - src.top;
                    }
                }
                ok |= v.engine.TransferVideoFrame(&back, Some(&src), dst, None).is_ok();
            }
            if ok {
                let _ = self.swap.Present(0, DXGI_PRESENT(0));
            }
        }
    }
}

/// Start looping, muted, hardware-decoded playback of a video file.
unsafe fn start_video(cx: &Ctx, path: &str) -> Result<VideoMode> {
    if path.is_empty() || !std::path::Path::new(path).exists() {
        return Err(windows::core::Error::new(E_FAIL, "wallpaper.video does not point to a file"));
    }
    MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    // The decoder calls into our device from its own threads.
    let mt: ID3D11Multithread = cx.gfx.d3d.cast()?;
    let _ = mt.SetMultithreadProtected(true);
    let mut token = 0u32;
    let mut manager = None;
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager: IMFDXGIDeviceManager = manager.unwrap();
    manager.ResetDevice(&cx.gfx.d3d, token)?;

    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 3)?;
    let attrs: IMFAttributes = attrs.unwrap();
    let notify: IMFMediaEngineNotify = EngineNotify.into();
    attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
    attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
    attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;

    let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
    let engine = factory.CreateInstance(0, &attrs)?;
    engine.SetSource(&BSTR::from(path))?;
    engine.SetLoop(true)?;
    engine.SetMuted(true)?;
    engine.Play()?;
    Ok(VideoMode { engine, _manager: manager })
}
