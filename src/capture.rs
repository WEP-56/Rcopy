use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
    GetDIBits, GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, CAPTUREBLT, DIB_RGB_COLORS, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// 一帧冻结的屏幕截图（BGRA，自上而下），物理像素坐标
pub struct Shot {
    pub bgra: Vec<u8>,
    pub w: i32,
    pub h: i32,
    /// 截图区域左上角在虚拟屏幕中的位置
    pub origin_x: i32,
    pub origin_y: i32,
}

impl Shot {
    /// 取 (x, y) 处像素 (r, g, b)，越界返回 None
    pub fn pixel(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return None;
        }
        let i = ((y * self.w + x) * 4) as usize;
        Some((self.bgra[i + 2], self.bgra[i + 1], self.bgra[i]))
    }

    /// 裁剪子区域，返回 BGRA 缓冲
    pub fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> (Vec<u8>, i32, i32) {
        let x0 = x.clamp(0, self.w);
        let y0 = y.clamp(0, self.h);
        let x1 = (x + w).clamp(0, self.w);
        let y1 = (y + h).clamp(0, self.h);
        let (cw, ch) = ((x1 - x0).max(0), (y1 - y0).max(0));
        let mut out = Vec::with_capacity((cw * ch * 4) as usize);
        for row in y0..y1 {
            let start = ((row * self.w + x0) * 4) as usize;
            out.extend_from_slice(&self.bgra[start..start + (cw * 4) as usize]);
        }
        (out, cw, ch)
    }

    /// 转为 RGBA（用于 Slint 显示）
    pub fn to_rgba(&self) -> Vec<u8> {
        bgra_to_rgba(&self.bgra)
    }
}

pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut out = bgra.to_vec();
    for px in out.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    out
}

/// 截取光标所在显示器的一帧画面
pub fn capture_monitor_at_cursor() -> Option<Shot> {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let x = mi.rcMonitor.left;
        let y = mi.rcMonitor.top;
        let w = mi.rcMonitor.right - x;
        let h = mi.rcMonitor.bottom - y;
        if w <= 0 || h <= 0 {
            return None;
        }

        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let hbm = CreateCompatibleBitmap(sdc, w, h);
        let old = SelectObject(mdc, hbm.into());

        let ok = BitBlt(mdc, 0, 0, w, h, Some(sdc), x, y, SRCCOPY | CAPTUREBLT).is_ok();

        let mut result = None;
        if ok {
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: 0, // BI_RGB
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; (w * h * 4) as usize];
            let lines = GetDIBits(
                mdc,
                hbm,
                0,
                h as u32,
                Some(buf.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            );
            if lines == h {
                result = Some(Shot { bgra: buf, w, h, origin_x: x, origin_y: y });
            }
        }

        SelectObject(mdc, old);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        result
    }
}
