//! 窗口置顶增强：置顶切换 + 轻量边框 overlay（纯 Win32 layered 窗口，
//! 运行在 worker 线程消息循环上，不侵入目标窗口进程）。
//! 目标窗口移动/销毁通过 WinEventHook 跟随，无轮询。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Mutex;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    InvalidateRect, MonitorFromWindow, GetMonitorInfoW, SetWindowRgn, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, RGN_DIFF,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW, GetWindowLongW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    RegisterClassW, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, HWND_TOPMOST, HWND_NOTOPMOST, LWA_ALPHA, OBJID_WINDOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::config;

struct Entry {
    target: isize,
    border: isize,
}

static TRACKED: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static HOOK_LOCATION: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
/// 边框画刷颜色（COLORREF 0x00BBGGRR），wndproc 里读取
static BORDER_COLOR: AtomicU32 = AtomicU32::new(0x00D47800);
/// 边框粗细缓存，避免高频 WinEvent 回调里反复锁配置
static BORDER_THICKNESS: AtomicU32 = AtomicU32::new(3);

// ---------- 公共工具（grab-move 等模块复用） ----------

pub fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn window_process_name(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let name = if QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
        {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
        } else {
            String::new()
        };
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        name
    }
}

pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 排除列表匹配：token 按逗号/分号/换行分隔，
/// 与进程名或窗口类名做大小写不敏感的包含匹配
pub fn matches_exclusion(list: &str, hwnd: HWND) -> bool {
    let tokens: Vec<String> = list
        .split([',', ';', '\n', '\r'])
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    let class = window_class_name(hwnd).to_lowercase();
    let proc = window_process_name(hwnd).to_lowercase();
    tokens.iter().any(|t| {
        (!class.is_empty() && class.contains(t.as_str()))
            || (!proc.is_empty() && proc.contains(t.as_str()))
    })
}

/// 窗口是否覆盖了整个显示器（全屏游戏 / 全屏视频）
pub fn is_fullscreen(hwnd: HWND) -> bool {
    unsafe {
        let mut rect = RECT::default();
        if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return false;
        }
        rect.left <= mi.rcMonitor.left
            && rect.top <= mi.rcMonitor.top
            && rect.right >= mi.rcMonitor.right
            && rect.bottom >= mi.rcMonitor.bottom
    }
}

// ---------- 置顶切换 ----------

/// 切换 fg 的置顶状态，返回给托盘气泡的提示文本
pub fn toggle(fg: HWND) -> String {
    let cfg = config::get();
    if matches_exclusion(&cfg.topmost_exclude, fg) {
        return "该窗口在置顶排除列表中".into();
    }
    let ex = unsafe { GetWindowLongW(fg, GWL_EXSTYLE) } as u32;
    let is_topmost = ex & WS_EX_TOPMOST.0 != 0;
    if !is_topmost && cfg.topmost_fullscreen_protect && is_fullscreen(fg) {
        return "已跳过全屏窗口（可在设置中关闭全屏保护）".into();
    }
    let insert_after = if is_topmost { HWND_NOTOPMOST } else { HWND_TOPMOST };
    if unsafe { SetWindowPos(fg, Some(insert_after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE) }
        .is_err()
    {
        // UIPI：普通权限进程无法操作管理员窗口
        return "置顶失败（目标可能是管理员权限窗口）".into();
    }
    if is_topmost {
        untrack(fg.0 as isize);
        "已取消窗口置顶".into()
    } else {
        track(fg);
        "已将当前窗口置顶".into()
    }
}

fn track(target: HWND) {
    let cfg = config::get();
    let border = if cfg.topmost_border {
        create_border(target, &cfg).map(|h| h.0 as isize).unwrap_or(0)
    } else {
        0
    };
    TRACKED.lock().unwrap().push(Entry { target: target.0 as isize, border });
    ensure_hook();
}

fn untrack(target: isize) {
    let mut list = TRACKED.lock().unwrap();
    if let Some(pos) = list.iter().position(|e| e.target == target) {
        let e = list.remove(pos);
        if e.border != 0 {
            unsafe {
                let _ = DestroyWindow(HWND(e.border as *mut _));
            }
        }
    }
    if list.is_empty() {
        drop(list);
        release_hook();
    }
}

/// 设置页展示的当前置顶窗口列表
pub fn tracked_titles() -> Vec<String> {
    let mut out = Vec::new();
    let mut stale = Vec::new();
    {
        let list = TRACKED.lock().unwrap();
        for e in list.iter() {
            let hwnd = HWND(e.target as *mut _);
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                let title = window_title(hwnd);
                let proc = window_process_name(hwnd);
                out.push(if title.is_empty() { proc.clone() } else { format!("{title}（{proc}）") });
            } else {
                stale.push(e.target);
            }
        }
    }
    for t in stale {
        untrack(t);
    }
    out
}

/// 取消全部由 RCopy 设置的置顶
pub fn unpin_all() {
    let targets: Vec<isize> = TRACKED.lock().unwrap().iter().map(|e| e.target).collect();
    for t in targets {
        let hwnd = HWND(t as *mut _);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE,
                );
            }
        }
        untrack(t);
    }
}

/// 配置变化后重建所有边框（颜色/粗细/开关生效）
pub fn refresh_borders() {
    let cfg = config::get();
    let targets: Vec<isize> = {
        let mut list = TRACKED.lock().unwrap();
        for e in list.iter_mut() {
            if e.border != 0 {
                unsafe {
                    let _ = DestroyWindow(HWND(e.border as *mut _));
                }
                e.border = 0;
            }
        }
        list.iter().map(|e| e.target).collect()
    };
    if !cfg.topmost_border {
        return;
    }
    for t in targets {
        let hwnd = HWND(t as *mut _);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            let border = create_border(hwnd, &cfg).map(|h| h.0 as isize).unwrap_or(0);
            if let Some(e) = TRACKED.lock().unwrap().iter_mut().find(|e| e.target == t) {
                e.border = border;
            }
        }
    }
}

/// 进程退出前恢复所有窗口的置顶状态并销毁边框
pub fn shutdown() {
    unpin_all();
}

// ---------- 边框窗口 ----------

fn ensure_class() {
    if CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(border_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: w!("RCopyTopmostBorder"),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

fn create_border(target: HWND, cfg: &config::Config) -> Option<HWND> {
    ensure_class();
    let (r, g, b) = config::parse_hex_color(&cfg.topmost_border_color);
    BORDER_COLOR.store(
        (b as u32) << 16 | (g as u32) << 8 | r as u32,
        Ordering::SeqCst,
    );
    BORDER_THICKNESS.store(cfg.topmost_border_thickness.max(1), Ordering::SeqCst);
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(
                WS_EX_LAYERED.0
                    | WS_EX_TRANSPARENT.0
                    | WS_EX_TOOLWINDOW.0
                    | WS_EX_NOACTIVATE.0
                    | WS_EX_TOPMOST.0,
            ),
            w!("RCopyTopmostBorder"),
            w!(""),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()?;
        let alpha = (cfg.topmost_border_opacity.clamp(0, 100) * 255 / 100) as u8;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        position_border(hwnd, target, cfg.topmost_border_thickness as i32);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Some(hwnd)
    }
}

/// 让边框窗口贴合目标窗口的可见边界（DWM 扩展边界剔除了阴影）
fn position_border(border: HWND, target: HWND, thickness: i32) {
    unsafe {
        if IsIconic(target).as_bool() || !IsWindowVisible(target).as_bool() {
            let _ = ShowWindow(border, SW_HIDE);
            return;
        }
        let mut rect = RECT::default();
        let ok = DwmGetWindowAttribute(
            target,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            || windows::Win32::UI::WindowsAndMessaging::GetWindowRect(target, &mut rect).is_ok();
        if !ok {
            return;
        }
        let t = thickness.max(1);
        let (x, y) = (rect.left - t, rect.top - t);
        let (w, h) = (rect.right - rect.left + t * 2, rect.bottom - rect.top + t * 2);
        let _ = SetWindowPos(border, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        // 窗口区域 = 外框 − 内框，中间完全镂空
        let outer = CreateRectRgn(0, 0, w, h);
        let inner = CreateRectRgn(t, t, w - t, h - t);
        let frame = CreateRectRgn(0, 0, 0, 0);
        let _ = CombineRgn(Some(frame), Some(outer), Some(inner), RGN_DIFF);
        // SetWindowRgn 成功后区域归系统所有，outer/inner 需手动释放
        let _ = SetWindowRgn(border, Some(frame), true);
        let _ = DeleteObject(outer.into());
        let _ = DeleteObject(inner.into());
        let _ = ShowWindow(border, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(Some(border), None, true);
    }
}

unsafe extern "system" fn border_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let brush = CreateSolidBrush(COLORREF(BORDER_COLOR.load(Ordering::SeqCst)));
        FillRect(hdc, &ps.rcPaint, brush);
        let _ = DeleteObject(brush.into());
        let _ = EndPaint(hwnd, &ps);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

// ---------- WinEvent 跟随 ----------

fn ensure_hook() {
    if HOOK_LOCATION.load(Ordering::SeqCst) != 0 {
        return;
    }
    unsafe {
        let hook = SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART, // 0x0016，范围覆盖到 LOCATIONCHANGE(0x800B)/DESTROY(0x8001)
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        HOOK_LOCATION.store(hook.0 as isize, Ordering::SeqCst);
    }
}

fn release_hook() {
    let h = HOOK_LOCATION.swap(0, Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(h as *mut _));
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || hwnd.is_invalid() {
        return;
    }
    let target = hwnd.0 as isize;
    let border = {
        let list = TRACKED.lock().unwrap();
        match list.iter().find(|e| e.target == target) {
            Some(e) => e.border,
            None => return,
        }
    };
    match event {
        EVENT_OBJECT_DESTROY => untrack(target),
        EVENT_OBJECT_LOCATIONCHANGE | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND => {
            if border != 0 {
                position_border(
                    HWND(border as *mut _),
                    hwnd,
                    BORDER_THICKNESS.load(Ordering::SeqCst) as i32,
                );
            }
        }
        _ => {}
    }
}
