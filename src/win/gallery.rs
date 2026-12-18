//! The wallpaper gallery: pictures offered in Settings, fetched when wanted.
//!
//! Nothing is bundled. The list, the small previews and the full pictures
//! come from the Muelle project's public repository (the pictures are the
//! work of their own authors; see its `wallpapers/SOURCES.md`). Each file is
//! downloaded once and kept under `%LOCALAPPDATA%\WinMacDock\wallpapers`; a
//! full picture is used only when its size and SHA-256 match the list.
//! Windows shows the picture (and rotates them) itself, so a gallery
//! wallpaper costs nothing while it is up.

use std::path::PathBuf;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::win::photo;

pub const WM_APP_GALLERY: u32 = WM_APP + 23;

const HOST: &str = "raw.githubusercontent.com";
const BASE: &str = "/crafter-station/Muelle/main/apps/settings";
/// Largest picture accepted, in bytes.
const MAX_BYTES: u64 = 32 << 20;
/// Side of the previews as kept for drawing.
const PREVIEW_PX: u32 = 400;

/// Names for the first pictures of the list, by id; later ones are numbered.
const NAMES: &[&str] = &[
    "Purple Peaks",
    "Color Waves",
    "Green Hills",
    "Aurora",
    "Golden Dunes",
    "Sunset Dunes",
    "Sunset Sky",
    "Autumn Lake",
    "Cherry Blossoms",
    "Meadow at Sunrise",
    "Horizon",
    "Blue Sky",
    "San Francisco",
    "Coastal Dusk",
    "Daydream",
    "Quiet Street",
    "Space Station",
    "Evening Ride",
    "Summit",
    "Tokyo at Night",
    "Lake Sunset",
    "Golden Gate Bridge",
    "Misty Green Hills",
    "Blue Abstract Waves",
];

pub fn name(id: u32) -> String {
    match NAMES.get(id.wrapping_sub(1) as usize) {
        Some(n) => n.to_string(),
        None => format!("Wallpaper {id}"),
    }
}

/// One picture of the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u32,
    /// File name in the list ("desktop-01.jpg"); also the name we keep it under.
    pub name: String,
    /// Where it is, below the list's folder.
    pub source: String,
    pub bytes: u64,
    pub sha256: String,
}

pub enum Event {
    List(Result<Vec<Entry>, String>),
    /// A preview: id, width, height, premultiplied BGRA.
    Preview(u32, u32, u32, Vec<u8>),
    /// The picture is now the wallpaper (or why not).
    Applied(u32, Result<(), String>),
    /// Every picture is here and Windows rotates them (or why not).
    Rotating(Result<(), String>),
}

fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("WinMacDock").join("wallpapers")
}

/// The folder of full pictures (the one Windows rotates through).
fn pictures() -> PathBuf {
    dir().join("pictures")
}

fn post(main: isize, ev: Event) {
    let boxed = Box::into_raw(Box::new(ev));
    unsafe {
        if PostMessageW(Some(HWND(main as *mut _)), WM_APP_GALLERY, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

// ------------------------------------------------------------------ the list

/// The text between the quotes of `"key": "…"`, or the number after `"key":`.
fn field<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let at = obj.find(&format!("\"{key}\""))?;
    let rest = obj[at + key.len() + 2..].trim_start().strip_prefix(':')?.trim_start();
    match rest.strip_prefix('"') {
        Some(text) => text.split('"').next(),
        None => Some(rest.split(|c: char| !(c.is_ascii_digit())).next().unwrap_or("")),
    }
}

/// A file name of ours: no way out of its folder.
fn safe(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|p| !p.is_empty() && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
}

/// Read the list. Entries that do not look right are left out.
pub fn parse(json: &str) -> Vec<Entry> {
    json.split('{')
        .skip(1)
        .filter_map(|obj| {
            let e = Entry {
                id: field(obj, "id")?.parse().ok()?,
                name: field(obj, "name")?.to_string(),
                source: field(obj, "source")?.to_string(),
                bytes: field(obj, "bytes")?.parse().ok()?,
                sha256: field(obj, "sha256")?.to_ascii_lowercase(),
            };
            let ok = e.id > 0
                && safe(&e.name)
                && !e.name.contains('/')
                && e.name.ends_with(".jpg")
                && safe(&e.source)
                && (1..=MAX_BYTES).contains(&e.bytes)
                && e.sha256.len() == 64
                && e.sha256.bytes().all(|b| b.is_ascii_hexdigit());
            ok.then_some(e)
        })
        .collect()
}

/// The list: the copy kept here when it is less than a week old, else a new one
/// (and the old copy when there is no network).
fn list() -> Result<Vec<Entry>, String> {
    let kept = dir().join("catalog.json");
    let fresh = std::fs::metadata(&kept).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() < 7 * 86_400);
    let read = || std::fs::read_to_string(&kept).ok().map(|t| parse(&t)).filter(|l| !l.is_empty());
    if fresh {
        if let Some(l) = read() {
            return Ok(l);
        }
    }
    match get(&format!("{BASE}/wallpapers/catalog.json"), 1 << 20) {
        Some(body) => {
            let text = String::from_utf8(body).map_err(|_| "The list of wallpapers could not be read.".to_string())?;
            let l = parse(&text);
            if l.is_empty() {
                return Err("The list of wallpapers could not be read.".into());
            }
            let _ = std::fs::create_dir_all(dir());
            let _ = std::fs::write(&kept, text);
            Ok(l)
        }
        None => read().ok_or_else(|| "Could not reach the wallpaper gallery. Check the internet connection.".into()),
    }
}

/// Fetch the list, then every preview (each from disk when it is there).
pub fn load(main: HWND) {
    let main = main.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let l = list();
        let entries = l.clone().unwrap_or_default();
        post(main, Event::List(l));
        let folder = dir().join("previews");
        let _ = std::fs::create_dir_all(&folder);
        for e in entries {
            let file = folder.join(&e.name);
            if !file.exists() {
                // Previews are small; a broken one only fails to decode.
                match get(&format!("{BASE}/src/assets/wallpapers/{}", e.name), 2 << 20) {
                    Some(body) => {
                        let _ = std::fs::write(&file, body);
                    }
                    None => continue,
                }
            }
            match crate::ui::quicklook::image(&file.to_string_lossy(), PREVIEW_PX) {
                Some((w, h, px)) => post(main, Event::Preview(e.id, w, h, px)),
                None => {
                    let _ = std::fs::remove_file(&file);
                }
            }
        }
        CoUninitialize();
    });
}

// ------------------------------------------------------------- full pictures

pub fn sha256(data: &[u8]) -> Option<String> {
    let mut out = [0u8; 32];
    unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out).ok().ok()?;
    }
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

fn matches(e: &Entry, data: &[u8]) -> bool {
    data.len() as u64 == e.bytes && sha256(data).is_some_and(|h| h == e.sha256)
}

/// The full picture on disk, downloading it when it is not there (or not whole).
fn fetch(e: &Entry) -> Result<PathBuf, String> {
    let file = pictures().join(&e.name);
    if std::fs::read(&file).is_ok_and(|d| matches(e, &d)) {
        return Ok(file);
    }
    let body = get(&format!("{BASE}/wallpapers/{}", e.source), e.bytes + 1).ok_or("Could not download the wallpaper. Check the internet connection.")?;
    if !matches(e, &body) {
        return Err("The downloaded wallpaper is not the expected file.".into());
    }
    std::fs::create_dir_all(pictures()).map_err(|e| e.to_string())?;
    // Written under another name first: Windows must never see half a picture.
    let part = file.with_extension("part");
    std::fs::write(&part, body).and_then(|_| std::fs::rename(&part, &file)).map_err(|e| e.to_string())?;
    Ok(file)
}

/// Make this picture the wallpaper.
pub fn apply(main: HWND, e: Entry) {
    let main = main.0 as isize;
    std::thread::spawn(move || {
        let done = fetch(&e).map(|file| photo::apply(file.to_string_lossy().into_owned(), 0, false));
        post(main, Event::Applied(e.id, done));
    });
}

/// Download every picture, then have Windows change the wallpaper every `minutes`.
pub fn rotate(main: HWND, entries: Vec<Entry>, minutes: u32) {
    let main = main.0 as isize;
    std::thread::spawn(move || {
        let mut got = 0;
        let mut last = String::new();
        for e in &entries {
            match fetch(e) {
                Ok(_) => got += 1,
                Err(why) => last = why,
            }
        }
        // Files of pictures no longer in the list would show up in the rotation.
        if let Ok(d) = std::fs::read_dir(pictures()) {
            for f in d.flatten() {
                if !entries.iter().any(|e| f.file_name().to_string_lossy() == e.name.as_str()) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
        let done = if got >= 2 {
            photo::apply(pictures().to_string_lossy().into_owned(), minutes, true);
            Ok(())
        } else {
            Err(if last.is_empty() { "There are no wallpapers to rotate.".to_string() } else { last })
        };
        post(main, Event::Rotating(done));
    });
}

// ----------------------------------------------------------------------- web

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// GET a file of at most `max` bytes from the gallery's host. Only a plain
/// 200 answer counts.
fn get(path: &str, max: u64) -> Option<Vec<u8>> {
    unsafe {
        let session = Handle(WinHttpOpen(w!("WinMacDock"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
        if session.0.is_null() {
            return None;
        }
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
        let conn = Handle(WinHttpConnect(session.0, &HSTRING::from(HOST), 443, 0));
        if conn.0.is_null() {
            return None;
        }
        let req = Handle(WinHttpOpenRequest(conn.0, w!("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE));
        if req.0.is_null() {
            return None;
        }
        WinHttpSendRequest(req.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).ok()?;
        let (mut status, mut size) = (0u32, 4u32);
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut _ as *mut _), &mut size, std::ptr::null_mut()).ok()?;
        if status != 200 {
            return None;
        }
        let mut body = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let mut got = 0u32;
            WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got).ok()?;
            if got == 0 {
                return Some(body);
            }
            body.extend_from_slice(&buf[..got as usize]);
            if body.len() as u64 > max {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
  { "id": 1, "name": "desktop-01.jpg", "source": "desktop-01.jpg", "bytes": 60977,
    "sha256": "1F1FBBF15E3B8BA121EFAAD287D0911ABDF2DB3BBF50F721CAA881675FACC7BE", "width": 3840, "height": 2160 },
  { "id": 2, "name": "desktop-02.jpg", "source": "replacements/desktop-02.jpg", "bytes": 144898,
    "sha256": "00526e782eeaea20132b7bb65da8c4f77964ed7c02aaa6fcb7e38c159331f3de", "width": 1920, "height": 1080 },
  { "id": 3, "name": "..\\evil.jpg", "source": "../evil.jpg", "bytes": 5,
    "sha256": "00526e782eeaea20132b7bb65da8c4f77964ed7c02aaa6fcb7e38c159331f3de" },
  { "id": 4, "name": "desktop-04.jpg", "source": "desktop-04.jpg", "bytes": 99999999999,
    "sha256": "00526e782eeaea20132b7bb65da8c4f77964ed7c02aaa6fcb7e38c159331f3de" },
  { "id": 5, "name": "desktop-05.jpg", "source": "desktop-05.jpg", "bytes": 10, "sha256": "abc" }
]"#;

    #[test]
    fn the_list_is_read_and_bad_entries_dropped() {
        let l = parse(LIST);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], Entry { id: 1, name: "desktop-01.jpg".into(), source: "desktop-01.jpg".into(), bytes: 60977, sha256: "1f1fbbf15e3b8ba121efaad287d0911abdf2db3bbf50f721caa881675facc7be".into() });
        assert_eq!(l[1].source, "replacements/desktop-02.jpg");
    }

    /// Needs the network: the list is there and a picture arrives whole.
    #[test]
    #[ignore]
    fn a_picture_downloads_and_checks_out() {
        let text = String::from_utf8(get(&format!("{BASE}/wallpapers/catalog.json"), 1 << 20).expect("the list")).unwrap();
        let l = parse(&text);
        assert!(l.len() >= 24);
        let small = l.iter().min_by_key(|e| e.bytes).unwrap();
        let body = get(&format!("{BASE}/wallpapers/{}", small.source), small.bytes + 1).expect("the picture");
        assert!(matches(small, &body));
    }

    #[test]
    fn pictures_have_names() {
        assert_eq!(name(1), "Purple Peaks");
        assert_eq!(name(24), "Blue Abstract Waves");
        assert_eq!(name(25), "Wallpaper 25");
        assert_eq!(name(0), "Wallpaper 0");
    }

    #[test]
    fn a_picture_must_match_its_checksum() {
        // SHA-256 of "abc".
        let e = Entry { id: 1, name: "a.jpg".into(), source: "a.jpg".into(), bytes: 3, sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into() };
        assert!(matches(&e, b"abc"));
        assert!(!matches(&e, b"abd"));
        assert!(!matches(&e, b"abcd"));
    }
}
