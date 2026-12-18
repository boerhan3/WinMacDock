//! Photo wallpaper: one picture, or a folder of pictures that changes on its
//! own. Windows does the work (IDesktopWallpaper, the same slideshow as
//! Settings > Personalization), so it costs nothing while it runs and keeps
//! going even when WinMacDock is closed.

use std::path::Path;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::*;

/// Picture types Windows can show as a wallpaper.
const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "bmp", "gif", "tif", "tiff", "jfif", "heic", "webp"];

/// The same types as a file-dialog filter: "*.jpg;*.jpeg;…".
pub fn filter() -> String {
    EXTENSIONS.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";")
}

fn is_picture(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// How many pictures a folder holds (not counting subfolders).
pub fn count(folder: &str) -> usize {
    std::fs::read_dir(folder).map(|d| d.flatten().filter(|e| is_picture(&e.path())).count()).unwrap_or(0)
}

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

/// Move a folder slideshow on to its next picture.
pub fn next() {
    std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(dw) = CoCreateInstance::<_, IDesktopWallpaper>(&DesktopWallpaper, None, CLSCTX_ALL) {
            let _ = dw.AdvanceSlideshow(PCWSTR::null(), DSD_FORWARD);
        }
        CoUninitialize();
    });
}
