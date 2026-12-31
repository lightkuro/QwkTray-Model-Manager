//! Tray icons drawn at run time for the "color" and "pie" styles (the "dot" style uses the prebuilt PNGs).
//! Layers per size come from tools/make_assets.py as raw bytes: the bare tile (RGBA) and the logo (alpha).

#[cfg(windows)]
use windows_sys::Win32::Graphics::Gdi::*;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

macro_rules! layers {
    ($($px:literal),*) => {
        static LAYERS: &[(i32, &[u8], &[u8])] = &[
            $(($px, include_bytes!(concat!("../assets/layer-tile-", $px, ".rgba")), include_bytes!(concat!("../assets/layer-glyph-", $px, ".a")))),*
        ];
    };
}
layers!(16, 20, 24, 28, 32, 40, 48, 64);

/// The logo's own light grey (FACE in tools/make_assets.py).
const FACE: [f32; 3] = [216., 210., 232.];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Dot,
    Color,
    Pie,
}

impl Style {
    pub fn parse(s: &str) -> Style {
        match s {
            "color" => Style::Color,
            "pie" => Style::Pie,
            _ => Style::Dot,
        }
    }
}

/// `status`: ready | idle | busy | down | error. `fraction`: what the pie shows (0..1).
/// Returns the size actually drawn and straight-alpha RGBA.
pub fn draw(style: Style, status: &str, fraction: f32, want: i32) -> (i32, Vec<u8>) {
    let &(px, tile, glyph) = LAYERS.iter().find(|(s, _, _)| *s >= want).unwrap_or(&LAYERS[LAYERS.len() - 1]);
    let n = px as usize;
    let mut out = tile.to_vec();
    if status == "down" {
        for p in out.chunks_mut(4) {
            let l = (p[0] as f32 * 0.3 + p[1] as f32 * 0.59 + p[2] as f32 * 0.11) * 0.75 + 30.0;
            for c in &mut p[..3] {
                *c = l.min(255.0) as u8;
            }
        }
    }
    let status_rgb: [f32; 3] = match status {
        "ready" => [52., 211., 153.],
        "busy" => [251., 191., 36.],
        "error" => [248., 113., 113.],
        "down" => [200., 204., 214.],
        _ => FACE, // idle: the plain logo
    };
    let c = (n as f32 - 1.0) / 2.0;
    let sweep = fraction.clamp(0.0, 1.0) * std::f32::consts::TAU;
    for i in 0..n * n {
        let a = glyph[i] as f32 / 255.0;
        if a <= 0.0 {
            continue;
        }
        let (rgb, alpha) = match style {
            Style::Color | Style::Dot => (status_rgb, a),
            Style::Pie => {
                let (x, y) = ((i % n) as f32 - c, (i / n) as f32 - c);
                let mut ang = x.atan2(-y); // clockwise from 12 o'clock
                if ang < 0.0 {
                    ang += std::f32::consts::TAU;
                }
                let r = (x * x + y * y).sqrt().max(1.0);
                let lit = ((sweep - ang) * r + 0.5).clamp(0.0, 1.0); // soft edge, about a pixel wide
                let on: [f32; 3] = match status {
                    "busy" | "error" => status_rgb,
                    "down" => [215., 218., 226.],
                    _ => FACE,
                };
                let dim = 0.32;
                (on, a * (dim + (1.0 - dim) * lit))
            }
        };
        let p = &mut out[i * 4..i * 4 + 4];
        for k in 0..3 {
            p[k] = (p[k] as f32 * (1.0 - alpha) + rgb[k] * alpha).round() as u8;
        }
    }
    (px, out)
}

#[cfg(unix)]
pub fn hicon(px: i32, rgba: &[u8]) -> crate::tray::HICON {
    vec![crate::tray::from_rgba(px, rgba)]
}

#[cfg(windows)]
pub fn hicon(px: i32, rgba: &[u8]) -> HICON {
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = px;
        bi.bmiHeader.biHeight = -px; // top-down
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB;
        let dc = GetDC(std::ptr::null_mut());
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        ReleaseDC(std::ptr::null_mut(), dc);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, rgba.len());
        for (d, s) in dst.chunks_mut(4).zip(rgba.chunks(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
        let mask = CreateBitmap(px, px, 1, 1, std::ptr::null());
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color as _);
        DeleteObject(mask as _);
        icon
    }
}

pub fn preview(style: Style, status: &str, fraction: f32) -> slint::Image {
    let (px, rgba) = draw(style, status, fraction, 64);
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(px as u32, px as u32);
    buf.make_mut_bytes().copy_from_slice(&rgba);
    slint::Image::from_rgba8(buf)
}
