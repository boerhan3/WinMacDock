//! Photo wallpaper: one picture, or a folder of pictures that changes on its
//! own. Windows does the work (IDesktopWallpaper, the same slideshow as
//! Settings > Personalization), so it costs nothing while it runs and keeps
//! going even when WinMacDock is closed.

use std::path::Path;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::*;

/// Picture types Windows can show as a wallpaper.
pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "bmp", "gif", "tif", "tiff", "jfif", "heic", "webp"];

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

#[cfg(test)]
mod live {
    use super::*;
    use windows::core::PCWSTR;

    unsafe fn current(dw: &IDesktopWallpaper) -> String {
        let id = dw.GetMonitorDevicePathAt(0).unwrap();
        let p = dw.GetWallpaper(PCWSTR(id.0)).unwrap();
        p.to_string().unwrap()
    }

    /// Run by hand: PHOTO_DIR=<folder> RESTORE=<picture> cargo test photo_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn photo_live() {
        let dir = std::env::var("PHOTO_DIR").unwrap();
        let restore = std::env::var("RESTORE").unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL).unwrap();
            println!("status before: {:?}", dw.GetStatus().unwrap());
            println!("count: {}", count(&dir));
            apply(dir.clone(), 5, false);
            std::thread::sleep(std::time::Duration::from_secs(3));
            println!("status: {:?}  now: {}", dw.GetStatus().unwrap(), current(&dw).rsplit('\\').next().unwrap_or(""));
            let (mut opts, mut tick) = (DESKTOP_SLIDESHOW_OPTIONS(0), 0u32);
            let _ = dw.GetSlideshowOptions(&mut opts, &mut tick);
            println!("options: {opts:?} every {tick} ms");
            next();
            std::thread::sleep(std::time::Duration::from_secs(3));
            println!("after next: {}", current(&dw).rsplit('\\').next().unwrap_or(""));
            apply(restore, 0, false);
            std::thread::sleep(std::time::Duration::from_secs(3));
            println!("status after restore: {:?}", dw.GetStatus().unwrap());
        }
    }

    /// Put a folder slideshow back: RESTORE=<folder> MINUTES=<n> SHUFFLE=1
    #[test]
    #[ignore]
    fn restore_slideshow() {
        let dir = std::env::var("RESTORE").unwrap();
        let minutes: u32 = std::env::var("MINUTES").unwrap().parse().unwrap();
        let shuffle = std::env::var("SHUFFLE").unwrap() == "1";
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            apply(dir, minutes, shuffle);
            std::thread::sleep(std::time::Duration::from_secs(3));
            let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL).unwrap();
            let (mut opts, mut tick) = (DESKTOP_SLIDESHOW_OPTIONS(0), 0u32);
            let _ = dw.GetSlideshowOptions(&mut opts, &mut tick);
            println!("status: {:?} options: {opts:?} every {tick} ms now: {}", dw.GetStatus().unwrap(), current(&dw).rsplit('\\').next().unwrap_or(""));
        }
    }
}
