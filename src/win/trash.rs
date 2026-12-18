//! The Recycle Bin for the Dock: is anything in it, and its empty or full
//! icon, taken from the same registry values Explorer uses (so a custom
//! Recycle Bin icon shows here too).

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, TRUE};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

use crate::render::gfx::Gfx;
use crate::util::from_wide;
use crate::win::icons;

/// The shell saw files deleted or the Recycle Bin change.
pub const WM_APP_TRASH: u32 = WM_APP + 25;

/// Is anything in the Recycle Bin (of any drive)?
pub fn is_full() -> bool {
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() && info.i64NumItems > 0 }
}

fn reg_text(root: HKEY, sub: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 520];
    let mut size = (buf.len() * 2) as u32;
    // REG_EXPAND_SZ comes back expanded.
    unsafe { RegGetValueW(root, sub, value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).ok().ok()? };
    Some(from_wide(&buf))
}

/// "file,index" as in a DefaultIcon value.
fn parse_spec(spec: &str) -> Option<(String, i32)> {
    let (file, index) = spec.rsplit_once(',')?;
    let file = file.trim().trim_matches('"');
    let index = index.trim().parse().ok()?;
    (!file.is_empty()).then(|| (file.to_string(), index))
}

/// The icon file and index Explorer shows for an empty or a full bin.
fn icon_spec(full: bool) -> Option<(String, i32)> {
    let value = if full { w!("full") } else { w!("empty") };
    let user = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon");
    let all = w!(r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon");
    let spec = reg_text(HKEY_CURRENT_USER, user, value).or_else(|| reg_text(HKEY_CLASSES_ROOT, all, value))?;
    parse_spec(&spec)
}

/// The Recycle Bin's icon for that state, `px` square.
pub fn icon(gfx: &Gfx, full: bool, px: i32) -> Option<ID2D1Bitmap> {
    icon_spec(full).and_then(|(file, index)| icons::load_resource(gfx, &file, index, px)).or_else(|| icons::load(gfx, "shell:RecycleBinFolder", px))
}

/// Have the shell tell `hwnd` (with `WM_APP_TRASH`) when it deletes files or
/// the Recycle Bin changes. Only what goes through the shell is reported,
/// which is everything that can reach the Recycle Bin.
pub fn watch(hwnd: HWND) {
    unsafe {
        // The root of the shell's namespace; kept for as long as we run.
        let Ok(root) = SHGetSpecialFolderLocation(None, CSIDL_DESKTOP as i32) else { return };
        let entry = SHChangeNotifyEntry { pidl: root, fRecursive: TRUE };
        let events = SHCNE_DELETE.0 | SHCNE_RMDIR.0 | SHCNE_UPDATEDIR.0 | SHCNE_UPDATEITEM.0 | SHCNE_UPDATEIMAGE.0;
        let id = SHChangeNotifyRegister(hwnd, SHCNRF_ShellLevel, events as i32, WM_APP_TRASH, 1, &entry);
        if id == 0 {
            crate::util::log("recycle bin: change notifications unavailable; checking once a minute");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_specs_are_read() {
        assert_eq!(parse_spec(r"C:\Windows\System32\imageres.dll,-55"), Some((r"C:\Windows\System32\imageres.dll".into(), -55)));
        assert_eq!(parse_spec(r#""C:\My Icons\bin.ico",0"#), Some((r"C:\My Icons\bin.ico".into(), 0)));
        assert_eq!(parse_spec(r"C:\a.dll"), None);
        assert_eq!(parse_spec(r",3"), None);
        assert_eq!(parse_spec(r"C:\a.dll,x"), None);
    }

    /// Reads this PC's registry: both states have an icon file and index.
    #[test]
    fn this_pc_has_both_icons() {
        assert!(icon_spec(true).is_some());
        assert!(icon_spec(false).is_some());
    }
}
