//! Animated wallpapers: Apple's aerial films, fetched when wanted.
//!
//! Nothing is bundled and nothing is passed on: the list, the small previews
//! and the films come straight from Apple's own server to this PC, the way
//! an Apple TV gets them. The films are Apple's. A film is downloaded once
//! (about 50 MB to 1 GB) to `%LOCALAPPDATA%\WinMacDock\aerials` and then
//! played from disk by `ui::wallpaper`.
//!
//! Apple's server proves itself with a certificate that leads to Apple's own
//! root, which Windows does not know. So that root is fetched from apple.com
//! (which Windows does trust), compared with the fingerprint below, and every
//! answer from the film server must lead to exactly that root before a byte
//! of it is read.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::win::gallery::sha256;
use crate::win::json::{self, Json};

pub const WM_APP_AERIAL: u32 = WM_APP + 24;

const HOST: &str = "sylvan.apple.com";
const PREFIX: &str = "https://sylvan.apple.com";
/// The list with films every PC can play (1080p H.264), as an Apple TV gets it.
const FILMS: &str = "/itunes-assets/Aerials126/v4/c0/45/d9/c045d9d0-9606-1535-62fe-189edb4f79eb/resources-atv-23J-2.tar";
/// The same films as a Mac lists them: that list has the small previews.
const SMALL: &str = "/itunes-assets/Aerials126/v4/82/2e/34/822e344c-f5d2-878c-3d56-508d5b09ed61/resources-27-0-1.tar";
const ROOT_HOST: &str = "www.apple.com";
const ROOT_PATH: &str = "/appleca/AppleIncRootCertificate.cer";
/// SHA-256 of "Apple Root CA".
const ROOT_SHA256: &str = "b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024";
/// Side of the previews as kept for drawing.
const PREVIEW_PX: u32 = 240;
/// Largest film accepted, in bytes.
const MAX_FILM: u64 = 4 << 30;

pub const CATEGORIES: [&str; 4] = ["Landscapes", "Cities", "Underwater", "Space"];

#[derive(Clone, Debug, PartialEq)]
pub struct Film {
    pub id: String,
    /// Index into `CATEGORIES`.
    pub category: usize,
    pub name: String,
    /// Where the film and its preview are, on Apple's server.
    url: String,
    preview: String,
}

pub enum Event {
    List(Result<Vec<Film>, String>),
    /// A preview: film id, width, height, premultiplied BGRA.
    Preview(String, u32, u32, Vec<u8>),
    /// A download's bytes so far and in all.
    Progress(String, u64, u64),
    /// The film is on disk at this path; or why not ("" when it was stopped).
    Done(String, Result<String, String>),
}

fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("WinMacDock").join("aerials")
}

/// Where a film is kept once it is whole.
pub fn file(id: &str) -> PathBuf {
    dir().join(format!("{id}.mov"))
}

/// The films on disk (ids) and what they take together, in bytes.
pub fn downloaded() -> (Vec<String>, u64) {
    let mut ids = Vec::new();
    let mut bytes = 0;
    if let Ok(d) = std::fs::read_dir(dir()) {
        for f in d.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            if let Some(id) = name.strip_suffix(".mov") {
                ids.push(id.to_string());
                bytes += size;
            } else if name.ends_with(".mov.part") {
                bytes += size;
            }
        }
    }
    (ids, bytes)
}

/// Delete every film (also half-downloaded ones) but `keep`.
pub fn remove_films(keep: Option<&str>) {
    if let Ok(d) = std::fs::read_dir(dir()) {
        for f in d.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let film = name.ends_with(".mov") || name.ends_with(".mov.part");
            if film && keep.is_none_or(|k| name != format!("{k}.mov")) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

fn post(main: isize, ev: Event) {
    if main == 0 {
        return;
    }
    let boxed = Box::into_raw(Box::new(ev));
    unsafe {
        if PostMessageW(Some(HWND(main as *mut _)), WM_APP_AERIAL, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

// ------------------------------------------------------------------ the list

/// An id of Apple's: letters, digits and dashes only (it becomes a file name).
fn safe_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The path of an address on Apple's film server; nothing else is accepted.
fn path_of(url: &str) -> Option<&str> {
    let p = url.strip_prefix(PREFIX)?;
    (p.starts_with('/') && !p.contains("..") && p.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'%' | b'\\'))).then_some(p)
}

/// The file called `name` at the top of a tar archive.
fn from_tar<'a>(tar: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut at = 0;
    while at + 512 <= tar.len() {
        let head = &tar[at..at + 512];
        if head.iter().all(|b| *b == 0) {
            break;
        }
        let end = head[..100].iter().position(|b| *b == 0).unwrap_or(100);
        let file = std::str::from_utf8(&head[..end]).unwrap_or("");
        let size = std::str::from_utf8(&head[124..136]).ok()?.trim_matches(|c| c == '\0' || c == ' ');
        let size = usize::from_str_radix(size, 8).ok()?;
        let body = at + 512;
        // A plain file at the top; notes about a file ("PaxHeader/…") are not it.
        let plain = matches!(head[156], b'0' | 0);
        if plain && file.strip_prefix("./").unwrap_or(file) == name {
            return tar.get(body..body.checked_add(size)?);
        }
        at = body.checked_add(size.div_ceil(512).checked_mul(512)?)?;
    }
    None
}

/// The films of the Apple TV list, with the previews of the Mac list.
fn films(tv: &Json, mac: &Json) -> Vec<Film> {
    let category = |asset: &Json| {
        let ids = asset.get("categories")?.items();
        tv.get("categories")?.items().iter().find_map(|c| {
            let key = c.text("localizedNameKey").strip_prefix("AerialCategory")?;
            let at = CATEGORIES.iter().position(|n| *n == key)?;
            ids.iter().any(|i| i.str() == Some(c.text("id"))).then_some(at)
        })
    };
    let small = |id: &str| mac.get("assets")?.items().iter().find(|a| a.text("id") == id).map(|a| a.text("previewImage"));
    let mut list: Vec<Film> = tv
        .get("assets")
        .map(Json::items)
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| {
            let id = a.text("id");
            let name = a.text("accessibilityLabel").replace(['\t', '\n', '\r'], " ");
            let preview = small(id).and_then(path_of).or_else(|| path_of(a.text("previewImage")))?;
            (safe_id(id) && !name.is_empty()).then_some(())?;
            Some(Film { id: id.to_string(), category: category(a)?, name, url: path_of(a.text("url-1080-H264"))?.to_string(), preview: preview.to_string() })
        })
        .collect();
    list.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.name.cmp(&b.name)));
    list
}

/// The list as we keep it: one film a line, fields between tabs.
fn to_lines(list: &[Film]) -> String {
    list.iter().map(|f| format!("{}\t{}\t{}\t{}\t{}\n", f.id, f.category, f.name, f.url, f.preview)).collect()
}

fn from_lines(text: &str) -> Vec<Film> {
    text.lines()
        .filter_map(|l| {
            let mut p = l.split('\t');
            let f = Film { id: p.next()?.to_string(), category: p.next()?.parse().ok()?, name: p.next()?.to_string(), url: p.next()?.to_string(), preview: p.next()?.to_string() };
            let ok = safe_id(&f.id) && f.category < CATEGORIES.len() && path_of(&format!("{PREFIX}{}", f.url)).is_some() && path_of(&format!("{PREFIX}{}", f.preview)).is_some();
            ok.then_some(f)
        })
        .collect()
}

/// The list: the copy kept here when it is less than a week old, else a new
/// one (and the old copy when there is no network).
fn list(web: &mut Option<Client>) -> Result<Vec<Film>, String> {
    let kept = dir().join("films.tsv");
    let fresh = std::fs::metadata(&kept).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() < 7 * 86_400);
    let read = || std::fs::read_to_string(&kept).ok().map(|t| from_lines(&t)).filter(|l| !l.is_empty());
    if fresh {
        if let Some(l) = read() {
            return Ok(l);
        }
    }
    let new = (|| {
        if web.is_none() {
            *web = Client::apple();
        }
        let web = web.as_ref()?;
        let entries = |path: &str| json::parse(std::str::from_utf8(from_tar(&web.get(path, 16 << 20)?, "entries.json")?).ok()?);
        let l = films(&entries(FILMS)?, &entries(SMALL)?);
        (!l.is_empty()).then_some(l)
    })();
    match new {
        Some(l) => {
            let _ = std::fs::create_dir_all(dir());
            let _ = std::fs::write(&kept, to_lines(&l));
            Ok(l)
        }
        None => read().ok_or_else(|| "Could not reach Apple's film server. Check the internet connection.".into()),
    }
}

/// Which `load` is the current one; an older one stops fetching previews.
static LOAD: AtomicU32 = AtomicU32::new(0);

/// Stop fetching previews (Settings was closed).
pub fn forget() {
    LOAD.fetch_add(1, Ordering::Relaxed);
}

/// Fetch the list, then every preview (each from disk when it is there).
pub fn load(main: HWND) {
    let main = main.0 as isize;
    let me = LOAD.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut web = None;
        let l = list(&mut web);
        let all = l.clone().unwrap_or_default();
        post(main, Event::List(l));
        let folder = dir().join("previews");
        let _ = std::fs::create_dir_all(&folder);
        for f in all {
            if LOAD.load(Ordering::Relaxed) != me {
                break;
            }
            let file = folder.join(format!("{}.png", f.id));
            if !file.exists() {
                if web.is_none() {
                    web = Client::apple();
                }
                match web.as_ref().and_then(|w| w.get(&f.preview, 4 << 20)) {
                    Some(body) => {
                        let _ = std::fs::write(&file, body);
                    }
                    None => continue,
                }
            }
            match crate::ui::quicklook::image(&file.to_string_lossy(), PREVIEW_PX) {
                Some((w, h, px)) => post(main, Event::Preview(f.id, w, h, px)),
                None => {
                    let _ = std::fs::remove_file(&file);
                }
            }
        }
        CoUninitialize();
    });
}

// --------------------------------------------------------------------- films

/// Download a film (going on where an earlier try stopped) until `stop` is set.
pub fn download(main: HWND, film: Film, stop: Arc<AtomicBool>) {
    let main = main.0 as isize;
    std::thread::spawn(move || {
        let done = fetch(main, &film, &stop).map(|p| p.to_string_lossy().into_owned());
        post(main, Event::Done(film.id, done));
    });
}

const NET: &str = "Could not download the film. Check the internet connection.";

fn size_of(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// The film on disk, downloading what is missing. A dropped connection is
/// tried again (from where it stopped) a few times before giving up.
fn fetch(main: isize, film: &Film, stop: &AtomicBool) -> Result<PathBuf, String> {
    let whole = file(&film.id);
    if whole.exists() {
        return Ok(whole);
    }
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let part = dir().join(format!("{}.mov.part", film.id));
    let web = Client::apple().ok_or(NET)?;
    let mut fails = 0;
    loop {
        let before = size_of(&part);
        match pull(main, &web, film, &part, stop) {
            Ok(()) => break,
            Err(Some(why)) => return Err(why),
            Err(None) => {
                // Tries without a byte gained count; any progress starts the count again.
                fails = if size_of(&part) > before { 1 } else { fails + 1 };
                if fails > 4 {
                    return Err(NET.into());
                }
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) {
                        return Err(String::new());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
        }
    }
    std::fs::rename(&part, &whole).map_err(|e| e.to_string())?;
    Ok(whole)
}

/// One go at the rest of the film. `Err(None)`: the network let us down and
/// another go may work; `Err(Some(""))`: stopped.
fn pull(main: isize, web: &Client, film: &Film, part: &Path, stop: &AtomicBool) -> Result<(), Option<String>> {
    let mut have = size_of(part);
    let mut answer = web.open(&film.url, have).ok_or(None)?;
    if have > 0 && answer.status != 206 {
        // The server will not go on from there (or the part is no good): start over.
        have = 0;
        if answer.status != 200 {
            answer = web.open(&film.url, 0).ok_or(None)?;
        }
    }
    if answer.status != if have > 0 { 206 } else { 200 } || answer.length == 0 {
        return Err(Some("Apple's server did not send the film.".into()));
    }
    let total = have + answer.length;
    if total > MAX_FILM {
        return Err(Some("The film is larger than expected.".into()));
    }
    let mut out = std::fs::OpenOptions::new().create(true).write(true).append(have > 0).truncate(have == 0).open(part).map_err(|e| Some(e.to_string()))?;
    let mut buf = vec![0u8; 256 << 10];
    let mut told = Instant::now();
    post(main, Event::Progress(film.id.clone(), have, total));
    while have < total {
        if stop.load(Ordering::Relaxed) {
            return Err(Some(String::new()));
        }
        let got = answer.read(&mut buf).ok_or(None)?;
        if got == 0 {
            return Err(None);
        }
        out.write_all(&buf[..got]).map_err(|e| Some(format!("Could not save the film: {e}")))?;
        have += got as u64;
        if told.elapsed().as_millis() >= 250 {
            told = Instant::now();
            post(main, Event::Progress(film.id.clone(), have.min(total), total));
        }
    }
    if have != total {
        drop(out);
        let _ = std::fs::remove_file(part);
        return Err(Some("The downloaded film is not the expected size.".into()));
    }
    Ok(())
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

/// A connection to one host. With `root`, the host must prove itself with a
/// certificate that leads to exactly that root (and Windows need not know it).
struct Client {
    conn: Handle,
    _session: Handle,
    root: Option<Vec<u8>>,
}

/// An answer whose headers are in and whose body is still to be read.
struct Answer {
    req: Handle,
    status: u32,
    /// Bytes of the body, as announced (0 when not said).
    length: u64,
}

impl Answer {
    fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let mut got = 0u32;
        unsafe { WinHttpReadData(self.req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got).ok()? };
        Some(got as usize)
    }
}

impl Client {
    fn new(host: &str, root: Option<Vec<u8>>) -> Option<Self> {
        unsafe {
            let session = Handle(WinHttpOpen(w!("WinMacDock"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
            if session.0.is_null() {
                return None;
            }
            let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
            let conn = Handle(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0));
            (!conn.0.is_null()).then_some(Self { conn, _session: session, root })
        }
    }

    /// Apple's film server, checked against Apple's root.
    fn apple() -> Option<Self> {
        Self::new(HOST, Some(root()?))
    }

    /// Ask for `path` from byte `from` on. The answer's status is 200 for the
    /// whole file and 206 for the rest of it.
    fn open(&self, path: &str, from: u64) -> Option<Answer> {
        // A connection that went stale fails at once; a second try makes a new one.
        self.open_once(path, from).or_else(|| self.open_once(path, from))
    }

    fn open_once(&self, path: &str, from: u64) -> Option<Answer> {
        unsafe {
            let req = Handle(WinHttpOpenRequest(self.conn.0, w!("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE));
            if req.0.is_null() {
                return None;
            }
            if self.root.is_some() {
                // Only the unknown root is let through here (name and dates are
                // still Windows' to check); `leads_to` then insists on our root.
                let flags = SECURITY_FLAG_IGNORE_UNKNOWN_CA.to_ne_bytes();
                WinHttpSetOption(Some(req.0), WINHTTP_OPTION_SECURITY_FLAGS, Some(&flags)).ok()?;
            }
            if from > 0 {
                let range: Vec<u16> = format!("Range: bytes={from}-").encode_utf16().collect();
                WinHttpAddRequestHeaders(req.0, &range, WINHTTP_ADDREQ_FLAG_ADD).ok()?;
            }
            if let Err(e) = WinHttpSendRequest(req.0, None, None, 0, 0, 0) {
                crate::util::log(&format!("aerial: no answer for {path}: {e}"));
                return None;
            }
            if let Some(root) = &self.root {
                if !leads_to(req.0, root) {
                    crate::util::log("aerial: the film server's certificate does not lead to Apple's root");
                    return None;
                }
            }
            WinHttpReceiveResponse(req.0, std::ptr::null_mut()).ok()?;
            let (mut status, mut size) = (0u32, 4u32);
            WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut _ as *mut _), &mut size, std::ptr::null_mut()).ok()?;
            let (mut length, mut size) = (0u64, 8u32);
            let _ = WinHttpQueryHeaders(req.0, WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64, PCWSTR::null(), Some(&mut length as *mut _ as *mut _), &mut size, std::ptr::null_mut());
            Some(Answer { req, status, length })
        }
    }

    /// GET a whole file of at most `max` bytes. Only a plain 200 answer counts.
    fn get(&self, path: &str, max: u64) -> Option<Vec<u8>> {
        let mut a = self.open(path, 0)?;
        if a.status != 200 {
            return None;
        }
        let mut body = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let got = a.read(&mut buf)?;
            if got == 0 {
                return Some(body);
            }
            body.extend_from_slice(&buf[..got]);
            if body.len() as u64 > max {
                return None;
            }
        }
    }
}

/// Apple's root certificate: the copy kept here, or a new one from apple.com.
/// Either way it is used only when it is the one we expect.
fn root() -> Option<Vec<u8>> {
    let right = |der: &Vec<u8>| sha256(der).is_some_and(|h| h == ROOT_SHA256);
    let kept = dir().join("AppleRootCA.cer");
    if let Some(der) = std::fs::read(&kept).ok().filter(right) {
        return Some(der);
    }
    let der = Client::new(ROOT_HOST, None)?.get(ROOT_PATH, 16 << 10).filter(right)?;
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(&kept, &der);
    Some(der)
}

/// Does the certificate the server showed lead, signature by signature, to
/// exactly `root`, with nothing else wrong?
unsafe fn leads_to(req: *mut core::ffi::c_void, root: &[u8]) -> bool {
    let mut cert: *const CERT_CONTEXT = std::ptr::null();
    let mut size = std::mem::size_of::<*const CERT_CONTEXT>() as u32;
    if WinHttpQueryOption(req, WINHTTP_OPTION_SERVER_CERT_CONTEXT, Some(&mut cert as *mut _ as *mut _), &mut size).is_err() || cert.is_null() {
        return false;
    }
    let mut ok = false;
    // The root goes into a store of its own, beside what the server sent.
    let mem = CertOpenStore(CERT_STORE_PROV_MEMORY, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(0), None);
    let all = CertOpenStore(CERT_STORE_PROV_COLLECTION, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(0), None);
    if let (Ok(mem), Ok(all)) = (&mem, &all) {
        let added = CertAddEncodedCertificateToStore(Some(*mem), X509_ASN_ENCODING, root, CERT_STORE_ADD_ALWAYS, None).is_ok()
            && CertAddStoreToCollection(*all, Some(*mem), 0, 0).as_bool()
            && CertAddStoreToCollection(*all, Some((*cert).hCertStore), 0, 0).as_bool();
        let para = CERT_CHAIN_PARA { cbSize: std::mem::size_of::<CERT_CHAIN_PARA>() as u32, ..Default::default() };
        let mut chain: *mut CERT_CHAIN_CONTEXT = std::ptr::null_mut();
        if added && CertGetCertificateChain(None, cert, None, Some(*all), &para, 0, None, &mut chain).is_ok() && !chain.is_null() {
            let c = &*chain;
            // Our root is unknown to Windows; anything else wrong is wrong.
            let clean = c.TrustStatus.dwErrorStatus & !CERT_TRUST_IS_UNTRUSTED_ROOT == 0;
            if clean && c.cChain >= 1 {
                let first = &**c.rgpChain;
                if first.cElement >= 2 {
                    let last = &*(**first.rgpElement.add(first.cElement as usize - 1)).pCertContext;
                    ok = std::slice::from_raw_parts(last.pbCertEncoded, last.cbCertEncoded as usize) == root;
                }
            }
            CertFreeCertificateChain(chain);
        }
    }
    if let Ok(s) = all {
        let _ = CertCloseStore(Some(s), 0);
    }
    if let Ok(s) = mem {
        let _ = CertCloseStore(Some(s), 0);
    }
    let _ = CertFreeCertificateContext(Some(cert));
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut t = Vec::new();
        for (name, body) in files {
            let mut head = [0u8; 512];
            head[..name.len()].copy_from_slice(name.as_bytes());
            head[156] = if name.contains("PaxHeader") { b'x' } else { b'0' };
            head[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
            t.extend_from_slice(&head);
            t.extend_from_slice(body);
            t.resize(t.len().div_ceil(512) * 512, 0);
        }
        t.resize(t.len() + 1024, 0);
        t
    }

    #[test]
    fn a_file_is_found_in_a_tar() {
        let big = vec![7u8; 700];
        let t = tar(&[("./a.bin", &big), ("./PaxHeader/entries.json", b"30 mtime=1\n"), ("./._entries.json", b"\0\x05"), ("./entries.json", b"{}"), ("z", b"zz")]);
        assert_eq!(from_tar(&t, "z"), Some(&b"zz"[..]));
        assert_eq!(from_tar(&t, "entries.json"), Some(&b"{}"[..]));
        assert_eq!(from_tar(&t, "a.bin").map(<[u8]>::len), Some(700));
        assert_eq!(from_tar(&t, "none"), None);
        assert_eq!(from_tar(&t[..600], "entries.json"), None);
    }

    const TV: &str = r#"{ "categories": [
        { "id": "C-SPACE", "localizedNameKey": "AerialCategorySpace" },
        { "id": "C-CITY", "localizedNameKey": "AerialCategoryCities" } ],
      "assets": [
        { "id": "AAAAAAAA-1", "accessibilityLabel": "Tokyo", "categories": ["C-CITY"],
          "url-1080-H264": "https://sylvan.apple.com/a/tokyo.mov", "previewImage": "https://sylvan.apple.com/a/tokyo-big.png" },
        { "id": "AAAAAAAA-2", "accessibilityLabel": "Africa Night", "categories": ["C-SPACE"],
          "url-1080-H264": "https://sylvan.apple.com/a/africa.mov", "previewImage": "https://sylvan.apple.com/a/africa-big.png" },
        { "id": "AAAAAAAA-3", "accessibilityLabel": "Elsewhere", "categories": ["C-CITY"],
          "url-1080-H264": "https://example.com/a/x.mov", "previewImage": "https://sylvan.apple.com/a/x.png" },
        { "id": "../AAAAAAAA", "accessibilityLabel": "Bad id", "categories": ["C-CITY"],
          "url-1080-H264": "https://sylvan.apple.com/a/y.mov", "previewImage": "https://sylvan.apple.com/a/y.png" },
        { "id": "AAAAAAAA-5", "accessibilityLabel": "No category", "categories": ["C-OTHER"],
          "url-1080-H264": "https://sylvan.apple.com/a/z.mov", "previewImage": "https://sylvan.apple.com/a/z.png" } ] }"#;
    const MAC: &str = r#"{ "assets": [ { "id": "AAAAAAAA-1", "previewImage": "https://sylvan.apple.com/a/tokyo@2x.png" } ] }"#;

    #[test]
    fn films_are_read_and_odd_ones_dropped() {
        let l = films(&json::parse(TV).unwrap(), &json::parse(MAC).unwrap());
        assert_eq!(l.len(), 2);
        // Cities come before Space; the Mac list's small preview is preferred.
        assert_eq!((l[0].name.as_str(), l[0].category, l[0].url.as_str(), l[0].preview.as_str()), ("Tokyo", 1, "/a/tokyo.mov", "/a/tokyo@2x.png"));
        assert_eq!((l[1].name.as_str(), l[1].category, l[1].preview.as_str()), ("Africa Night", 3, "/a/africa-big.png"));
        assert_eq!(from_lines(&to_lines(&l)), l);
        assert!(from_lines("AAAAAAAA-1\t9\tx\t/a\t/b\n..\\x\t1\tx\t/a\t/b\nAAAAAAAA-1\t1\tx\t/../a\t/b\n").is_empty());
    }

    #[test]
    fn only_apples_server_is_accepted() {
        assert_eq!(path_of("https://sylvan.apple.com/a/b.mov"), Some("/a/b.mov"));
        for bad in ["http://sylvan.apple.com/a", "https://sylvan.apple.com.evil.com/a", "https://sylvan.apple.com/a/../b", "https://sylvan.apple.com/a b", "https://sylvan.apple.com/a?b"] {
            assert_eq!(path_of(bad), None, "{bad}");
        }
    }

    /// Downloads the film named by WMD_FILM (an id from the kept list), the
    /// way Settings does. Used to put a film back.
    #[test]
    #[ignore]
    fn download_one_film() {
        let id = std::env::var("WMD_FILM").expect("WMD_FILM");
        let list = from_lines(&std::fs::read_to_string(dir().join("films.tsv")).unwrap());
        let film = list.into_iter().find(|f| f.id == id).expect("the film is in the list");
        let path = fetch(0, &film, &AtomicBool::new(false)).expect("downloaded");
        assert!(path.exists());
    }

    /// Needs the network: Apple's server passes the certificate check, the
    /// list is there, and a server with another root does not pass.
    #[test]
    #[ignore]
    fn apples_server_checks_out() {
        let web = Client::apple().expect("Apple's root");
        let tar = web.get(FILMS, 16 << 20).expect("the list");
        let tv = json::parse(std::str::from_utf8(from_tar(&tar, "entries.json").unwrap()).unwrap()).unwrap();
        let mac = json::parse(std::str::from_utf8(from_tar(&web.get(SMALL, 16 << 20).unwrap(), "entries.json").unwrap()).unwrap()).unwrap();
        let l = films(&tv, &mac);
        assert!(l.len() > 100, "{}", l.len());
        assert!(web.get(&l[0].preview, 4 << 20).is_some_and(|p| p.starts_with(b"\x89PNG")));
        // The start of a film, and going on from a later byte.
        let mut a = web.open(&l[0].url, 0).unwrap();
        assert_eq!(a.status, 200);
        assert!(a.length > 1 << 20);
        let mut buf = [0u8; 4096];
        assert!(a.read(&mut buf).unwrap() > 0);
        let b = web.open(&l[0].url, 1000).unwrap();
        assert_eq!((b.status, b.length), (206, a.length - 1000));
        // GitHub's certificate is fine, but it does not lead to Apple's root.
        let other = Client::new("raw.githubusercontent.com", web.root.clone()).unwrap();
        assert!(other.open("/crafter-station/Muelle/main/README.md", 0).is_none());
    }
}
