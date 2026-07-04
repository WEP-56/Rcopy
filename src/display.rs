//! PowerDisplay 轻量版：通过 DDC/CI（Monitor Configuration API）
//! 调节外接显示器亮度。DDC 操作可能耗几十到几百毫秒，
//! 调用方应放在后台线程执行，不要阻塞 UI 或钩子线程。

use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitor, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, SetMonitorBrightness, PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, HDC, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

pub struct MonitorBrightness {
    pub name: String,
    /// HMONITOR 句柄值（枚举当次会话内有效）
    pub hmon: isize,
    pub min: u32,
    pub cur: u32,
    pub max: u32,
    pub supported: bool,
}

unsafe extern "system" fn enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    let list = &mut *(lparam.0 as *mut Vec<isize>);
    list.push(hmon.0 as isize);
    true.into()
}

fn monitor_handles() -> Vec<isize> {
    let mut list: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut list as *mut _ as isize),
        );
    }
    list
}

/// 对 hmon 的第一个物理显示器执行操作
fn with_physical<T>(
    hmon: isize,
    f: impl FnOnce(&PHYSICAL_MONITOR) -> Option<T>,
) -> Option<(T, String)> {
    unsafe {
        let hmon = HMONITOR(hmon as *mut _);
        let mut count = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count).is_err() || count == 0 {
            return None;
        }
        let mut mons = vec![PHYSICAL_MONITOR::default(); count as usize];
        if GetPhysicalMonitorsFromHMONITOR(hmon, &mut mons).is_err() {
            return None;
        }
        // PHYSICAL_MONITOR 是 packed 结构，先按值拷出字段再引用
        let desc_arr = mons[0].szPhysicalMonitorDescription;
        let desc = String::from_utf16_lossy(
            &desc_arr[..desc_arr.iter().position(|&c| c == 0).unwrap_or(0)],
        );
        let result = f(&mons[0]).map(|v| (v, desc));
        for m in &mons {
            let _ = DestroyPhysicalMonitor(m.hPhysicalMonitor);
        }
        result
    }
}

/// 枚举全部显示器与其亮度（阻塞，后台线程调用）
pub fn list() -> Vec<MonitorBrightness> {
    monitor_handles()
        .into_iter()
        .enumerate()
        .map(|(i, hmon)| {
            let mut info = MonitorBrightness {
                name: format!("显示器 {}", i + 1),
                hmon,
                min: 0,
                cur: 0,
                max: 100,
                supported: false,
            };
            if let Some(((min, cur, max), desc)) = with_physical(hmon, |m| unsafe {
                let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
                if GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut cur, &mut max) != 0 {
                    Some((min, cur, max))
                } else {
                    None
                }
            }) {
                if !desc.trim().is_empty() {
                    info.name = format!("{}（{}）", desc.trim(), i + 1);
                }
                info.min = min;
                info.cur = cur;
                info.max = max.max(min + 1);
                info.supported = true;
            }
            info
        })
        .collect()
}

/// 设置指定显示器亮度（0-100 归一化输入）
pub fn set(hmon: isize, percent: u32) -> bool {
    with_physical(hmon, |m| unsafe {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        if GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut cur, &mut max) == 0 {
            return None;
        }
        let span = max.saturating_sub(min).max(1);
        let value = min + percent.clamp(0, 100) * span / 100;
        (SetMonitorBrightness(m.hPhysicalMonitor, value) != 0).then_some(())
    })
    .is_some()
}

/// 调整光标所在显示器亮度，返回 (显示器名, 新百分比)
pub fn adjust_at_cursor(delta: i32) -> Option<(String, u32)> {
    let hmon = unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST).0 as isize
    };
    // 确认句柄有效（取显示器信息失败直接放弃）
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(HMONITOR(hmon as *mut _), &mut mi) }.as_bool() {
        return None;
    }
    with_physical(hmon, |m| unsafe {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        if GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut cur, &mut max) == 0 {
            return None;
        }
        let span = max.saturating_sub(min).max(1);
        let pct = ((cur - min) * 100 / span) as i32;
        let new_pct = (pct + delta).clamp(0, 100) as u32;
        let value = min + new_pct * span / 100;
        (SetMonitorBrightness(m.hPhysicalMonitor, value) != 0).then_some(new_pct)
    })
    .map(|(pct, desc)| {
        (
            if desc.trim().is_empty() { "显示器".into() } else { desc.trim().to_string() },
            pct,
        )
    })
}
