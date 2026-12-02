//! Touchscreen support: is touch in use, and Windows' on-screen keyboard.

use windows::core::{GUID, HRESULT};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_HANDLER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::WinRT::IInputPaneInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::ViewManagement::InputPane;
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

/// Open the on-screen keyboard for one of our own windows (it must have focus).
pub fn show_keyboard(hwnd: HWND) {
    let shown = windows::core::factory::<InputPane, IInputPaneInterop>()
        .and_then(|f| unsafe { f.GetForWindow::<InputPane>(hwnd) })
        .and_then(|p| p.TryShow());
    if !matches!(shown, Ok(true)) {
        toggle_keyboard();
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

/// Open or close the on-screen keyboard for whatever app has focus.
pub fn toggle_keyboard() {
    std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if toggle().is_err() {
            // The keyboard's host is not running yet: start it, then ask again.
            let dir = std::env::var("CommonProgramFiles").unwrap_or_else(|_| r"C:\Program Files\Common Files".into());
            crate::util::shell_open(&format!(r"{dir}\microsoft shared\ink\TabTip.exe"));
            std::thread::sleep(std::time::Duration::from_millis(700));
            if let Err(e) = toggle() {
                crate::util::log(&format!("on-screen keyboard unavailable: {e}"));
            }
        }
        CoUninitialize();
    });
}
