use std::mem::size_of;
use std::ptr::copy_nonoverlapping;
use std::thread;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
use windows::Win32::System::Ole::CF_DIB;

struct OpenClipboardGuard;

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

pub fn set_image_rgba(rgba: &[u8], w: u32, h: u32, png: &[u8]) -> Result<(), String> {
    if w == 0 || h == 0 || rgba.len() < (w as usize).saturating_mul(h as usize).saturating_mul(4) {
        return Err("image data is invalid".into());
    }

    unsafe {
        let _guard = open_clipboard_retry()?;
        EmptyClipboard().map_err(|e| format!("empty clipboard failed: {e}"))?;

        let png_ok = if png.is_empty() {
            false
        } else {
            let png_format = RegisterClipboardFormatW(w!("PNG"));
            png_format != 0 && set_global_clipboard_data(png_format, png).is_ok()
        };

        let dib = encode_cf_dib(rgba, w, h);
        let dib_ok = set_global_clipboard_data(CF_DIB.0 as u32, &dib).is_ok();

        if png_ok || dib_ok {
            Ok(())
        } else {
            Err("set image clipboard formats failed".into())
        }
    }
}

unsafe fn open_clipboard_retry() -> Result<OpenClipboardGuard, String> {
    let mut last = None;
    for _ in 0..12 {
        match OpenClipboard(None) {
            Ok(()) => return Ok(OpenClipboardGuard),
            Err(e) => {
                last = Some(e);
                thread::sleep(Duration::from_millis(8));
            }
        }
    }
    Err(format!(
        "open clipboard failed: {}",
        last.map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    ))
}

unsafe fn set_global_clipboard_data(format: u32, data: &[u8]) -> Result<(), String> {
    let hglobal = GlobalAlloc(GHND, data.len()).map_err(|e| format!("GlobalAlloc failed: {e}"))?;
    let ptr = GlobalLock(hglobal) as *mut u8;
    if ptr.is_null() {
        let _ = GlobalFree(Some(hglobal));
        return Err("GlobalLock failed".into());
    }

    copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    let _ = GlobalUnlock(hglobal);

    match SetClipboardData(format, Some(HANDLE(hglobal.0))) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = GlobalFree(Some(HGLOBAL(hglobal.0)));
            Err(format!("SetClipboardData failed: {e}"))
        }
    }
}

fn encode_cf_dib(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: 0,
        biSizeImage: w.saturating_mul(h).saturating_mul(4),
        ..Default::default()
    };

    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            (&header as *const BITMAPINFOHEADER).cast::<u8>(),
            size_of::<BITMAPINFOHEADER>(),
        )
    };
    let row_len = w as usize * 4;
    let mut out = Vec::with_capacity(header_bytes.len() + row_len * h as usize);
    out.extend_from_slice(header_bytes);

    for y in (0..h as usize).rev() {
        let row = &rgba[y * row_len..(y + 1) * row_len];
        for px in row.chunks_exact(4) {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }

    out
}
