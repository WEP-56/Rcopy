//! Workspaces 轻量版：保存当前可见应用组（进程 + 窗口位置），
//! 一键重新启动并尽力恢复窗口位置。位置恢复受应用自身启动行为影响，
//! 属 best-effort：后台线程轮询最多 20 秒。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, IsIconic, IsWindowVisible,
    SetWindowPos, GWL_EXSTYLE, GWL_STYLE, SWP_NOACTIVATE, SWP_NOZORDER, WS_CHILD,
    WS_EX_TOOLWINDOW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

#[derive(Clone, Serialize, Deserialize)]
pub struct WorkspaceApp {
    pub exe: String, // 完整路径
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    pub apps: Vec<WorkspaceApp>,
}

fn store_path() -> PathBuf {
    crate::config::data_dir().join("workspaces.json")
}

pub fn load_all() -> Vec<Workspace> {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_all(list: &[Workspace]) {
    let _ = std::fs::create_dir_all(crate::config::data_dir());
    if let Ok(json) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(store_path(), json);
    }
}

pub fn delete(name: &str) {
    let mut list = load_all();
    list.retain(|w| w.name != name);
    save_all(&list);
}

/// 枚举当前所有普通可见窗口作为一个应用组保存
pub fn save_current(name: &str) -> Result<usize, String> {
    let apps = capture_windows();
    if apps.is_empty() {
        return Err("未发现可保存的应用窗口".into());
    }
    let count = apps.len();
    let mut list = load_all();
    list.retain(|w| w.name != name);
    list.push(Workspace { name: name.to_string(), apps });
    save_all(&list);
    Ok(count)
}

struct EnumState {
    apps: Vec<WorkspaceApp>,
    self_pid: u32,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);
    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return true.into();
    }
    if GetWindowTextLengthW(hwnd) == 0 {
        return true.into();
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if style & WS_CHILD.0 != 0 || ex & WS_EX_TOOLWINDOW.0 != 0 {
        return true.into();
    }
    // UWP 挂起窗口是 cloaked 状态，跳过
    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return true.into();
    }
    let mut pid = 0u32;
    windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == state.self_pid {
        return true.into();
    }
    let exe = full_process_path(pid);
    if exe.is_empty() {
        return true.into();
    }
    let lower = exe.to_lowercase();
    // 系统 shell 与本程序不入组
    if lower.ends_with("\\explorer.exe")
        || lower.ends_with("\\applicationframehost.exe")
        || lower.ends_with("\\textinputhost.exe")
        || lower.ends_with("\\searchhost.exe")
        || lower.ends_with("\\shellexperiencehost.exe")
        || lower.ends_with("\\startmenuexperiencehost.exe")
    {
        return true.into();
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return true.into();
    }
    state.apps.push(WorkspaceApp {
        exe,
        title: crate::topmost::window_title(hwnd),
        x: rect.left,
        y: rect.top,
        w: rect.right - rect.left,
        h: rect.bottom - rect.top,
    });
    true.into()
}

fn capture_windows() -> Vec<WorkspaceApp> {
    let mut state = EnumState {
        apps: Vec::new(),
        self_pid: std::process::id(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut state as *mut _ as isize));
    }
    state.apps
}

fn full_process_path(pid: u32) -> String {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let out = if QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
        {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        out
    }
}

/// 启动工作区：逐个 ShellExecute，后台线程尽力恢复窗口位置。
/// 返回启动的应用数。
pub fn launch(name: &str) -> Result<usize, String> {
    let list = load_all();
    let ws = list
        .into_iter()
        .find(|w| w.name == name)
        .ok_or_else(|| "工作区不存在".to_string())?;
    let count = ws.apps.len();
    // 同一 exe 多个窗口只启动一次进程，但每个窗口条目都参与位置恢复
    let mut launched: Vec<String> = Vec::new();
    for app in &ws.apps {
        let key = app.exe.to_lowercase();
        if launched.contains(&key) {
            continue;
        }
        launched.push(key);
        let wide: Vec<u16> = app.exe.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShellExecuteW(
                None,
                windows::core::w!("open"),
                windows::core::PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            );
        }
    }
    let apps = ws.apps.clone();
    std::thread::spawn(move || restore_positions(apps));
    Ok(count)
}

/// 轮询新出现的窗口并按保存的位置摆放（最多 20 秒）
fn restore_positions(apps: Vec<WorkspaceApp>) {
    let mut pending = apps;
    let mut used: Vec<isize> = Vec::new();
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let windows_now = capture_windows_with_hwnd();
        pending.retain(|app| {
            let want = app.exe.to_lowercase();
            for (hwnd, exe) in &windows_now {
                if used.contains(hwnd) || exe.to_lowercase() != want {
                    continue;
                }
                unsafe {
                    let _ = SetWindowPos(
                        HWND(*hwnd as *mut _),
                        None,
                        app.x,
                        app.y,
                        app.w.max(120),
                        app.h.max(80),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                used.push(*hwnd);
                return false; // 已放置，移除
            }
            true
        });
        if pending.is_empty() {
            break;
        }
    }
}

fn capture_windows_with_hwnd() -> Vec<(isize, String)> {
    struct S {
        out: Vec<(isize, String)>,
        self_pid: u32,
    }
    unsafe extern "system" fn proc2(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let s = &mut *(lparam.0 as *mut S);
        if !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) == 0 {
            return true.into();
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return true.into();
        }
        let mut pid = 0u32;
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == s.self_pid {
            return true.into();
        }
        let exe = full_process_path(pid);
        if !exe.is_empty() {
            s.out.push((hwnd.0 as isize, exe));
        }
        true.into()
    }
    let mut s = S { out: Vec::new(), self_pid: std::process::id() };
    unsafe {
        let _ = EnumWindows(Some(proc2), LPARAM(&mut s as *mut _ as isize));
    }
    s.out
}

pub fn names() -> Vec<String> {
    load_all().into_iter().map(|w| format!("{}（{} 个应用）", w.name, w.apps.len())).collect()
}

pub fn raw_names() -> Vec<String> {
    load_all().into_iter().map(|w| w.name).collect()
}
