//! Current weather for the Dock's clock tile, from Open-Meteo (free, no key).
//! Only an approximate position is sent: the coordinates rounded to one
//! decimal (about 10 km). Nothing is fetched unless the tile is turned on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the main window when `current()` has something new.
pub const WM_APP_WEATHER: u32 = WM_APP + 16;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Sky {
    Clear,
    Partly,
    Cloudy,
    Fog,
    Rain,
    Snow,
    Storm,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Weather {
    /// Degrees Celsius.
    pub temp: f32,
    pub sky: Sky,
    pub day: bool,
}

impl Sky {
    /// From a WMO weather code.
    pub fn from_code(code: u32) -> Sky {
        match code {
            0 => Sky::Clear,
            1 | 2 => Sky::Partly,
            3 => Sky::Cloudy,
            45 | 48 => Sky::Fog,
            71..=77 | 85 | 86 => Sky::Snow,
            95..=99 => Sky::Storm,
            51..=67 | 80..=82 => Sky::Rain,
            _ => Sky::Cloudy,
        }
    }

    pub fn name(self, day: bool) -> &'static str {
        match self {
            Sky::Clear if day => "Sunny",
            Sky::Clear => "Clear",
            Sky::Partly => "Partly cloudy",
            Sky::Cloudy => "Cloudy",
            Sky::Fog => "Fog",
            Sky::Rain => "Rain",
            Sky::Snow => "Snow",
            Sky::Storm => "Thunderstorm",
        }
    }
}

static CURRENT: Mutex<Option<Weather>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// The last weather fetched, if any.
pub fn current() -> Option<Weather> {
    *CURRENT.lock().ok()?
}

/// Fetch the weather in the background. `fixed` is a position from the config
/// file; without it Windows is asked where the PC is (Settings > Privacy >
/// Location must allow desktop apps).
pub fn refresh(main: HWND, fixed: Option<(f64, f64)>) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let main = main.0 as isize;
    std::thread::spawn(move || {
        let result = fixed.or_else(locate).and_then(|(lat, lon)| fetch(lat, lon));
        if let Some(w) = result {
            if let Ok(mut c) = CURRENT.lock() {
                *c = Some(w);
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(main as *mut _)), WM_APP_WEATHER, WPARAM(0), LPARAM(0));
            }
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

/// Where the PC is, according to Windows.
fn locate() -> Option<(f64, f64)> {
    use windows::Devices::Geolocation::Geolocator;
    let pos = Geolocator::new().ok()?.GetGeopositionAsync().ok()?.get().ok()?;
    let p = pos.Coordinate().ok()?.Point().ok()?.Position().ok()?;
    Some((p.Latitude, p.Longitude))
}

fn fetch(lat: f64, lon: f64) -> Option<Weather> {
    // One decimal is about 10 km: enough for the weather, not for an address.
    let path = format!("/v1/forecast?latitude={lat:.1}&longitude={lon:.1}&current=temperature_2m,weather_code,is_day");
    let body = https_get("api.open-meteo.com", &path)?;
    parse(&body)
}

/// Read `"current":{…"temperature_2m":31.2,"weather_code":2,"is_day":1…}`.
pub fn parse(json: &str) -> Option<Weather> {
    // "current_units" comes first and has the same keys; skip to the values.
    let cur = &json[json.find("\"current\":")?..];
    let num = |key: &str| -> Option<f32> {
        let at = cur.find(&format!("\"{key}\":"))? + key.len() + 3;
        let rest = &cur[at..];
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')).unwrap_or(rest.len());
        rest[..end].parse().ok()
    };
    Some(Weather { temp: num("temperature_2m")?, sky: Sky::from_code(num("weather_code")? as u32), day: num("is_day")? != 0.0 })
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn https_get(host: &str, path: &str) -> Option<String> {
    unsafe {
        let session = Handle(WinHttpOpen(w!("WinMacDock"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
        if session.0.is_null() {
            return None;
        }
        let _ = WinHttpSetTimeouts(session.0, 8000, 8000, 8000, 8000);
        let conn = Handle(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0));
        if conn.0.is_null() {
            return None;
        }
        let req = Handle(WinHttpOpenRequest(conn.0, w!("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE));
        if req.0.is_null() {
            return None;
        }
        WinHttpSendRequest(req.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).ok()?;
        let mut body = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let mut got = 0u32;
            WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got).ok()?;
            if got == 0 || body.len() > 1 << 20 {
                break;
            }
            body.extend_from_slice(&buf[..got as usize]);
        }
        String::from_utf8(body).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_meteo() {
        let j = r#"{"latitude":-6.25,"current_units":{"time":"iso8601","temperature_2m":"°C","weather_code":"wmo code","is_day":""},"current":{"time":"2026-12-18T08:00","interval":900,"temperature_2m":-3.4,"weather_code":61,"is_day":1}}"#;
        assert_eq!(parse(j), Some(Weather { temp: -3.4, sky: Sky::Rain, day: true }));
        assert_eq!(parse("{}"), None);
    }

    /// Run by hand (uses the network): cargo test weather_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn weather_live() {
        // Greenwich, not anyone's home.
        println!("{:?}", fetch(51.5, 0.0));
    }
}
