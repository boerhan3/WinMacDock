//! Recent files for the Dock: per app (a jump list built from Windows'
//! Recent Items) and the newest files in Downloads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use windows::core::{HSTRING, PWSTR};
use windows::Win32::UI::Shell::*;

/// A file to offer in a menu.
pub struct Entry {
    pub name: String,
    pub path: String,
}

/// Files in `dir`, newest first (by the time they last changed).
fn newest(dir: &Path, max: usize, filter: impl Fn(&Path) -> bool) -> Vec<(SystemTime, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| filter(&e.path()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(max);
    files
}

/// The program Windows opens files with this extension in (".docx" → winword.exe).
fn opener(ext: &str) -> Option<String> {
    unsafe {
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_EXECUTABLE, &HSTRING::from(ext), None, Some(PWSTR(buf.as_mut_ptr())), &mut len).ok().ok()?;
        let s = String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize]);
        Some(file_name(&s).to_lowercase())
    }
}

/// Where a shortcut (.lnk) points.
fn lnk_target(link: &Path) -> Option<String> {
    use windows::core::Interface;
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(&HSTRING::from(link.as_os_str()), STGM_READ).ok()?;
        let mut buf = [0u16; 520];
        sl.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (n > 0).then(|| String::from_utf16_lossy(&buf[..n]))
    }
}

fn file_name(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

/// Recent files that `exe` opens, newest first: Windows' Recent Items list,
/// kept to the files whose type opens in this app by default.
pub fn for_app(exe: &str, max: usize) -> Vec<Entry> {
    let exe = file_name(exe).to_lowercase();
    let Ok(appdata) = std::env::var("APPDATA") else { return Vec::new() };
    let dir = Path::new(&appdata).join("Microsoft\\Windows\\Recent");
    let links = newest(&dir, 80, |p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")));
    let mut openers: HashMap<String, Option<String>> = HashMap::new();
    let mut out: Vec<Entry> = Vec::new();
    for (_, link) in links {
        let Some(target) = lnk_target(&link) else { continue };
        let t = Path::new(&target);
        let Some(ext) = t.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())) else { continue };
        let app = openers.entry(ext.clone()).or_insert_with(|| opener(&ext));
        if app.as_deref() != Some(exe.as_str()) || !t.is_file() || out.iter().any(|e| e.path.eq_ignore_ascii_case(&target)) {
            continue;
        }
        out.push(Entry { name: file_name(&target).to_string(), path: target });
        if out.len() >= max {
            break;
        }
    }
    out
}

/// The files opened lately (Windows' Recent Items), newest first. Windows
/// keeps that list only while "Show recently opened items" is on.
pub fn files(max: usize) -> Vec<Entry> {
    let Ok(appdata) = std::env::var("APPDATA") else { return Vec::new() };
    let dir = Path::new(&appdata).join("Microsoft\\Windows\\Recent");
    let mut out: Vec<Entry> = Vec::new();
    for (_, link) in newest(&dir, 30, |p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))) {
        let Some(target) = lnk_target(&link) else { continue };
        if !Path::new(&target).is_file() || out.iter().any(|e| e.path.eq_ignore_ascii_case(&target)) {
            continue;
        }
        out.push(Entry { name: file_name(&target).to_string(), path: target });
        if out.len() >= max {
            break;
        }
    }
    out
}

/// The Downloads folder.
pub fn downloads_dir() -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// The newest files and folders in Downloads (unfinished downloads left out).
pub fn downloads(max: usize) -> Vec<Entry> {
    let Some(dir) = downloads_dir() else { return Vec::new() };
    newest(Path::new(&dir), max, |p| {
        let name = file_name(&p.to_string_lossy()).to_lowercase();
        !(name.ends_with(".crdownload") || name.ends_with(".part") || name.ends_with(".tmp") || name == "desktop.ini")
    })
    .into_iter()
    .map(|(_, p)| Entry { name: file_name(&p.to_string_lossy()).to_string(), path: p.to_string_lossy().into_owned() })
    .collect()
}

/// Shorten a long file name for a menu, keeping its extension.
pub fn short(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if name.len() - i <= 6 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let keep = max.saturating_sub(ext.chars().count() + 1);
    format!("{}…{ext}", stem.chars().take(keep).collect::<String>())
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_names() {
        assert_eq!(super::short("report.pdf", 20), "report.pdf");
        assert_eq!(super::short("a very long file name here.docx", 16), "a very lon….docx");
    }

    /// Run by hand: cargo test recent_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn recent_live() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        for exe in ["code.exe", "winword.exe", "excel.exe", "notepad++.exe", "chrome.exe"] {
            let t = std::time::Instant::now();
            let r = super::for_app(exe, 5);
            println!("{exe}: {} in {:?}", r.len(), t.elapsed());
        }
        println!("downloads: {}", super::downloads(10).len());
    }
}
