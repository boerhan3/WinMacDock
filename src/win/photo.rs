//! A picture as the wallpaper, or a folder of pictures that changes on its
//! own (the gallery's). Windows does the work (IDesktopWallpaper, the same slideshow as
//! Settings > Personalization), so it costs nothing while it runs and keeps
//! going even when WinMacDock is closed.

use std::path::Path;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::*;

/// Show `path` as the wallpaper: a picture, or a folder to rotate through every
/// `minutes`. Runs on its own thread; the shell can take a moment.
pub fn apply(path: String, minutes: u32, shuffle: bool) {
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<()> {
            let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)?;
            dw.SetPosition(DWPOS_FILL)?;
            if Path::new(&path).is_dir() {
                let folder: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_str()), None)?;
                let items: IShellItemArray = SHCreateShellItemArrayFromShellItem(&folder)?;
                dw.SetSlideshow(&items)?;
                let opts = if shuffle { DSO_SHUFFLEIMAGES } else { DESKTOP_SLIDESHOW_OPTIONS(0) };
                dw.SetSlideshowOptions(opts, minutes.max(1) * 60_000)?;
            } else {
                dw.SetWallpaper(PCWSTR::null(), &HSTRING::from(path.as_str()))?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            crate::util::log(&format!("photo wallpaper: {e}"));
        }
        CoUninitialize();
    });
}
