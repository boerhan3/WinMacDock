//! Files dragged from File Explorer (or anywhere) onto the Dock. The OLE
//! callbacks run on the UI thread, so they hand each event straight to the
//! window with SendMessage and use its answer as the drop effect.

use windows::core::{implement, Ref, Result};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_APP};

/// wParam: DND_OVER (lParam = screen point, see `unpack`) / DND_LEAVE / DND_DROP (lParam =
/// `*mut Dropped`, owned by the receiver). The result is a DROPEFFECT.
pub const WM_APP_DND: u32 = WM_APP + 15;
pub const DND_OVER: usize = 0;
pub const DND_LEAVE: usize = 1;
pub const DND_DROP: usize = 2;

/// A screen point in an LPARAM (both halves may be negative).
fn pack(x: i32, y: i32) -> LPARAM {
    LPARAM(((y as i64) << 32 | x as u32 as i64) as isize)
}

pub fn unpack(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i32, (lp.0 as i64 >> 32) as i32)
}

pub struct Dropped {
    /// Where on the screen the drop is.
    pub x: i32,
    pub y: i32,
    pub files: Vec<String>,
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
}

fn hdrop_format() -> FORMATETC {
    FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

fn has_files(data: &IDataObject) -> bool {
    unsafe { data.QueryGetData(&hdrop_format()) == S_OK }
}

/// The files a data object carries (a drag, or the clipboard).
pub fn files(data: &IDataObject) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(mut medium) = data.GetData(&hdrop_format()) else { return out };
        let drop = HDROP(medium.u.hGlobal.0);
        let n = DragQueryFileW(drop, u32::MAX, None);
        for i in 0..n {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, Some(&mut buf));
            out.push(String::from_utf16_lossy(&buf[..len]));
        }
        ReleaseStgMedium(&mut medium);
    }
    out
}

/// The files of the drag that is over one of our windows right now.
static DRAGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// What is being dragged over us (empty when nothing is).
pub fn dragged() -> Vec<String> {
    DRAGGED.lock().map(|d| d.clone()).unwrap_or_default()
}

fn set_dragged(files: Vec<String>) {
    if let Ok(mut d) = DRAGGED.lock() {
        *d = files;
    }
}

impl Target {
    fn ask(&self, what: usize, lp: LPARAM) -> DROPEFFECT {
        unsafe { DROPEFFECT(SendMessageW(self.hwnd, WM_APP_DND, Some(WPARAM(what)), Some(lp)).0 as u32) }
    }
}

/// Our answer, within what the source allows: a link it does not offer
/// becomes a copy (either way the source keeps its file), or the drop
/// would be refused.
fn fit(answer: DROPEFFECT, allowed: DROPEFFECT) -> DROPEFFECT {
    if answer == DROPEFFECT_LINK && (allowed & DROPEFFECT_LINK).0 == 0 && (allowed & DROPEFFECT_COPY).0 != 0 {
        DROPEFFECT_COPY
    } else {
        answer
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let ok = data.as_ref().is_some_and(has_files);
        set_dragged(if ok { data.as_ref().map(files).unwrap_or_default() } else { Vec::new() });
        unsafe { *effect = if ok { fit(self.ask(DND_OVER, pack(pt.x, pt.y)), *effect) } else { DROPEFFECT_NONE } };
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = fit(self.ask(DND_OVER, pack(pt.x, pt.y)), *effect) };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        set_dragged(Vec::new());
        self.ask(DND_LEAVE, LPARAM(0));
        Ok(())
    }

    fn Drop(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().map(files).unwrap_or_default();
        set_dragged(Vec::new());
        let result = if files.is_empty() {
            self.ask(DND_LEAVE, LPARAM(0));
            DROPEFFECT_NONE
        } else {
            let b = Box::into_raw(Box::new(Dropped { x: pt.x, y: pt.y, files }));
            self.ask(DND_DROP, LPARAM(b as isize))
        };
        unsafe { *effect = fit(result, *effect) };
        Ok(())
    }
}

/// Accept dropped files on `hwnd`; events go to `to`.
pub fn register(hwnd: HWND, to: HWND) {
    unsafe {
        let _ = OleInitialize(None);
        let t: IDropTarget = Target { hwnd: to }.into();
        if let Err(e) = RegisterDragDrop(hwnd, &t) {
            crate::util::log(&format!("RegisterDragDrop: {e}"));
        }
    }
}

pub fn unregister(hwnd: HWND) {
    unsafe {
        let _ = RevokeDragDrop(hwnd);
    }
}
