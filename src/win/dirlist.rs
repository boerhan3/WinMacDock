//! Folder contents for the file manager: read on a worker thread (a slow or
//! dead drive must never stall the Dock), sorted and filtered here, and
//! watched so the list follows changes made elsewhere.

use std::cmp::Ordering;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::util::{from_wide, wide};

/// A folder was read; `lParam` is a `Box<Listing>`.
pub const WM_APP_DIR: u32 = WM_APP + 18;
/// A watched folder changed; `wParam` is the serial given to `Watch::start`.
pub const WM_APP_DIR_CHANGED: u32 = WM_APP + 19;

/// The list of drives, as a place of its own.
pub const THIS_PC: &str = "pc:";
/// The Recycle Bin.
pub const TRASH: &str = "trash:";

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub name: String,
    pub lower: String,
    /// Full path. In the Recycle Bin: where the deleted file is kept.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
}

impl Item {
    fn new(name: String, path: String, dir: bool, size: u64, modified: Option<SystemTime>, hidden: bool) -> Self {
        Self { lower: name.to_lowercase(), name, path, dir, size, modified, hidden }
    }

    /// Lowercase extension without the dot ("" for folders and names without one).
    pub fn ext(&self) -> &str {
        if self.dir {
            return "";
        }
        match self.lower.rfind('.') {
            Some(i) if i > 0 => &self.lower[i + 1..],
            _ => "",
        }
    }

    /// What kind of thing this is, for the Kind column.
    pub fn kind(&self) -> String {
        match (self.dir, self.ext()) {
            (true, _) => "Folder".into(),
            (_, "") => "File".into(),
            (_, e) => format!("{} file", e.to_uppercase()),
        }
    }
}

pub struct Listing {
    pub serial: u32,
    pub dir: String,
    /// The folder as it is spelled on disk, when `dir` only differs in case
    /// (a path from the registry or an index is often all lower case).
    pub spelled: Option<String>,
    pub items: Result<Vec<Item>, String>,
}

/// Read `dir` on a thread and post the result to `main`.
pub fn list(main: HWND, serial: u32, dir: String) {
    let main = main.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let spelled = spelled(&dir);
        let items = read(spelled.as_deref().unwrap_or(&dir));
        let boxed = Box::into_raw(Box::new(Listing { serial, dir, spelled, items }));
        if PostMessageW(Some(HWND(main as *mut _)), WM_APP_DIR, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
        CoUninitialize();
    });
}

/// `dir` with the capitals it has on disk; None when that is no different, or
/// when the real path is another one (a junction, a mapped drive).
fn spelled(dir: &str) -> Option<String> {
    if dir == THIS_PC || dir == TRASH || dir.starts_with("\\\\") {
        return None;
    }
    let real = std::fs::canonicalize(dir).ok()?;
    let real = real.to_str()?.strip_prefix("\\\\?\\")?.to_string();
    (real != dir && real.eq_ignore_ascii_case(dir)).then_some(real)
}

/// The contents of a folder (or of one of the special places).
pub fn read(dir: &str) -> Result<Vec<Item>, String> {
    match dir {
        THIS_PC => Ok(drives()),
        TRASH => Ok(trash()),
        _ => read_folder(dir),
    }
}

fn read_folder(dir: &str) -> Result<Vec<Item>, String> {
    use std::os::windows::fs::MetadataExt;
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let attrs = meta.file_attributes();
        // What Windows itself keeps out of sight even with hidden files shown.
        if attrs & FILE_ATTRIBUTE_SYSTEM.0 != 0 && attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path().to_string_lossy().into_owned();
        let hidden = attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0;
        out.push(Item::new(name, path, meta.is_dir(), if meta.is_dir() { 0 } else { meta.len() }, meta.modified().ok(), hidden));
    }
    Ok(out)
}

/// Every drive with its label: "Windows (C:)".
fn drives() -> Vec<Item> {
    let mut out = Vec::new();
    unsafe {
        let mask = GetLogicalDrives();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = format!("{letter}:\\");
            let wroot = wide(&root);
            let kind = GetDriveTypeW(PCWSTR(wroot.as_ptr()));
            let mut label = [0u16; 128];
            let labelled = GetVolumeInformationW(PCWSTR(wroot.as_ptr()), Some(&mut label), None, None, None, None).is_ok();
            let label = if labelled { from_wide(&label) } else { String::new() };
            let label = match (label.is_empty(), kind) {
                (false, _) => label,
                (_, 2) => "Removable Disk".into(),
                (_, 4) => "Network Drive".into(),
                (_, 5) => "CD Drive".into(),
                _ => "Local Disk".into(),
            };
            let mut total = 0u64;
            let _ = GetDiskFreeSpaceExW(PCWSTR(wroot.as_ptr()), None, Some(&mut total), None);
            out.push(Item::new(format!("{label} ({letter}:)"), root, true, total, None, false));
        }
    }
    out
}

/// Every shell item in the Recycle Bin.
pub fn trash_shell_items() -> Vec<IShellItem> {
    let mut out = Vec::new();
    unsafe {
        let Ok(folder) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None) else { return out };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None::<&IBindCtx>, &BHID_EnumItems) else { return out };
        loop {
            let mut slot = [None];
            let mut fetched = 0u32;
            if items.Next(&mut slot, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = slot[0].take() else { break };
            out.push(item);
        }
    }
    out
}

/// A display string of a shell item.
pub fn shell_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe {
        let p: PWSTR = item.GetDisplayName(kind).ok()?;
        let s = from_wide(p.as_wide());
        CoTaskMemFree(Some(p.0 as *const _));
        Some(s)
    }
}

fn trash() -> Vec<Item> {
    trash_shell_items()
        .iter()
        .filter_map(|it| {
            // Windows may give the whole path the file was deleted from.
            let name = leaf(&shell_name(it, SIGDN_NORMALDISPLAY)?);
            let path = shell_name(it, SIGDN_FILESYSPATH)?;
            let meta = std::fs::metadata(&path).ok();
            let dir = meta.as_ref().is_some_and(|m| m.is_dir());
            let size = meta.as_ref().map_or(0, |m| if dir { 0 } else { m.len() });
            Some(Item::new(name, path, dir, size, meta.and_then(|m| m.modified().ok()), false))
        })
        .collect()
}

// ---- order ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortBy {
    Name,
    Date,
    Size,
    Kind,
}

/// Compare names the way people read them: no case, and "file2" before "file10".
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let number = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut n = 0u64;
                    while let Some(v) = it.peek().and_then(|c| c.to_digit(10)) {
                        n = n.saturating_mul(10).saturating_add(v as u64);
                        it.next();
                    }
                    n
                };
                match number(&mut x).cmp(&number(&mut y)) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
            (Some(c), Some(d)) => {
                match c.cmp(&d) {
                    Ordering::Equal => {}
                    other => return other,
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Which items to show and in what order: positions in `items`. Folders come
/// first; `query` (lowercase) keeps the names that contain it.
pub fn order(items: &[Item], by: SortBy, ascending: bool, show_hidden: bool, query: &str) -> Vec<usize> {
    let mut out: Vec<usize> = (0..items.len()).filter(|&i| (show_hidden || !items[i].hidden) && (query.is_empty() || items[i].lower.contains(query))).collect();
    out.sort_by(|&a, &b| {
        let (a, b) = (&items[a], &items[b]);
        let key = match by {
            SortBy::Name => Ordering::Equal,
            SortBy::Date => a.modified.cmp(&b.modified),
            SortBy::Size => a.size.cmp(&b.size),
            SortBy::Kind => a.ext().cmp(b.ext()),
        };
        let key = if ascending { key } else { key.reverse() };
        let name = natural_cmp(&a.lower, &b.lower);
        let name = if ascending || by != SortBy::Name { name } else { name.reverse() };
        b.dir.cmp(&a.dir).then(key).then(name)
    });
    out
}

// ---- text ----------------------------------------------------------------

/// A size as people say it: "0 bytes", "12 KB", "3.4 MB".
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v >= 100.0 || unit == 0 {
        format!("{:.0} {}", v, UNITS[unit])
    } else {
        format!("{:.1} {}", v, UNITS[unit])
    }
}

fn format_date(year: u16, month: u16, day: u16, hour: u16, minute: u16) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{day} {} {year}, {hour:02}:{minute:02}", MONTHS[(month.clamp(1, 12) - 1) as usize])
}

/// A file time in the user's time zone: "18 Dec 2026, 19:05".
pub fn date_text(t: SystemTime) -> String {
    let Ok(since) = t.duration_since(UNIX_EPOCH) else { return String::new() };
    // FILETIME counts 100-nanosecond steps from 1601.
    let ticks = (since.as_secs() + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
    }
    format_date(local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
}

/// A name based on `wanted` that `taken` does not hold yet: "Notes.txt",
/// "Notes 2.txt", "Notes 3.txt"…
pub fn free_name(wanted: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(wanted) {
        return wanted.to_string();
    }
    let (stem, ext) = match wanted.rfind('.') {
        Some(i) if i > 0 => wanted.split_at(i),
        _ => (wanted, ""),
    };
    (2..).map(|n| format!("{stem} {n}{ext}")).find(|n| !taken(n)).unwrap_or_default()
}

/// The folder a path is in, or None at the top of a drive.
pub fn parent(path: &str) -> Option<String> {
    let p = Path::new(path).parent()?.to_string_lossy().into_owned();
    (!p.is_empty()).then_some(p)
}

/// The last part of a path; a drive shows as "C:".
pub fn leaf(path: &str) -> String {
    match path {
        THIS_PC => "This PC".into(),
        TRASH => "Recycle Bin".into(),
        _ => {
            let trimmed = path.trim_end_matches(['\\', '/']);
            trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).to_string()
        }
    }
}

// ---- watching ------------------------------------------------------------

/// Tells `main` when anything in a folder changes, until dropped.
pub struct Watch {
    stop: isize,
}

impl Watch {
    pub fn start(main: HWND, serial: u32, dir: &str) -> Option<Self> {
        if dir == THIS_PC || dir == TRASH {
            return None;
        }
        unsafe {
            let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
            let change = FindFirstChangeNotificationW(&HSTRING::from(dir), false, filter).ok()?;
            let stop = CreateEventW(None, true, false, PCWSTR::null()).ok()?;
            let (main, change, stop_h) = (main.0 as isize, change.0 as isize, stop.0 as isize);
            std::thread::spawn(move || {
                let handles = [HANDLE(stop_h as *mut _), HANDLE(change as *mut _)];
                // The second handle signalled: something changed.
                while WaitForMultipleObjects(&handles, false, INFINITE).0 == WAIT_OBJECT_0.0 + 1 {
                    // A copy touches a folder many times; report once it settles.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    let _ = PostMessageW(Some(HWND(main as *mut _)), WM_APP_DIR_CHANGED, WPARAM(serial as usize), LPARAM(0));
                    if FindNextChangeNotification(handles[1]).is_err() {
                        break;
                    }
                }
                let _ = FindCloseChangeNotification(handles[1]);
                let _ = CloseHandle(handles[0]);
            });
            Some(Self { stop: stop_h })
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(HANDLE(self.stop as *mut _));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, dir: bool, size: u64, age: u64) -> Item {
        Item::new(name.into(), format!("C:\\t\\{name}"), dir, size, Some(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 - age)), name.starts_with('.'))
    }

    fn names(items: &[Item], order: &[usize]) -> Vec<String> {
        order.iter().map(|&i| items[i].name.clone()).collect()
    }

    #[test]
    fn names_sort_as_people_read_them() {
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("file10", "file10"), Ordering::Equal);
        assert_eq!(natural_cmp("a", "ab"), Ordering::Less);
        assert_eq!(natural_cmp("b1", "a2"), Ordering::Greater);
    }

    #[test]
    fn folders_first_then_by_the_chosen_column() {
        let items = vec![item("b.txt", false, 30, 5), item("Zeta", true, 0, 9), item("a10.png", false, 10, 1), item("a2.png", false, 20, 3), item(".git", true, 0, 2)];
        assert_eq!(names(&items, &order(&items, SortBy::Name, true, false, "")), ["Zeta", "a2.png", "a10.png", "b.txt"]);
        assert_eq!(names(&items, &order(&items, SortBy::Name, false, false, "")), ["Zeta", "b.txt", "a10.png", "a2.png"]);
        assert_eq!(names(&items, &order(&items, SortBy::Size, true, false, "")), ["Zeta", "a10.png", "a2.png", "b.txt"]);
        // Newest first.
        assert_eq!(names(&items, &order(&items, SortBy::Date, false, false, "")), ["Zeta", "a10.png", "a2.png", "b.txt"]);
        assert_eq!(names(&items, &order(&items, SortBy::Kind, true, false, "")), ["Zeta", "a2.png", "a10.png", "b.txt"]);
        // Hidden names appear only when asked for.
        assert_eq!(names(&items, &order(&items, SortBy::Name, true, true, "")), [".git", "Zeta", "a2.png", "a10.png", "b.txt"]);
    }

    #[test]
    fn a_query_keeps_matching_names() {
        let items = vec![item("Report.pdf", false, 1, 1), item("notes.txt", false, 1, 1), item("Reports", true, 0, 1)];
        assert_eq!(names(&items, &order(&items, SortBy::Name, true, false, "rep")), ["Reports", "Report.pdf"]);
        assert!(order(&items, SortBy::Name, true, false, "zzz").is_empty());
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let taken = ["New Folder", "New Folder 2", "Notes.txt"];
        let has = |n: &str| taken.iter().any(|t| t.eq_ignore_ascii_case(n));
        assert_eq!(free_name("Fresh", has), "Fresh");
        assert_eq!(free_name("New Folder", has), "New Folder 3");
        assert_eq!(free_name("Notes.txt", has), "Notes 2.txt");
        assert_eq!(free_name(".gitignore", |n| n == ".gitignore"), ".gitignore 2");
    }

    #[test]
    fn sizes_dates_and_kinds_read_well() {
        assert_eq!(size_text(0), "0 bytes");
        assert_eq!(size_text(1023), "1023 bytes");
        assert_eq!(size_text(1536), "2 KB");
        assert_eq!(size_text(5 * 1024 * 1024 + 300 * 1024), "5.3 MB");
        assert_eq!(size_text(250 * 1024 * 1024), "250 MB");
        assert_eq!(format_date(2026, 12, 18, 9, 5), "18 Dec 2026, 09:05");
        assert_eq!(item("photo.JPG", false, 1, 1).kind(), "JPG file");
        assert_eq!(item("Makefile", false, 1, 1).kind(), "File");
        assert_eq!(item("src", true, 0, 1).kind(), "Folder");
    }

    #[test]
    fn paths_know_their_parent_and_last_part() {
        assert_eq!(parent("C:\\Users\\me").as_deref(), Some("C:\\Users"));
        assert_eq!(parent("C:\\Users").as_deref(), Some("C:\\"));
        assert_eq!(parent("C:\\"), None);
        assert_eq!(leaf("C:\\Users\\me"), "me");
        assert_eq!(leaf("C:\\"), "C:");
        assert_eq!(leaf(THIS_PC), "This PC");
    }
}
