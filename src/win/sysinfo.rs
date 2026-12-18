//! Facts about the PC for the menu bar: load (CPU, memory, network), which
//! apps use the microphone or camera, the input language, "About This PC",
//! and ending apps that hang.

use std::time::Instant;

use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::LCIDToLocaleName;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::from_wide;
use crate::win::tracker;

// ------------------------------------------------------------- system load

/// CPU, memory and network use, measured between two calls.
pub struct Load {
    /// Percent of all cores busy.
    pub cpu: f32,
    /// Percent of physical memory in use.
    pub mem: u32,
    /// Bytes per second received / sent by the physical network adapters.
    pub down: f64,
    pub up: f64,
}

#[derive(Default)]
pub struct Meter {
    last: Option<(Instant, u64, u64, u64, u64)>,
}

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

/// Bytes received and sent so far by adapters that are real hardware and up
/// (virtual adapters for WSL, Docker or VPNs repeat the same traffic).
fn octets() -> (u64, u64) {
    let (mut rx, mut tx) = (0u64, 0u64);
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table).is_err() || table.is_null() {
            return (0, 0);
        }
        let n = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), n);
        for r in rows {
            let hardware = r.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
            if hardware && r.OperStatus == IfOperStatusUp && r.Type != 24 {
                rx += r.InOctets;
                tx += r.OutOctets;
            }
        }
        FreeMibTable(table as *const _);
    }
    (rx, tx)
}

impl Meter {
    /// A new measurement; the first call only sets the starting point.
    pub fn sample(&mut self) -> Option<Load> {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()? };
        let (idle, total) = (ft(idle), ft(kernel) + ft(user)); // kernel time includes idle time
        let (rx, tx) = octets();
        let now = Instant::now();
        let prev = self.last.replace((now, idle, total, rx, tx));
        let (at, idle0, total0, rx0, tx0) = prev?;
        let secs = now.duration_since(at).as_secs_f64().max(0.001);
        let dt = total.saturating_sub(total0).max(1);
        let cpu = 100.0 * (1.0 - idle.saturating_sub(idle0) as f32 / dt as f32);
        let mut ms = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        unsafe { GlobalMemoryStatusEx(&mut ms).ok()? };
        Some(Load {
            cpu: cpu.clamp(0.0, 100.0),
            mem: ms.dwMemoryLoad,
            down: rx.saturating_sub(rx0) as f64 / secs,
            up: tx.saturating_sub(tx0) as f64 / secs,
        })
    }
}

/// "840 KB/s", "1.2 MB/s".
pub fn rate(bps: f64) -> String {
    match bps {
        b if b < 1000.0 => format!("{:.0} B/s", b),
        b if b < 1_000_000.0 => format!("{:.0} KB/s", b / 1000.0),
        b if b < 10_000_000.0 => format!("{:.1} MB/s", b / 1_000_000.0),
        b => format!("{:.0} MB/s", b / 1_000_000.0),
    }
}

// ------------------------------------------------- microphone and camera

const CONSENT: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore");

/// Posted to the main window when an app starts or stops using the microphone or camera.
pub const WM_APP_PRIVACY: u32 = WM_APP + 13;

/// Names of the apps using the microphone and the camera right now.
/// Windows records each use with a start and a stop time; an app still in
/// the middle of one has a start time and no stop time.
pub fn in_use() -> (Vec<String>, Vec<String>) {
    (users("microphone"), users("webcam"))
}

fn users(capability: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(store) = open(HKEY_CURRENT_USER, &format!("{}\\{capability}", from_pcwstr(CONSENT))) else { return out };
    for name in subkeys(store) {
        if name == "NonPackaged" {
            if let Some(np) = open(store, "NonPackaged") {
                for app in subkeys(np) {
                    if active(np, &app) {
                        // "C:#Program Files#App#app.exe"
                        let exe = app.rsplit('#').next().unwrap_or(&app);
                        out.push(exe.trim_end_matches(".exe").trim_end_matches(".EXE").to_string());
                    }
                }
                close(np);
            }
        } else if active(store, &name) {
            // Package family name: "Microsoft.WindowsCamera_8wekyb3d8bbwe"
            let base = name.split('_').next().unwrap_or(&name);
            out.push(base.rsplit('.').next().unwrap_or(base).to_string());
        }
    }
    close(store);
    out.sort();
    out.dedup();
    out
}

fn active(key: HKEY, sub: &str) -> bool {
    let qword = |value: PCWSTR| -> u64 {
        let mut v = 0u64;
        let mut size = 8u32;
        let sub = HSTRING::from(sub);
        let ok = unsafe { RegGetValueW(key, &sub, value, RRF_RT_REG_QWORD, None, Some(&mut v as *mut _ as *mut _), Some(&mut size)) };
        if ok.is_ok() { v } else { 0 }
    };
    qword(w!("LastUsedTimeStart")) != 0 && qword(w!("LastUsedTimeStop")) == 0
}

/// Watch the consent store and post `WM_APP_PRIVACY` on every change (once per run).
pub fn watch_privacy(main: HWND) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let main = main.0 as isize;
    std::thread::spawn(move || unsafe {
        let Some(key) = open(HKEY_CURRENT_USER, &from_pcwstr(CONSENT)) else { return };
        let Ok(event) = CreateEventW(None, false, false, None) else { return };
        loop {
            if RegNotifyChangeKeyValue(key, true, REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET, Some(event), true).is_err() {
                break;
            }
            if WaitForSingleObject(event, INFINITE) != WAIT_OBJECT_0 {
                break;
            }
            // Several values change together; let them settle.
            std::thread::sleep(std::time::Duration::from_millis(150));
            if PostMessageW(Some(HWND(main as *mut _)), WM_APP_PRIVACY, WPARAM(0), LPARAM(0)).is_err() {
                break;
            }
        }
    });
}

fn from_pcwstr(p: PCWSTR) -> String {
    unsafe { p.to_string().unwrap_or_default() }
}

fn open(parent: HKEY, sub: &str) -> Option<HKEY> {
    let mut key = HKEY::default();
    let sub = HSTRING::from(sub);
    unsafe { RegOpenKeyExW(parent, &sub, Some(0), KEY_READ | KEY_NOTIFY, &mut key).is_ok().then_some(key) }
}

fn close(key: HKEY) {
    unsafe {
        let _ = RegCloseKey(key);
    }
}

fn subkeys(key: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let r = unsafe { RegEnumKeyExW(key, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None) };
        if r.is_err() {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

// ---------------------------------------------------------- input language

/// Short name of the keyboard language in the window in front ("EN", "ID"),
/// or `None` when only one is installed (nothing to switch between).
pub fn input_language(fg: HWND) -> Option<String> {
    unsafe {
        if GetKeyboardLayoutList(None) < 2 {
            return None;
        }
        let thread = GetWindowThreadProcessId(fg, None);
        let hkl = GetKeyboardLayout(thread);
        let hkl = if hkl.is_invalid() { GetKeyboardLayout(0) } else { hkl };
        let lang = (hkl.0 as usize & 0xFFFF) as u32;
        let mut buf = [0u16; 85];
        let n = LCIDToLocaleName(lang, Some(&mut buf), 0);
        if n <= 1 {
            return None;
        }
        let name = String::from_utf16_lossy(&buf[..n as usize - 1]);
        Some(name.split('-').next().unwrap_or(&name).to_uppercase())
    }
}

/// Switch the window in front to the next keyboard language.
pub fn next_input_language(fg: HWND) {
    const INPUTLANGCHANGE_FORWARD: usize = 2;
    unsafe {
        let _ = PostMessageW(Some(fg), WM_INPUTLANGCHANGEREQUEST, WPARAM(INPUTLANGCHANGE_FORWARD), LPARAM(HKL(1 as _).0 as isize));
    }
}

// ----------------------------------------------------------- About This PC

fn reg_text(root: HKEY, sub: PCWSTR, value: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    unsafe { RegGetValueW(root, sub, value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).ok().ok()? };
    Some(from_wide(&buf).trim().to_string()).filter(|s| !s.is_empty())
}

fn reg_dword(root: HKEY, sub: PCWSTR, value: PCWSTR) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe { RegGetValueW(root, sub, value, RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as *mut _), Some(&mut size)).ok().ok()? };
    Some(v)
}

/// "Intel(R) Core(TM) i5 CPU" -> "Intel Core i5": trademark marks only cost room.
fn tidy(name: &str) -> String {
    let mut n = name.to_string();
    for mark in ["(R)", "(r)", "(TM)", "(tm)", "®", "™"] {
        n = n.replace(mark, "");
    }
    n = n.replace(" CPU ", " ");
    n.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn gb(bytes: u64) -> String {
    let g = bytes as f64 / 1_073_741_824.0;
    if g >= 100.0 { format!("{:.0} GB", g) } else { format!("{:.1} GB", g) }
}

/// Name of the PC, then (label, value) rows: Windows, processor, memory, graphics, display, storage.
pub fn about(screen: (i32, i32), scale: f32) -> (String, Vec<(String, String)>) {
    let mut rows = Vec::new();
    let name = unsafe {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        GetComputerNameExW(ComputerNamePhysicalDnsHostname, Some(PWSTR(buf.as_mut_ptr())), &mut len).ok().map(|_| String::from_utf16_lossy(&buf[..len as usize])).unwrap_or_else(|| "This PC".into())
    };

    let nt = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let build: u32 = reg_text(HKEY_LOCAL_MACHINE, nt, w!("CurrentBuild")).and_then(|b| b.parse().ok()).unwrap_or(0);
    let mut product = reg_text(HKEY_LOCAL_MACHINE, nt, w!("ProductName")).unwrap_or_else(|| "Windows".into());
    if build >= 22000 {
        // Windows 11 still calls itself "Windows 10" here.
        product = product.replace("Windows 10", "Windows 11");
    }
    let version = reg_text(HKEY_LOCAL_MACHINE, nt, w!("DisplayVersion"));
    let ubr = reg_dword(HKEY_LOCAL_MACHINE, nt, w!("UBR"));
    let mut os = product;
    if let Some(v) = version {
        os.push_str(&format!(" {v}"));
    }
    if build > 0 {
        os.push_str(&format!(" (build {build}{})", ubr.map(|u| format!(".{u}")).unwrap_or_default()));
    }
    rows.push(("Windows".into(), os));

    if let Some(cpu) = reg_text(HKEY_LOCAL_MACHINE, w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"), w!("ProcessorNameString")) {
        let mut info = SYSTEM_INFO::default();
        unsafe { GetSystemInfo(&mut info) };
        let cpu = tidy(&cpu);
        rows.push(("Processor".into(), format!("{cpu} ({} threads)", info.dwNumberOfProcessors)));
    }

    let mut kb = 0u64;
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.is_ok() && kb > 0 {
        rows.push(("Memory".into(), format!("{:.0} GB", kb as f64 / 1_048_576.0)));
    }

    unsafe {
        if let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut gpus = Vec::new();
            let mut i = 0;
            while let Ok(a) = f.EnumAdapters1(i) {
                i += 1;
                if let Ok(d) = a.GetDesc1() {
                    let name = tidy(&from_wide(&d.Description));
                    if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 && !gpus.contains(&name) {
                        gpus.push(name);
                    }
                }
            }
            if !gpus.is_empty() {
                rows.push(("Graphics".into(), gpus.join(", ")));
            }
        }
    }

    rows.push(("Display".into(), format!("{} × {} at {:.0}%", screen.0, screen.1, scale * 100.0)));

    let (mut free, mut total) = (0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(w!("C:\\"), Some(&mut free), Some(&mut total), None) }.is_ok() && total > 0 {
        rows.push(("Storage".into(), format!("{} available of {}", gb(free), gb(total))));
    }
    (name, rows)
}

// --------------------------------------------------------------- Force Quit

/// The process behind a window. Store apps live in a frame window owned by
/// ApplicationFrameHost, which hosts all of them; the app is the frame's child.
pub fn app_pid(h: HWND) -> u32 {
    let pid = tracker::window_pid(h);
    let host = tracker::process_info(pid).0.is_some_and(|p| p.to_ascii_lowercase().ends_with("\\applicationframehost.exe"));
    if host {
        if let Ok(core) = unsafe { FindWindowExW(Some(h), None, w!("Windows.UI.Core.CoreWindow"), PCWSTR::null()) } {
            return tracker::window_pid(core);
        }
    }
    pid
}

pub fn is_hung(h: HWND) -> bool {
    unsafe { IsHungAppWindow(h).as_bool() }
}

/// End these processes at once (unsaved work is lost). Returns false when
/// one of them could not be ended, e.g. an app running as administrator.
pub fn force_quit(pids: &[u32]) -> bool {
    let mut ok = true;
    for &pid in pids {
        unsafe {
            match OpenProcess(PROCESS_TERMINATE, false, pid) {
                Ok(p) => {
                    ok &= TerminateProcess(p, 1).is_ok();
                    let _ = CloseHandle(p);
                }
                Err(_) => ok = false,
            }
        }
    }
    ok
}
