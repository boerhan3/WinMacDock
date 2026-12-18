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

/// wParam: DND_OVER (lParam = screen point) / DND_LEAVE / DND_DROP (lParam =
/// `*mut Dropped`, owned by the receiver). The result is a DROPEFFECT.
pub const WM_APP_DND: u32 = WM_APP + 15;
pub const DND_OVER: usize = 0;
pub const DND_LEAVE: usize = 1;
pub const DND_DROP: usize = 2;

pub struct Dropped {
    /// Screen x of the drop.
    pub x: i32,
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

fn files(data: &IDataObject) -> Vec<String> {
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

fn pack(pt: &POINTL) -> LPARAM {
    LPARAM(((pt.y as u32 as u64) << 32 | pt.x as u32 as u64) as isize)
}

pub fn unpack(lp: LPARAM) -> (i32, i32) {
    let v = lp.0 as u64;
    (v as u32 as i32, (v >> 32) as u32 as i32)
}

impl Target {
    fn ask(&self, what: usize, lp: LPARAM) -> DROPEFFECT {
        unsafe { DROPEFFECT(SendMessageW(self.hwnd, WM_APP_DND, Some(WPARAM(what)), Some(lp)).0 as u32) }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let ok = data.as_ref().is_some_and(has_files);
        unsafe { *effect = if ok { self.ask(DND_OVER, pack(pt)) } else { DROPEFFECT_NONE } };
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = self.ask(DND_OVER, pack(pt)) };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.ask(DND_LEAVE, LPARAM(0));
        Ok(())
    }

    fn Drop(&self, data: Ref<'_, IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = data.as_ref().map(files).unwrap_or_default();
        let result = if files.is_empty() {
            self.ask(DND_LEAVE, LPARAM(0));
            DROPEFFECT_NONE
        } else {
            let b = Box::into_raw(Box::new(Dropped { x: pt.x, files }));
            self.ask(DND_DROP, LPARAM(b as isize))
        };
        unsafe { *effect = result };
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
