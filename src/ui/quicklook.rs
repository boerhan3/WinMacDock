//! Quick Look: a look at a file without opening it (Space in the file
//! manager). Pictures are decoded and text files read on a thread; anything
//! else shows its icon and a few facts.

use windows::core::HSTRING;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::ui::widgets::Ui;
use crate::util::{rect, rgba};

/// A preview is ready; `lParam` is a `Box<Loaded>`.
pub const WM_APP_PREVIEW: u32 = WM_APP + 21;

const IMAGES: [&str; 10] = ["png", "jpg", "jpeg", "bmp", "gif", "tif", "tiff", "ico", "webp", "heic"];
/// How much of a text file is read.
const TEXT_BYTES: usize = 48 * 1024;
const TEXT_LINES: usize = 400;

pub enum Content {
    /// Premultiplied BGRA pixels.
    Image(u32, u32, Vec<u8>),
    Text(Vec<String>),
    Nothing,
}

pub struct Loaded {
    pub serial: u32,
    pub content: Content,
}

/// What is on show.
pub struct Quick {
    pub path: String,
    pub serial: u32,
    pub loading: bool,
    pub image: Option<(ID2D1Bitmap, f32, f32)>,
    pub text: Option<Vec<String>>,
}

/// Read `path` for a preview at most `max` pixels on a side; answers with a message.
pub fn load(main: HWND, serial: u32, path: String, ext: String, max: u32) {
    let main = main.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let content = if IMAGES.contains(&ext.as_str()) {
            image(&path, max).map_or(Content::Nothing, |(w, h, px)| Content::Image(w, h, px))
        } else {
            text(&path).map_or(Content::Nothing, Content::Text)
        };
        let boxed = Box::into_raw(Box::new(Loaded { serial, content }));
        if PostMessageW(Some(HWND(main as *mut _)), WM_APP_PREVIEW, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
        CoUninitialize();
    });
}

/// A picture, shrunk to fit `max`×`max`.
pub unsafe fn image(path: &str, max: u32) -> Option<(u32, u32, Vec<u8>)> {
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let dec = factory.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let (mut iw, mut ih) = (0u32, 0u32);
    frame.GetSize(&mut iw, &mut ih).ok()?;
    if iw == 0 || ih == 0 {
        return None;
    }
    let (w, h) = fit(iw, ih, max);
    let scaler = factory.CreateBitmapScaler().ok()?;
    scaler.Initialize(&frame, w, h, WICBitmapInterpolationModeFant).ok()?;
    let conv = factory.CreateFormatConverter().ok()?;
    conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    conv.CopyPixels(std::ptr::null(), w * 4, &mut buf).ok()?;
    Some((w, h, buf))
}

/// A size no larger than `max` on either side, in the picture's shape.
/// Small pictures stay as they are.
pub fn fit(w: u32, h: u32, max: u32) -> (u32, u32) {
    let k = (max as f32 / w.max(h).max(1) as f32).min(1.0);
    (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1))
}

/// The start of a file, if it reads as text.
fn text(path: &str) -> Option<Vec<String>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(TEXT_BYTES as u64).read_to_end(&mut buf).ok()?;
    lines(&buf)
}

/// Lines of text out of raw bytes; None for what is clearly not text.
pub fn lines(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let s = String::from_utf8_lossy(bytes);
    // Mostly unreadable: some other encoding or a binary file.
    if s.chars().filter(|&c| c == '\u{FFFD}').count() * 20 > s.chars().count() {
        return None;
    }
    Some(s.lines().take(TEXT_LINES).map(|l| l.replace('\t', "    ").chars().take(240).collect()).collect())
}

/// Draw the preview over `area` (the whole window).
pub fn draw(ui: &mut Ui, q: &Quick, name: &str, info: &str, icon: Option<&ID2D1Bitmap>, area: D2D_RECT_F) {
    let s = ui.s();
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    ui.cx.gfx.fill_rect(area, rgba(0.0, 0.0, 0.0, 0.35));
    let (w, h) = ((aw - 80.0 * s).min(900.0 * s).max(200.0 * s), (ah - 70.0 * s).min(640.0 * s).max(160.0 * s));
    let panel = rect(area.left + (aw - w) / 2.0, area.top + (ah - h) / 2.0, w, h);
    let bg = if ui.cx.dark { rgba(0.16, 0.16, 0.17, 1.0) } else { rgba(0.98, 0.98, 0.98, 1.0) };
    ui.cx.gfx.fill_rrect(panel, 12.0 * s, bg);
    let edge = ui.ink(0.14);
    ui.cx.gfx.stroke_rrect(panel, 12.0 * s, 1.0, edge);
    ui.label(name, 13.0, 600, rect(panel.left + 16.0 * s, panel.top, w - 32.0 * s, 38.0 * s), 0);
    ui.dim_label(info, 12.0, rect(panel.left + 16.0 * s, panel.bottom - 32.0 * s, w - 32.0 * s, 28.0 * s), 0);
    let body = rect(panel.left + 16.0 * s, panel.top + 38.0 * s, w - 32.0 * s, h - 74.0 * s);
    let (bw, bh) = (body.right - body.left, body.bottom - body.top);
    if let Some((bmp, iw, ih)) = &q.image {
        let k = (bw / iw).min(bh / ih).min(1.0);
        let (dw, dh) = (iw * k, ih * k);
        ui.cx.gfx.bitmap(bmp, rect(body.left + (bw - dw) / 2.0, body.top + (bh - dh) / 2.0, dw, dh), 1.0);
    } else if let Some(text) = &q.text {
        let page = if ui.cx.dark { rgba(0.11, 0.11, 0.12, 1.0) } else { rgba(1.0, 1.0, 1.0, 1.0) };
        ui.cx.gfx.fill_rrect(body, 6.0 * s, page);
        ui.cx.gfx.push_clip(body);
        let row = 17.0 * s;
        let ink = ui.ink(0.85);
        for (i, line) in text.iter().enumerate() {
            let y = body.top + 8.0 * s + i as f32 * row;
            if y > body.bottom {
                break;
            }
            ui.text(line, 12.0, 400, rect(body.left + 12.0 * s, y, bw - 24.0 * s, row), -1, ink);
        }
        ui.cx.gfx.pop_clip();
    } else {
        let side = (bh - 20.0 * s).min(160.0 * s).max(32.0 * s);
        let r = rect(body.left + (bw - side) / 2.0, body.top + (bh - side) / 2.0, side, side);
        match icon {
            Some(bmp) => ui.cx.gfx.bitmap(bmp, r, 1.0),
            None if q.loading => {}
            None => {
                let c = ui.ink(0.3);
                ui.glyph('\u{E7C3}', side * 0.6 / s, r, c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_shrink_to_fit_and_never_grow() {
        assert_eq!(fit(4000, 2000, 1000), (1000, 500));
        assert_eq!(fit(300, 900, 600), (200, 600));
        assert_eq!(fit(64, 48, 1000), (64, 48));
        assert_eq!(fit(5000, 1, 100), (100, 1));
    }

    #[test]
    fn text_is_told_from_binary() {
        assert_eq!(lines(b"one\r\ntwo\n\tthree"), Some(vec!["one".to_string(), "two".to_string(), "    three".to_string()]));
        assert_eq!(lines(b"MZ\x00\x03\x00"), None);
        assert_eq!(lines(b""), None);
        assert_eq!(lines(&[0xFF, 0xFE, 0xFD, 0xFC, b'a']), None);
    }
}
