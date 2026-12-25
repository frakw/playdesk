//! Window capture with PrintWindow(PW_RENDERFULLCONTENT), which also works for GPU-rendered
//! windows and windows that are covered. Written as PNG, optionally cropped to a screen rect.

use anyhow::{Result, bail};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

const PW_RENDERFULLCONTENT: u32 = 2;

pub fn window_png(hwnd: HWND, crop: Option<[i32; 4]>, path: &str) -> Result<(u32, u32)> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r)?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            bail!("window has no area (minimized?)");
        }
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(dc, bmp.into());
        let ok = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        SelectObject(dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        if !ok || lines == 0 {
            bail!("PrintWindow failed");
        }
        // BGRA → RGBA, opaque
        for p in px.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255;
        }
        let (mut cx, mut cy, mut cw, mut ch) = (0, 0, w, h);
        if let Some([x, y, ew, eh]) = crop {
            cx = (x - r.left).clamp(0, w);
            cy = (y - r.top).clamp(0, h);
            cw = ew.min(w - cx).max(0);
            ch = eh.min(h - cy).max(0);
            if cw == 0 || ch == 0 {
                bail!("element is outside its window");
            }
        }
        let mut out = Vec::with_capacity((cw * ch * 4) as usize);
        for row in cy..cy + ch {
            let s = ((row * w + cx) * 4) as usize;
            out.extend_from_slice(&px[s..s + (cw * 4) as usize]);
        }
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut enc = png::Encoder::new(file, cw as u32, ch as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&out)?;
        Ok((cw as u32, ch as u32))
    }
}
