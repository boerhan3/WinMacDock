//! Coming back after a shutdown that failed.
//!
//! Windows closes apps one by one while shutting down. If one of them refuses
//! (unsaved work, say), the session goes on, but the apps already closed stay
//! closed. Windows logs that failure, and a scheduled task started by the log
//! entry runs `winmacdock.exe --resume`. That starts WinMacDock again only if
//! the shutdown is what closed it, not if the user had quit it.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

use windows::Win32::System::SystemInformation::GetTickCount64;

use crate::util;

const TASK: &str = "WinMacDock Recovery";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Exists from the moment Windows ends our session until we next start.
fn marker() -> PathBuf {
    util::data_dir().join("session-ending")
}

pub fn session_ending() {
    let _ = std::fs::write(marker(), "");
}

pub fn started() {
    let _ = std::fs::remove_file(marker());
}

/// `--resume`: start again if a shutdown since the last boot closed us.
pub fn resume() {
    let Ok(ended) = std::fs::metadata(marker()).and_then(|m| m.modified()) else { return };
    let boot = SystemTime::now() - Duration::from_millis(unsafe { GetTickCount64() });
    if ended < boot {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        // Through Explorer, so we run like any app the user starts, not as
        // part of the task (low priority, time limit).
        util::log("the shutdown did not happen: starting again");
        let _ = Command::new("explorer.exe").arg(exe).spawn();
    }
}

fn schtasks(args: &[&str]) -> bool {
    match Command::new("schtasks.exe").args(args).creation_flags(CREATE_NO_WINDOW).output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            util::log(&format!("schtasks {}: {}", args[0], String::from_utf8_lossy(&o.stderr).trim()));
            false
        }
        Err(e) => {
            util::log(&format!("schtasks: {e}"));
            false
        }
    }
}

/// `--register-recovery` (run by the installer).
pub fn register() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.display().to_string().replace('&', "&amp;");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts WinMacDock again when Windows closed it for a shutdown that then failed.</Description></RegistrationInfo>
  <Triggers>
    <EventTrigger>
      <Subscription>&lt;QueryList&gt;&lt;Query Id="0" Path="System"&gt;&lt;Select Path="System"&gt;*[System[Provider[@Name='User32'] and EventID=1073]]&lt;/Select&gt;&lt;/Query&gt;&lt;/QueryList&gt;</Subscription>
      <Delay>PT3S</Delay>
    </EventTrigger>
  </Triggers>
  <Principals><Principal id="Author"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT1M</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>--resume</Arguments></Exec></Actions>
</Task>"#
    );
    let file = std::env::temp_dir().join("winmacdock-recovery.xml");
    let bytes: Vec<u8> = std::iter::once(0xFEFF).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    if std::fs::write(&file, bytes).is_err() {
        return false;
    }
    let ok = schtasks(&["/Create", "/F", "/TN", TASK, "/XML", &file.display().to_string()]);
    let _ = std::fs::remove_file(&file);
    ok
}

/// `--unregister-recovery` (run by the uninstaller).
pub fn unregister() {
    schtasks(&["/Delete", "/F", "/TN", TASK]);
    started();
}
