//! Changing files for the file manager. Windows' own engine does the work
//! (IFileOperation): it shows progress, asks about name clashes and sends
//! deleted files to the Recycle Bin. Each job runs on its own thread and
//! reports back with a message. Also here: files as a drag or on the clipboard.

use std::mem::ManuallyDrop;

use windows::core::{w, Interface, HSTRING, PCSTR, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::*;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, DestroyMenu, PostMessageW, SW_SHOWNORMAL, WM_APP};

use crate::win::dirlist::{self, free_name, leaf, parent};

/// A job finished; `lParam` is a `Box<Done>`.
pub const WM_APP_FSOP: u32 = WM_APP + 20;

/// One file on its way: (where it is, the folder it goes to, its name there).
pub type Transfer = (String, String, String);

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Copy(Vec<Transfer>),
    Move(Vec<Transfer>),
    /// To the Recycle Bin.
    Trash(Vec<String>),
    /// (path, new name)
    Rename(String, String),
    /// (folder to make it in, name)
    NewFolder(String, String),
    /// Out of the Recycle Bin, by where each file is kept in there.
    Restore(Vec<String>),
    /// Out of the Recycle Bin, by where each file was deleted from.
    Untrash(Vec<String>),
    EmptyTrash,
}

pub struct Done {
    pub op: Op,
    pub ok: bool,
}

pub fn join(dir: &str, name: &str) -> String {
    format!("{}\\{name}", dir.trim_end_matches(['\\', '/']))
}

impl Op {
    /// What takes this back, if anything does.
    pub fn undo(&self) -> Option<Op> {
        match self {
            Op::Copy(list) => Some(Op::Trash(list.iter().map(|(_, to, name)| join(to, name)).collect())),
            Op::Move(list) => Some(Op::Move(list.iter().filter_map(|(from, to, name)| Some((join(to, name), parent(from)?, leaf(from)))).collect())),
            Op::Trash(paths) => Some(Op::Untrash(paths.clone())),
            Op::Rename(path, name) => Some(Op::Rename(join(&parent(path)?, name), leaf(path))),
            Op::NewFolder(dir, name) => Some(Op::Trash(vec![join(dir, name)])),
            Op::Restore(_) | Op::Untrash(_) | Op::EmptyTrash => None,
        }
    }

    /// The paths that exist once this is done (to select them).
    pub fn results(&self) -> Vec<String> {
        match self {
            Op::Copy(list) | Op::Move(list) => list.iter().map(|(_, to, name)| join(to, name)).collect(),
            Op::Rename(path, name) => parent(path).map(|p| vec![join(&p, name)]).unwrap_or_default(),
            Op::NewFolder(dir, name) => vec![join(dir, name)],
            Op::Untrash(paths) => paths.clone(),
            _ => Vec::new(),
        }
    }
}

fn same_folder(a: &str, b: &str) -> bool {
    a.trim_end_matches(['\\', '/']).eq_ignore_ascii_case(b.trim_end_matches(['\\', '/']))
}

/// Plan copying `sources` into `dest`. A file copied into the folder it is
/// already in gets "copy" in its name; `taken` says which names `dest` holds.
pub fn plan_copy(sources: &[String], dest: &str, taken: impl Fn(&str) -> bool) -> Vec<Transfer> {
    let mut used: Vec<String> = Vec::new();
    sources
        .iter()
        .map(|src| {
            let name = leaf(src);
            let name = if parent(src).is_some_and(|p| same_folder(&p, dest)) {
                let copy = match name.rfind('.') {
                    Some(i) if i > 0 => format!("{} copy{}", &name[..i], &name[i..]),
                    _ => format!("{name} copy"),
                };
                free_name(&copy, |n| taken(n) || used.iter().any(|u| u.eq_ignore_ascii_case(n)))
            } else {
                name
            };
            used.push(name.clone());
            (src.clone(), dest.to_string(), name)
        })
        .collect()
}

/// Plan moving `sources` into `dest`: what is already there, or would land
/// inside itself, stays where it is.
pub fn plan_move(sources: &[String], dest: &str) -> Vec<Transfer> {
    let inside = |folder: &str| {
        let (d, f) = (dest.to_lowercase(), folder.trim_end_matches(['\\', '/']).to_lowercase());
        d == f || d.starts_with(&format!("{f}\\"))
    };
    sources.iter().filter(|src| !parent(src).is_some_and(|p| same_folder(&p, dest)) && !inside(src)).map(|src| (src.clone(), dest.to_string(), leaf(src))).collect()
}

/// Whether two paths are on the same drive (a drop there moves; elsewhere it copies).
pub fn same_drive(a: &str, b: &str) -> bool {
    let root = |p: &str| p.chars().take(2).collect::<String>().to_lowercase();
    root(a) == root(b)
}

/// Do `op` on a thread; `owner` is the window its progress and questions belong to.
pub fn run(main: HWND, owner: HWND, op: Op) {
    let (main, owner) = (main.0 as isize, owner.0 as isize);
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let owner = HWND(owner as *mut _);
        let ok = match perform(owner, &op) {
            Ok(ok) => ok,
            Err(e) => {
                crate::util::log(&format!("file operation {op:?}: {e}"));
                false
            }
        };
        let boxed = Box::into_raw(Box::new(Done { op, ok }));
        if PostMessageW(Some(HWND(main as *mut _)), WM_APP_FSOP, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
        CoUninitialize();
    });
}

unsafe fn shell_item(path: &str) -> windows::core::Result<IShellItem> {
    SHCreateItemFromParsingName(&HSTRING::from(path), None)
}

unsafe fn perform(owner: HWND, op: &Op) -> windows::core::Result<bool> {
    match op {
        Op::Restore(kept) => return Ok(restore(owner, |item| dirlist::shell_name(item, SIGDN_FILESYSPATH).is_some_and(|p| kept.iter().any(|k| k.eq_ignore_ascii_case(&p))), kept.len())),
        Op::Untrash(from) => {
            let wanted = |item: &IShellItem| original(item).is_some_and(|o| from.iter().any(|f| same_folder(f, &o)));
            return Ok(restore(owner, wanted, from.len()));
        }
        Op::EmptyTrash => return Ok(SHEmptyRecycleBinW(Some(owner), PCWSTR::null(), 0).is_ok()),
        _ => {}
    }
    let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
    fo.SetOwnerWindow(owner)?;
    let mut flags = FOF_ALLOWUNDO | FOFX_ADDUNDORECORD | FOF_NOCONFIRMMKDIR;
    match op {
        Op::Copy(list) => {
            for (from, to, name) in list {
                fo.CopyItem(&shell_item(from)?, &shell_item(to)?, &HSTRING::from(name.as_str()), None)?;
            }
        }
        Op::Move(list) => {
            for (from, to, name) in list {
                fo.MoveItem(&shell_item(from)?, &shell_item(to)?, &HSTRING::from(name.as_str()), None)?;
            }
        }
        Op::Trash(paths) => {
            // Like the Trash on a Mac: no question, it can be put back.
            flags |= FOF_NOCONFIRMATION | FOFX_RECYCLEONDELETE;
            for p in paths {
                fo.DeleteItem(&shell_item(p)?, None)?;
            }
        }
        Op::Rename(path, name) => fo.RenameItem(&shell_item(path)?, &HSTRING::from(name.as_str()), None)?,
        Op::NewFolder(dir, name) => fo.NewItem(&shell_item(dir)?, FILE_ATTRIBUTE_DIRECTORY.0, &HSTRING::from(name.as_str()), PCWSTR::null(), None)?,
        Op::Restore(_) | Op::Untrash(_) | Op::EmptyTrash => {}
    }
    fo.SetOperationFlags(flags)?;
    fo.PerformOperations()?;
    Ok(!fo.GetAnyOperationsAborted()?.as_bool())
}

/// The full path a Recycle Bin item had before it was deleted.
unsafe fn original(item: &IShellItem) -> Option<String> {
    let shown = dirlist::shell_name(item, SIGDN_NORMALDISPLAY)?;
    // With file extensions shown, Windows names the item by that very path.
    if shown.contains('\\') {
        return Some(shown);
    }
    Some(join(&deleted_from(item)?, &shown))
}

/// Where a Recycle Bin item was deleted from (its "Original Location").
unsafe fn deleted_from(item: &IShellItem) -> Option<String> {
    const KEY: PROPERTYKEY = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0x9b174b33_40ff_11d2_a27e_00c04fc30871), pid: 2 };
    let p = item.cast::<IShellItem2>().ok()?.GetString(&KEY).ok()?;
    let s = crate::util::from_wide(p.as_wide());
    CoTaskMemFree(Some(p.0 as *const _));
    Some(s)
}

/// Put back the Recycle Bin items that `wanted` picks. True when as many
/// as `expect` went back.
unsafe fn restore(owner: HWND, wanted: impl Fn(&IShellItem) -> bool, expect: usize) -> bool {
    let mut done = 0;
    for item in dirlist::trash_shell_items() {
        if done < expect && wanted(&item) && invoke(owner, &item, c"undelete") {
            done += 1;
        }
    }
    done == expect
}

/// Run one of a shell item's own menu commands.
unsafe fn invoke(owner: HWND, item: &IShellItem, verb: &std::ffi::CStr) -> bool {
    let Ok(menu) = item.BindToHandler::<_, IContextMenu>(None::<&IBindCtx>, &BHID_SFUIObject) else { return false };
    let Ok(popup) = CreatePopupMenu() else { return false };
    let _ = menu.QueryContextMenu(popup, 0, 1, 0x7FFF, CMF_NORMAL);
    let info = CMINVOKECOMMANDINFO { cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32, hwnd: owner, lpVerb: PCSTR(verb.as_ptr() as *const u8), nShow: SW_SHOWNORMAL.0, ..Default::default() };
    let ok = menu.InvokeCommand(&info).is_ok();
    let _ = DestroyMenu(popup);
    ok
}

/// The Properties window of a file or folder.
pub fn properties(owner: HWND, path: &str) {
    unsafe {
        let _ = SHObjectProperties(Some(owner), SHOP_FILEPATH, &HSTRING::from(path), PCWSTR::null());
    }
}

// ---- drag and clipboard ---------------------------------------------------

/// Files as other programs take them (Explorer, the Dock, an editor…).
unsafe fn data_object(paths: &[String]) -> Option<IDataObject> {
    let ids: Vec<*mut ITEMIDLIST> = paths.iter().map(|p| ILCreateFromPathW(&HSTRING::from(p.as_str()))).filter(|p| !p.is_null()).collect();
    let consts: Vec<*const ITEMIDLIST> = ids.iter().map(|p| *p as *const _).collect();
    let data = if consts.is_empty() { None } else { SHCreateShellItemArrayFromIDLists(&consts).ok().and_then(|a| a.BindToHandler::<_, IDataObject>(None::<&IBindCtx>, &BHID_DataObject).ok()) };
    for id in ids {
        ILFree(Some(id));
    }
    data
}

/// Drag `paths` out of `hwnd`; returns when the drag ends, with what was done.
pub fn drag(hwnd: HWND, paths: &[String]) -> DROPEFFECT {
    unsafe {
        let Some(data) = data_object(paths) else { return DROPEFFECT_NONE };
        SHDoDragDrop(Some(hwnd), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK).unwrap_or(DROPEFFECT_NONE)
    }
}

unsafe fn effect_format() -> FORMATETC {
    let cf = RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16;
    FORMATETC { cfFormat: cf, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

/// Put files on the clipboard, to copy or (`cut`) to move when pasted.
pub fn to_clipboard(paths: &[String], cut: bool) -> bool {
    unsafe {
        let Some(data) = data_object(paths) else { return false };
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, 4) {
            let p = GlobalLock(mem) as *mut u32;
            if !p.is_null() {
                *p = if cut { DROPEFFECT_MOVE.0 } else { DROPEFFECT_COPY.0 };
                let _ = GlobalUnlock(mem);
                let medium = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: mem }, pUnkForRelease: ManuallyDrop::new(None) };
                let _ = data.SetData(&effect_format(), &medium, true);
            }
        }
        // Flushing leaves the data there after this program closes.
        OleSetClipboard(&data).is_ok() && OleFlushClipboard().is_ok()
    }
}

/// The files on the clipboard, and whether pasting should move them.
pub fn from_clipboard() -> Option<(Vec<String>, bool)> {
    unsafe {
        let data = OleGetClipboard().ok()?;
        let files = crate::win::droptarget::files(&data);
        if files.is_empty() {
            return None;
        }
        let mut cut = false;
        if let Ok(mut medium) = data.GetData(&effect_format()) {
            let p = GlobalLock(medium.u.hGlobal) as *const u32;
            if !p.is_null() {
                cut = *p & DROPEFFECT_MOVE.0 != 0;
                let _ = GlobalUnlock(medium.u.hGlobal);
            }
            ReleaseStgMedium(&mut medium);
        }
        Some((files, cut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn copying_into_the_same_folder_makes_a_copy_name() {
        let taken = |n: &str| ["a.txt", "a copy.txt", "Docs"].iter().any(|t| t.eq_ignore_ascii_case(n));
        let plan = plan_copy(&s(&["C:\\t\\a.txt", "C:\\t\\Docs", "C:\\other\\b.txt"]), "C:\\t", taken);
        assert_eq!(plan[0], ("C:\\t\\a.txt".into(), "C:\\t".into(), "a copy 2.txt".into()));
        assert_eq!(plan[1].2, "Docs copy");
        // From elsewhere the name stays; Windows asks if it clashes.
        assert_eq!(plan[2].2, "b.txt");
    }

    #[test]
    fn two_copies_in_one_go_do_not_share_a_name() {
        let plan = plan_copy(&s(&["C:\\t\\a.txt", "C:\\t\\a.txt"]), "C:\\t\\", |n| n == "a.txt");
        assert_eq!((plan[0].2.as_str(), plan[1].2.as_str()), ("a copy.txt", "a copy 2.txt"));
    }

    #[test]
    fn moving_skips_what_is_there_or_would_land_in_itself() {
        let plan = plan_move(&s(&["C:\\t\\a.txt", "C:\\x\\b.txt", "C:\\t", "C:\\T\\Sub"]), "C:\\t\\sub");
        assert_eq!(plan, vec![("C:\\t\\a.txt".to_string(), "C:\\t\\sub".to_string(), "a.txt".to_string()), ("C:\\x\\b.txt".into(), "C:\\t\\sub".into(), "b.txt".into())]);
        assert!(plan_move(&s(&["C:\\t\\a.txt"]), "C:\\t").is_empty());
    }

    #[test]
    fn every_change_knows_its_way_back() {
        let copy = Op::Copy(vec![("C:\\a\\f.txt".into(), "C:\\b".into(), "f.txt".into())]);
        assert_eq!(copy.undo(), Some(Op::Trash(s(&["C:\\b\\f.txt"]))));
        assert_eq!(copy.results(), s(&["C:\\b\\f.txt"]));
        let mv = Op::Move(vec![("C:\\a\\f.txt".into(), "C:\\b".into(), "f.txt".into())]);
        assert_eq!(mv.undo(), Some(Op::Move(vec![("C:\\b\\f.txt".into(), "C:\\a".into(), "f.txt".into())])));
        assert_eq!(Op::Rename("C:\\a\\old.txt".into(), "new.txt".into()).undo(), Some(Op::Rename("C:\\a\\new.txt".into(), "old.txt".into())));
        assert_eq!(Op::NewFolder("C:\\a".into(), "New Folder".into()).undo(), Some(Op::Trash(s(&["C:\\a\\New Folder"]))));
        assert_eq!(Op::Trash(s(&["C:\\a\\f.txt"])).undo(), Some(Op::Untrash(s(&["C:\\a\\f.txt"]))));
        assert_eq!(Op::EmptyTrash.undo(), None);
    }

    #[test]
    fn drives_are_told_apart() {
        assert!(same_drive("C:\\a", "c:\\b\\c"));
        assert!(!same_drive("C:\\a", "D:\\a"));
    }
}
