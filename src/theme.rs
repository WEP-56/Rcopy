//! Light Switch：切换 Windows 亮/暗主题。
//! 写注册表 Personalize 键 + 广播 WM_SETTINGCHANGE，任务栏与支持主题的应用即时生效。
//! 定时逻辑由 worker 的分钟级定时器驱动；只在"期望状态发生变化"的时刻切换，
//! 不会覆盖用户在两个切换点之间的手动修改。

use windows::core::w;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// 当前应用主题是否为亮色（读取失败按亮色处理）
pub fn is_light() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(PERSONALIZE, KEY_READ)
        .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme"))
        .map(|v| v != 0)
        .unwrap_or(true)
}

pub fn set_light(light: bool) -> Result<(), String> {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(PERSONALIZE, KEY_SET_VALUE)
        .map_err(|e| format!("打开主题注册表失败: {e}"))?;
    let v: u32 = light as u32;
    key.set_value("AppsUseLightTheme", &v)
        .map_err(|e| format!("写入应用主题失败: {e}"))?;
    key.set_value("SystemUsesLightTheme", &v)
        .map_err(|e| format!("写入系统主题失败: {e}"))?;
    unsafe {
        // 通知资源管理器与应用主题已变化
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(w!("ImmersiveColorSet").as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1000,
            None,
        );
    }
    Ok(())
}

pub fn toggle() -> Result<bool, String> {
    let target = !is_light();
    set_light(target)?;
    Ok(target)
}

/// 当前本地时间在当天的分钟数（供"保持到指定时刻"等功能使用）
pub fn local_minutes() -> u32 {
    local_now().0
}

/// 本地时间 (当天分钟数, 一年中的第几天)
fn local_now() -> (u32, u32) {
    unsafe {
        let st = windows::Win32::System::SystemInformation::GetLocalTime();
        let minutes = st.wHour as u32 * 60 + st.wMinute as u32;
        let leap = st.wYear % 4 == 0 && (st.wYear % 100 != 0 || st.wYear % 400 == 0);
        let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let doy: u32 = days[..(st.wMonth as usize - 1).min(11)].iter().sum::<u32>()
            + st.wDay as u32;
        (minutes, doy)
    }
}

/// 本地时区相对 UTC 的偏移（小时）
fn tz_offset_hours() -> f64 {
    unsafe {
        let mut tzi = Default::default();
        let _ = windows::Win32::System::Time::GetTimeZoneInformation(&mut tzi);
        // Bias 为 UTC = local + bias（分钟），偏移取反
        -(tzi.Bias as f64) / 60.0
    }
}

/// NOAA 简化算法：日出/日落的本地分钟数。极昼极夜返回 None。
fn sun_time(doy: u32, lat: f64, lon: f64, sunrise: bool) -> Option<u32> {
    let zenith: f64 = 90.833_f64.to_radians();
    let lng_hour = lon / 15.0;
    let t = doy as f64 + ((if sunrise { 6.0 } else { 18.0 } - lng_hour) / 24.0);
    let m = 0.9856 * t - 3.289;
    let mr = m.to_radians();
    let mut l = m + 1.916 * mr.sin() + 0.020 * (2.0 * mr).sin() + 282.634;
    l = l.rem_euclid(360.0);
    let lr = l.to_radians();
    let mut ra = (0.91764 * lr.tan()).atan().to_degrees();
    ra = ra.rem_euclid(360.0);
    // 象限对齐
    let l_quadrant = (l / 90.0).floor() * 90.0;
    let ra_quadrant = (ra / 90.0).floor() * 90.0;
    ra = (ra + (l_quadrant - ra_quadrant)) / 15.0;
    let sin_dec = 0.39782 * lr.sin();
    let cos_dec = sin_dec.asin().cos();
    let lat_r = lat.to_radians();
    let cos_h = (zenith.cos() - sin_dec * lat_r.sin()) / (cos_dec * lat_r.cos());
    if !(-1.0..=1.0).contains(&cos_h) {
        return None; // 极昼 / 极夜
    }
    let h = if sunrise {
        (360.0 - cos_h.acos().to_degrees()) / 15.0
    } else {
        cos_h.acos().to_degrees() / 15.0
    };
    let t_local = h + ra - 0.06571 * t - 6.622;
    let ut = (t_local - lng_hour).rem_euclid(24.0);
    let local = (ut + tz_offset_hours()).rem_euclid(24.0);
    Some((local * 60.0) as u32)
}

/// 根据配置计算此刻应处于亮色(true)还是暗色(false)；仅手动模式返回 None
pub fn desired_now(cfg: &crate::config::Config) -> Option<bool> {
    let (now, doy) = local_now();
    match cfg.light_switch_mode {
        1 => {
            let light_at = crate::config::parse_hhmm(&cfg.light_time_light)?;
            let dark_at = crate::config::parse_hhmm(&cfg.light_time_dark)?;
            Some(in_light_window(now, light_at, dark_at))
        }
        2 => {
            let rise = sun_time(doy, cfg.light_lat, cfg.light_lon, true)?;
            let set = sun_time(doy, cfg.light_lat, cfg.light_lon, false)?;
            Some(in_light_window(now, rise, set))
        }
        _ => None,
    }
}

fn in_light_window(now: u32, light_at: u32, dark_at: u32) -> bool {
    if light_at <= dark_at {
        now >= light_at && now < dark_at
    } else {
        now >= light_at || now < dark_at
    }
}
