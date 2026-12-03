//! Touchscreen support: is touch in use, and Windows' on-screen keyboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{GUID, HRESULT};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_HANDLER, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{FrameworkInputPane, IFrameworkInputPane};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{interface, IUnknown, IUnknown_Vtbl};

/// A finger held this long without moving is a right-click / starts a drag.
pub const HOLD_MS: u128 = 450;

/// Does this PC have a working touchscreen?
pub fn present() -> bool {
    // NID_READY, and integrated or external touch.
    let d = unsafe { GetSystemMetrics(SM_DIGITIZER) };
    d & 0x80 != 0 && d & 0x03 != 0
}

/// Was the latest pointer input a finger or pen? (Windows hides the cursor then.)
fn in_use() -> bool {
    let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
    unsafe { GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & CURSOR_SUPPRESSED.0 != 0 }
}

/// Should the touch controls be shown, given the setting ("auto", "on", "off")?
pub fn active(mode: &str) -> bool {
    match mode {
        "on" => true,
        "off" => false,
        _ => present() && in_use(),
    }
}

#[interface("37c994e7-432b-4834-a2f7-dce1f13b834b")]
unsafe trait ITipInvocation: IUnknown {
    fn toggle(&self, hwnd: HWND) -> HRESULT;
}

const TIP_INVOCATION: GUID = GUID::from_u128(0x4ce576fa_83dc_4f88_951c_9d0782b4e376);

unsafe fn toggle() -> windows::core::Result<()> {
    unsafe {
        let t: ITipInvocation = CoCreateInstance(&TIP_INVOCATION, None, CLSCTX_INPROC_HANDLER | CLSCTX_LOCAL_SERVER)?;
        t.toggle(GetDesktopWindow()).ok()
    }
}

/// Is the on-screen keyboard showing? (Needs COM on this thread.)
unsafe fn keyboard_open() -> bool {
    unsafe {
        CoCreateInstance::<_, IFrameworkInputPane>(&FrameworkInputPane, None, CLSCTX_INPROC_SERVER)
            .and_then(|p| p.Location())
            .is_ok_and(|r| r.bottom > r.top && r.right > r.left)
    }
}

/// We opened the keyboard for one of our own windows (and close it with it).
static OPENED: AtomicBool = AtomicBool::new(false);

/// `want`: open (true), closed (false), or the opposite of now.
fn keyboard(want: Option<bool>) {
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if want == Some(true) {
            // Let our window take the focus first: a change of focus closes the keyboard.
            std::thread::sleep(Duration::from_millis(250));
        }
        let want = want.unwrap_or_else(|| !keyboard_open());
        for _ in 0..2 {
            if keyboard_open() == want {
                break;
            }
            if toggle().is_err() {
                // The keyboard's host is not running yet: start it, then ask again.
                let dir = std::env::var("CommonProgramFiles").unwrap_or_else(|_| r"C:\Program Files\Common Files".into());
                crate::util::shell_open(&format!(r"{dir}\microsoft shared\ink\TabTip.exe"));
                std::thread::sleep(Duration::from_millis(700));
                if let Err(e) = toggle() {
                    crate::util::log(&format!("on-screen keyboard unavailable: {e}"));
                    break;
                }
            }
            // Stay until it has happened: when this thread ended right after
            // asking, the keyboard did not always appear.
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(100));
                if keyboard_open() == want {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        CoUninitialize();
    });
}

/// Open the on-screen keyboard for a text field in one of our own windows.
/// (`InputPane.TryShow` does nothing while a real keyboard is attached.)
pub fn show_keyboard() {
    OPENED.store(true, Ordering::Relaxed);
    keyboard(Some(true));
}

/// Our text field is gone: close the keyboard if we opened it.
pub fn hide_keyboard() {
    if OPENED.swap(false, Ordering::Relaxed) {
        keyboard(Some(false));
    }
}

/// Open or close the on-screen keyboard for whatever app has focus.
pub fn toggle_keyboard() {
    OPENED.store(false, Ordering::Relaxed);
    keyboard(None);
}

/// Is this point (screen pixels) on the on-screen keyboard?
pub fn on_keyboard(pt: POINT) -> bool {
    let pid = super::tracker::window_pid(unsafe { WindowFromPoint(pt) });
    super::tracker::process_info(pid).0.is_some_and(|p| p.to_ascii_lowercase().ends_with("textinputhost.exe"))
}
