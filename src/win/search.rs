//! What Spotlight finds besides apps: files (through the Windows Search
//! index), Windows Settings pages, arithmetic and web searches.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

use windows::core::{w, Interface, GUID, HSTRING, IUnknown};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Search::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the main window when file results are ready (see `FileSearch::take`).
pub const WM_APP_FILES: u32 = WM_APP + 14;

#[derive(Clone)]
pub struct FileHit {
    pub name: String,
    pub path: String,
    pub folder: bool,
}

/// Searches files on a worker thread. Typing sends a query per key; only the
/// latest one, once typing pauses briefly, is run.
pub struct FileSearch {
    tx: Sender<(u32, String)>,
}

/// The newest finished search: its id and its results.
static DONE: Mutex<Option<(u32, Vec<FileHit>)>> = Mutex::new(None);

impl FileSearch {
    pub fn new(main: HWND) -> Self {
        let (tx, rx) = channel::<(u32, String)>();
        let main = main.0 as isize;
        std::thread::spawn(move || worker(rx, main));
        Self { tx }
    }

    /// Look for files matching `query`; `id` comes back with the results.
    pub fn find(&self, id: u32, query: &str) {
        let _ = self.tx.send((id, query.to_string()));
    }

    /// The results of the newest finished search, if not taken yet.
    pub fn take() -> Option<(u32, Vec<FileHit>)> {
        DONE.lock().ok()?.take()
    }
}

fn worker(rx: Receiver<(u32, String)>, main: isize) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // Opening the index takes a moment; do it before the first keystroke.
    let mut index = Index::open();
    while let Ok(mut job) = rx.recv() {
        // Wait for a pause in typing; keep only the newest query.
        loop {
            match rx.recv_timeout(Duration::from_millis(140)) {
                Ok(newer) => job = newer,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                Err(_) => return,
            }
        }
        let (id, query) = job;
        let hits = if query.trim().chars().count() >= 2 { find_files(&mut index, query.trim(), 8) } else { Vec::new() };
        // A newer query may have arrived during the search; it runs next.
        if let Ok(mut d) = DONE.lock() {
            *d = Some((id, hits));
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(main as *mut _)), WM_APP_FILES, WPARAM(0), LPARAM(0));
        }
    }
}

/// Percent-encode for a search-ms: or https: URL.
pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The Windows Search index (the one File Explorer's search box uses), opened
/// through its OLE DB provider. Opening it costs ~100 ms, so the worker keeps it.
struct Index {
    session: IDBCreateCommand,
}

const CLSID_MSDAINITIALIZE: GUID = GUID::from_u128(0x2206cdb0_19c1_11d1_89e0_00c04fd7a829);
const DBGUID_DEFAULT: GUID = GUID::from_u128(0xc8b521fb_5cf3_11ce_ade5_00aa0044773d);

/// One fetched row: the path column, bound as a wide string.
#[repr(C)]
struct Row {
    status: u32,
    len: usize,
    path: [u16; 1024],
}

impl Index {
    fn open() -> Option<Index> {
        unsafe {
            let init: IDataInitialize = CoCreateInstance(&CLSID_MSDAINITIALIZE, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut source: Option<IUnknown> = None;
            init.GetDataSource(
                None,
                CLSCTX_INPROC_SERVER.0,
                w!("Provider=Search.CollatorDSO;Extended Properties='Application=Windows';"),
                &IDBInitialize::IID,
                &mut source,
            )
            .ok()?;
            let db: IDBInitialize = source?.cast().ok()?;
            db.Initialize().ok()?;
            let session = db.cast::<IDBCreateSession>().ok()?.CreateSession(None, &IDBCreateCommand::IID).ok()?;
            Some(Index { session: session.cast().ok()? })
        }
    }

    /// Full paths of files and folders under `scope` whose names contain every
    /// word of `query`, newest first.
    fn find(&self, query: &str, scope: &str, max: usize) -> Option<Vec<String>> {
        let words: Vec<String> = query
            .split_whitespace()
            .map(|w| w.chars().filter(|c| !"'\"%_[]".contains(*c)).collect::<String>())
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() {
            return Some(Vec::new());
        }
        let names: Vec<String> = words.iter().map(|w| format!("System.FileName LIKE '%{w}%'")).collect();
        let sql = format!(
            "SELECT TOP {max} System.ItemPathDisplay FROM SYSTEMINDEX WHERE SCOPE='file:{}' AND {} \
             AND NOT System.ItemPathDisplay LIKE '%\\AppData\\%' AND NOT System.ItemPathDisplay LIKE '%\\.%\\%' \
             AND NOT System.ItemPathDisplay LIKE '%\\node_modules\\%' ORDER BY System.DateModified DESC",
            scope.replace('\'', ""),
            names.join(" AND ")
        );
        let mut out = Vec::new();
        unsafe {
            let cmd: ICommandText = self.session.CreateCommand(None, &ICommandText::IID).ok()?.cast().ok()?;
            cmd.SetCommandText(&DBGUID_DEFAULT, &HSTRING::from(sql)).ok()?;
            let mut rows: Option<IUnknown> = None;
            cmd.Execute(None, &IRowset::IID, None, None, Some(&mut rows)).ok()?;
            let rowset: IRowset = rows?.cast().ok()?;
            let accessor: IAccessor = rowset.cast().ok()?;
            let binding = DBBINDING {
                iOrdinal: 1,
                obValue: std::mem::offset_of!(Row, path),
                obLength: std::mem::offset_of!(Row, len),
                obStatus: std::mem::offset_of!(Row, status),
                dwPart: (DBPART_VALUE.0 | DBPART_LENGTH.0 | DBPART_STATUS.0) as u32,
                dwMemOwner: DBMEMOWNER_CLIENTOWNED.0 as u32,
                eParamIO: DBPARAMIO_NOTPARAM.0 as u32,
                cbMaxLen: std::mem::size_of::<[u16; 1024]>(),
                wType: DBTYPE_WSTR.0 as u16,
                ..Default::default()
            };
            let mut handle = HACCESSOR::default();
            accessor
                .CreateAccessor(DBACCESSOR_ROWDATA.0 as u32, 1, &binding, std::mem::size_of::<Row>(), &mut handle, None)
                .ok()?;
            let mut row: Box<Row> = Box::new(std::mem::zeroed());
            'fetch: loop {
                // windows-rs passes the slice's length as the row count and its
                // first element as the array the handles go into.
                let mut handles = [0usize; 8];
                let mut arg = [handles.as_mut_ptr(); 8];
                let mut got = 0usize;
                if rowset.GetNextRows(0, 0, &mut got, &mut arg).is_err() || got == 0 {
                    break;
                }
                for &h in &handles[..got] {
                    if rowset.GetData(h, handle, &mut *row as *mut Row as *mut _).is_ok() && row.status == 0 {
                        let n = (row.len / 2).min(row.path.len());
                        out.push(String::from_utf16_lossy(&row.path[..n]));
                    }
                }
                let _ = rowset.ReleaseRows(got, handles.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut());
                if out.len() >= max {
                    break 'fetch;
                }
            }
            let _ = accessor.ReleaseAccessor(handle, None);
        }
        Some(out)
    }
}

/// Files and folders in the user's profile whose names match, as `FileHit`s;
/// names that start with the query come first.
fn find_files(index: &mut Option<Index>, query: &str, max: usize) -> Vec<FileHit> {
    let profile = std::env::var("USERPROFILE").unwrap_or_default();
    if profile.is_empty() {
        return Vec::new();
    }
    if index.is_none() {
        *index = Index::open();
    }
    let Some(paths) = index.as_ref().and_then(|i| i.find(query, &profile, max)) else {
        // The index may have restarted; reopen it next time.
        *index = None;
        return Vec::new();
    };
    let lower = query.to_lowercase();
    let mut hits: Vec<FileHit> = paths
        .into_iter()
        .map(|path| {
            let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
            let folder = std::path::Path::new(&path).is_dir();
            FileHit { name, path, folder }
        })
        .collect();
    hits.sort_by_key(|h| !h.name.to_lowercase().starts_with(&lower));
    hits
}

// ---------------------------------------------------------- Windows Settings

/// Settings pages: name, other words people search for, URI.
pub const SETTINGS: &[(&str, &str, &str)] = &[
    ("Display", "screen resolution brightness scale monitor", "ms-settings:display"),
    ("Night light", "blue light warm", "ms-settings:nightlight"),
    ("Sound", "audio volume speaker output input", "ms-settings:sound"),
    ("Notifications", "alerts do not disturb", "ms-settings:notifications"),
    ("Focus", "do not disturb concentrate", "ms-settings:quiethours"),
    ("Power & battery", "battery saver sleep energy", "ms-settings:batterysaver"),
    ("Storage", "disk space cleanup drive", "ms-settings:storagesense"),
    ("Multitasking", "snap windows virtual desktops alt tab", "ms-settings:multitasking"),
    ("Clipboard", "copy paste history", "ms-settings:clipboard"),
    ("Remote Desktop", "rdp", "ms-settings:remotedesktop"),
    ("About", "pc name specs version windows edition", "ms-settings:about"),
    ("Bluetooth & devices", "bluetooth pair headphones", "ms-settings:bluetooth"),
    ("Printers & scanners", "printer scanner", "ms-settings:printers"),
    ("Mouse", "pointer cursor scroll", "ms-settings:mousetouchpad"),
    ("Touchpad", "trackpad gestures", "ms-settings:devices-touchpad"),
    ("Pen & Windows Ink", "stylus", "ms-settings:pen"),
    ("Camera", "webcam", "ms-settings:camera"),
    ("Wi-Fi", "wireless network wifi", "ms-settings:network-wifi"),
    ("Network & internet", "ethernet connection", "ms-settings:network-status"),
    ("VPN", "virtual private network", "ms-settings:network-vpn"),
    ("Mobile hotspot", "tethering share internet", "ms-settings:network-mobilehotspot"),
    ("Airplane mode", "flight", "ms-settings:network-airplanemode"),
    ("Proxy", "proxy server", "ms-settings:network-proxy"),
    ("Background", "wallpaper desktop picture", "ms-settings:personalization-background"),
    ("Colors", "dark mode light mode accent theme", "ms-settings:colors"),
    ("Themes", "theme", "ms-settings:themes"),
    ("Lock screen", "lockscreen", "ms-settings:lockscreen"),
    ("Fonts", "font typeface", "ms-settings:fonts"),
    ("Taskbar", "taskbar", "ms-settings:taskbar"),
    ("Installed apps", "uninstall programs remove apps", "ms-settings:appsfeatures"),
    ("Default apps", "open with browser default", "ms-settings:defaultapps"),
    ("Startup apps", "startup autostart boot", "ms-settings:startupapps"),
    ("Optional features", "features", "ms-settings:optionalfeatures"),
    ("Your info", "account profile picture", "ms-settings:yourinfo"),
    ("Sign-in options", "password pin windows hello fingerprint face", "ms-settings:signinoptions"),
    ("Email & accounts", "mail account", "ms-settings:emailandaccounts"),
    ("Date & time", "clock time zone", "ms-settings:dateandtime"),
    ("Language & region", "language region format", "ms-settings:regionlanguage"),
    ("Typing", "keyboard autocorrect spelling", "ms-settings:typing"),
    ("Speech", "voice dictation", "ms-settings:speech"),
    ("Gaming", "game mode xbox", "ms-settings:gaming-gamemode"),
    ("Accessibility", "ease of access text size magnifier narrator contrast", "ms-settings:easeofaccess"),
    ("Text size", "font size bigger", "ms-settings:easeofaccess-display"),
    ("Privacy & security", "permissions", "ms-settings:privacy"),
    ("Microphone privacy", "mic microphone access", "ms-settings:privacy-microphone"),
    ("Camera privacy", "webcam access", "ms-settings:privacy-webcam"),
    ("Location", "gps location", "ms-settings:privacy-location"),
    ("Windows Security", "antivirus defender firewall virus", "windowsdefender:"),
    ("Windows Update", "update upgrade patch", "ms-settings:windowsupdate"),
    ("Recovery", "reset reinstall restore", "ms-settings:recovery"),
    ("Troubleshoot", "fix problems", "ms-settings:troubleshoot"),
    ("Activation", "product key license", "ms-settings:activation"),
    ("Backup", "onedrive back up", "ms-settings:backup"),
];

/// Settings pages matching the query, best first.
pub fn settings(query: &str, max: usize) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.chars().count() < 2 {
        return Vec::new();
    }
    let mut scored: Vec<(i32, usize)> = SETTINGS
        .iter()
        .enumerate()
        .filter_map(|(i, (name, words, _))| {
            let by_name = crate::win::apps::score(&q, &name.to_lowercase());
            // A keyword counts only as a word start, and less than the name.
            let by_word = words.split(' ').any(|w| w.starts_with(&q)).then_some(300);
            by_name.filter(|&s| s >= 300).max(by_word).map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().take(max).map(|(_, i)| i).collect()
}

// --------------------------------------------------------------- calculator

/// The value of an arithmetic expression such as `12*(3+4)`, `2^10`,
/// `15% * 80`, `sqrt(2)` or `1,5 + 2` (comma as decimal point). `None` for
/// plain numbers and for anything that is not a complete expression.
pub fn calc(input: &str) -> Option<f64> {
    let s = input.trim().trim_end_matches('=').trim();
    let has_op = s.chars().any(|c| "+-*/^%×÷x(".contains(c)) || ["sqrt", "sin", "cos", "tan", "log", "ln", "abs", "pi"].iter().any(|f| s.contains(f));
    if s.is_empty() || !has_op {
        return None;
    }
    // A comma is a decimal point unless the expression already uses dots.
    let s = if s.contains('.') { s.replace(',', "") } else { s.replace(',', ".") };
    let s = s.replace('×', "*").replace('÷', "/");
    let mut p = Parser { s: s.as_bytes(), i: 0 };
    let v = p.expr()?;
    p.ws();
    (p.i == p.s.len() && v.is_finite()).then_some(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i] == b' ' {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.i).copied()
    }

    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        while let Some(c @ (b'+' | b'-')) = self.peek() {
            self.i += 1;
            let r = self.term()?;
            v = if c == b'+' { v + r } else { v - r };
        }
        Some(v)
    }

    fn term(&mut self) -> Option<f64> {
        let mut v = self.power()?;
        loop {
            match self.peek() {
                Some(c @ (b'*' | b'/' | b'x')) => {
                    self.i += 1;
                    let r = self.power()?;
                    v = if c == b'/' { v / r } else { v * r };
                }
                // Implicit multiplication: 2(3+4), 2pi
                Some(b'(') | Some(b'a'..=b'z') if self.s[self.i] != b'x' => v *= self.power()?,
                _ => return Some(v),
            }
        }
    }

    fn power(&mut self) -> Option<f64> {
        let base = self.unary()?;
        if self.peek() == Some(b'^') {
            self.i += 1;
            // Right-associative: 2^3^2 = 2^9
            return Some(base.powf(self.power()?));
        }
        Some(base)
    }

    fn unary(&mut self) -> Option<f64> {
        match self.peek()? {
            b'-' => {
                self.i += 1;
                Some(-self.unary()?)
            }
            b'+' => {
                self.i += 1;
                self.unary()
            }
            _ => {
                let v = self.atom()?;
                // A percent sign divides by 100.
                if self.peek() == Some(b'%') {
                    self.i += 1;
                    return Some(v / 100.0);
                }
                Some(v)
            }
        }
    }

    fn atom(&mut self) -> Option<f64> {
        match self.peek()? {
            b'(' => {
                self.i += 1;
                let v = self.expr()?;
                (self.peek() == Some(b')')).then(|| self.i += 1)?;
                Some(v)
            }
            b'0'..=b'9' | b'.' => {
                let start = self.i;
                while self.i < self.s.len() && (self.s[self.i].is_ascii_digit() || self.s[self.i] == b'.') {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok()
            }
            b'a'..=b'z' => {
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i].is_ascii_lowercase() {
                    self.i += 1;
                }
                let name = std::str::from_utf8(&self.s[start..self.i]).ok()?;
                match name {
                    "pi" => Some(std::f64::consts::PI),
                    "e" => Some(std::f64::consts::E),
                    _ => {
                        let f: fn(f64) -> f64 = match name {
                            "sqrt" => f64::sqrt,
                            "sin" => |d: f64| d.to_radians().sin(),
                            "cos" => |d: f64| d.to_radians().cos(),
                            "tan" => |d: f64| d.to_radians().tan(),
                            "log" => f64::log10,
                            "ln" => f64::ln,
                            "abs" => f64::abs,
                            _ => return None,
                        };
                        Some(f(self.atom()?))
                    }
                }
            }
            _ => None,
        }
    }
}

/// "3.5", "1,234,567", "0.333333333333" — at most 12 significant decimals, no trailing zeros.
pub fn format_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        let n = v as i64;
        let digits = n.unsigned_abs().to_string();
        let mut out = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        return if n < 0 { format!("-{out}") } else { out };
    }
    if v.abs() >= 1e15 || v.abs() < 1e-6 {
        return format!("{v:e}");
    }
    let s = format!("{v:.12}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        assert_eq!(calc("1+2*3"), Some(7.0));
        assert_eq!(calc("(1+2)*3"), Some(9.0));
        assert_eq!(calc("2^3^2"), Some(512.0));
        assert_eq!(calc("-3 + 5"), Some(2.0));
        assert_eq!(calc("15% * 80"), Some(12.0));
        assert_eq!(calc("1,5 + 2"), Some(3.5));
        assert_eq!(calc("2(3+4)"), Some(14.0));
        assert_eq!(calc("10 x 3"), Some(30.0));
        assert_eq!(calc("sqrt(16)"), Some(4.0));
        assert_eq!(calc("12 ="), None);
        assert_eq!(calc("42"), None);
        assert_eq!(calc("notepad"), None);
        assert_eq!(calc("1+"), None);
        assert_eq!(calc("1/0"), None);
    }

    #[test]
    fn numbers() {
        assert_eq!(format_number(1234567.0), "1,234,567");
        assert_eq!(format_number(3.5), "3.5");
        assert_eq!(format_number(1.0 / 3.0), "0.333333333333");
        assert_eq!(format_number(-12.0), "-12");
    }

    #[test]
    fn settings_match() {
        let i = settings("wifi", 3);
        assert_eq!(SETTINGS[i[0]].0, "Wi-Fi");
        let i = settings("wallpaper", 3);
        assert_eq!(SETTINGS[i[0]].0, "Background");
        assert!(settings("x", 3).is_empty());
    }
}

#[cfg(test)]
mod live {
    /// Run by hand: cargo test files_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn files_live() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut index = None;
        for q in ["readme", "github", "invoice", "pph", "read me"] {
            let t = std::time::Instant::now();
            let hits = super::find_files(&mut index, q, 8);
            println!("{q}: {} hits in {:?}", hits.len(), t.elapsed());
            for h in hits.iter().take(3) {
                println!("   {} {}", if h.folder { "D" } else { "F" }, h.path);
            }
        }
    }
}
