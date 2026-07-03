//! 后台工作线程：隐藏窗口 + Win32 消息循环。
//! 承载全局热键（RegisterHotKey）、Win+V 低级键盘钩子、剪贴板监听、
//! 托盘图标，以及"窗口置顶 / 保持唤醒"这类纯 Win32 的模块逻辑。
//! 新增后台型模块时：在 `apply_hotkeys` 注册热键、在 `wndproc` 分发即可。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_LWIN, VK_MENU, VK_OEM_2, VK_RWIN,
    VK_SHIFT, VK_V,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowLongW, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetWindowPos,
    SetWindowsHookExW, TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx, GWL_EXSTYLE,
    HWND_NOTOPMOST, HWND_TOPMOST, ICONINFO, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG, MSLLHOOKSTRUCT, SWP_NOMOVE, SWP_NOSIZE,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WM_APP,
    WM_CLIPBOARDUPDATE, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WNDCLASSW, WS_EX_TOPMOST,
    WS_OVERLAPPED,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};

use crate::{config, history, post_event, AppEvent};

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_CLIPKEY: u32 = WM_APP + 2;
pub const WM_APP_REREG: u32 = WM_APP + 3;
pub const WM_APP_AWAKE: u32 = WM_APP + 4;
pub const WM_APP_QUIT: u32 = WM_APP + 5;
pub const WM_APP_MOUSE_MARK: u32 = WM_APP + 6;

const HK_OCR: i32 = 2;
const HK_PICKER: i32 = 3;
const HK_TOPMOST: i32 = 4;
const HK_RULER: i32 = 5;
const HK_SHORTCUT_GUIDE: i32 = 6;
const HK_FIND_MOUSE: i32 = 7;
const HK_CROP_LOCK: i32 = 8;

const MENU_CLIP: u32 = 1;
const MENU_SETTINGS: u32 = 2;
const MENU_AWAKE: u32 = 3;
const MENU_RULER: u32 = 4;
const MENU_GUIDE: u32 = 5;
const MENU_FIND_MOUSE: u32 = 6;
const MENU_CROP_LOCK: u32 = 7;
const MENU_QUIT: u32 = 8;

static MSG_HWND: AtomicIsize = AtomicIsize::new(0);
/// 由本程序自己写入剪贴板时 +1，监听回调据此忽略自触发事件
pub static SUPPRESS_CLIPBOARD: AtomicI32 = AtomicI32::new(0);
static CLIP_TAKEOVER: AtomicBool = AtomicBool::new(false);
static AWAKE: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicI32 = AtomicI32::new(0);
// RegisterHotKey 失败时（快捷键被其他程序占用）自动降级：改由键盘钩子拦截
static HOOK_OCR: AtomicBool = AtomicBool::new(false);
static HOOK_PICKER: AtomicBool = AtomicBool::new(false);
static HOOK_TOPMOST: AtomicBool = AtomicBool::new(false);
static HOOK_RULER: AtomicBool = AtomicBool::new(false);
static HOOK_SHORTCUT_GUIDE: AtomicBool = AtomicBool::new(false);
static HOOK_FIND_MOUSE: AtomicBool = AtomicBool::new(false);
static HOOK_CROP_LOCK: AtomicBool = AtomicBool::new(false);
static MOUSE_CLICK_HIGHLIGHT: AtomicBool = AtomicBool::new(false);
/// 键盘钩子去抖：按住不放产生的重复按键只触发一次动作（下标 = 动作序号）
static LAST_FIRE_TICK: [AtomicU32; 8] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
static CLIP_GUARD_UNTIL: AtomicU32 = AtomicU32::new(0);
static LAST_MOUSE_MARK_TICK: AtomicU32 = AtomicU32::new(0);

fn tick() -> u32 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }
}

fn debounced(action: usize) -> bool {
    let now = tick();
    let last = LAST_FIRE_TICK[action].load(Ordering::SeqCst);
    if now.wrapping_sub(last) < 500 {
        return false;
    }
    LAST_FIRE_TICK[action].store(now, Ordering::SeqCst);
    true
}

fn arm_clip_guard() {
    CLIP_GUARD_UNTIL.store(tick().wrapping_add(900), Ordering::SeqCst);
}

fn clip_guard_active() -> bool {
    let until = CLIP_GUARD_UNTIL.load(Ordering::SeqCst);
    until != 0 && until.wrapping_sub(tick()) < 0x8000_0000
}

fn msg_hwnd() -> HWND {
    HWND(MSG_HWND.load(Ordering::SeqCst) as *mut _)
}

pub fn post_to_worker(msg: u32, wparam: usize) {
    let hwnd = msg_hwnd();
    if !hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0));
        }
    }
}

pub fn spawn() -> std::thread::JoinHandle<()> {
    std::thread::spawn(worker_main)
}

fn worker_main() {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("RCopyWorkerWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("RCopy"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        MSG_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")) as i32,
            Ordering::SeqCst,
        );

        let _ = AddClipboardFormatListener(hwnd);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_hook), None, 0).ok();
        let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0).ok();
        add_tray(hwnd);
        apply_hotkeys(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Some(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = mouse_hook {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

/// 根据当前配置（重新）注册全局热键。
/// 注册失败（被其他程序占用）时自动降级为键盘钩子拦截，用户无感。
fn apply_hotkeys(hwnd: HWND) {
    let cfg = config::get();
    CLIP_TAKEOVER.store(cfg.clip_enabled, Ordering::SeqCst);
    HOOK_OCR.store(false, Ordering::SeqCst);
    HOOK_PICKER.store(false, Ordering::SeqCst);
    HOOK_TOPMOST.store(false, Ordering::SeqCst);
    HOOK_RULER.store(false, Ordering::SeqCst);
    HOOK_SHORTCUT_GUIDE.store(false, Ordering::SeqCst);
    HOOK_FIND_MOUSE.store(false, Ordering::SeqCst);
    HOOK_CROP_LOCK.store(false, Ordering::SeqCst);
    MOUSE_CLICK_HIGHLIGHT.store(cfg.mouse_click_highlight, Ordering::SeqCst);

    unsafe {
        for id in [
            HK_OCR,
            HK_PICKER,
            HK_TOPMOST,
            HK_RULER,
            HK_SHORTCUT_GUIDE,
            HK_FIND_MOUSE,
            HK_CROP_LOCK,
        ] {
            let _ = UnregisterHotKey(Some(hwnd), id);
        }
        let reg = |id: i32, mods: HOT_KEY_MODIFIERS, vk: u32, fallback: &AtomicBool| {
            if RegisterHotKey(Some(hwnd), id, mods | MOD_NOREPEAT, vk).is_err() {
                fallback.store(true, Ordering::SeqCst);
            }
        };
        if cfg.ocr_enabled {
            reg(HK_OCR, MOD_WIN | MOD_SHIFT, 'T' as u32, &HOOK_OCR);
        }
        if cfg.picker_enabled {
            reg(HK_PICKER, MOD_WIN | MOD_SHIFT, 'C' as u32, &HOOK_PICKER);
        }
        if cfg.topmost_enabled {
            reg(HK_TOPMOST, MOD_WIN | MOD_CONTROL, 'T' as u32, &HOOK_TOPMOST);
        }
        if cfg.ruler_enabled {
            reg(HK_RULER, MOD_WIN | MOD_CONTROL | MOD_SHIFT, 'M' as u32, &HOOK_RULER);
        }
        if cfg.shortcut_guide_enabled {
            reg(HK_SHORTCUT_GUIDE, MOD_WIN | MOD_SHIFT, VK_OEM_2.0 as u32, &HOOK_SHORTCUT_GUIDE);
        }
        if cfg.mouse_find_enabled {
            reg(HK_FIND_MOUSE, MOD_WIN | MOD_SHIFT, 'F' as u32, &HOOK_FIND_MOUSE);
        }
        if cfg.crop_lock_enabled {
            reg(HK_CROP_LOCK, MOD_WIN | MOD_CONTROL | MOD_SHIFT, 'S' as u32, &HOOK_CROP_LOCK);
        }
        post_event(AppEvent::HotkeyWarning(String::new()));
    }
}

/// 低级键盘钩子。两个职责：
/// 1. 拦截 Win+V（系统原生剪贴板历史占用该热键，RegisterHotKey 注不上）
/// 2. 为 RegisterHotKey 失败的快捷键兜底
/// 钩子回调必须极快返回，这里只做按键判断 + PostMessage。
unsafe extern "system" fn kbd_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let injected = kb.flags.0 & LLKHF_INJECTED.0 != 0;
        if is_down && !injected {
            let pressed = |vk: i32| (GetAsyncKeyState(vk) as u16) & 0x8000 != 0;
            let shift = pressed(VK_SHIFT.0 as i32);
            let ctrl = pressed(VK_CONTROL.0 as i32);
            let alt = pressed(VK_MENU.0 as i32);
            let vk = kb.vkCode;

            if vk == VK_V.0 as u32 && !shift && !ctrl && !alt && clip_guard_active() {
                return LRESULT(1);
            }

            let win = pressed(VK_LWIN.0 as i32) || pressed(VK_RWIN.0 as i32);
            if win {
                let hit = if vk == VK_V.0 as u32
                    && !shift && !ctrl && !alt
                    && CLIP_TAKEOVER.load(Ordering::SeqCst)
                {
                    arm_clip_guard();
                    debounced(0).then_some((WM_APP_CLIPKEY, 0usize))
                } else if vk == 'T' as u32 && shift && !ctrl && !alt
                    && HOOK_OCR.load(Ordering::SeqCst)
                {
                    debounced(1).then_some((WM_HOTKEY, HK_OCR as usize))
                } else if vk == 'C' as u32 && shift && !ctrl && !alt
                    && HOOK_PICKER.load(Ordering::SeqCst)
                {
                    debounced(2).then_some((WM_HOTKEY, HK_PICKER as usize))
                } else if vk == 'T' as u32 && ctrl && !shift && !alt
                    && HOOK_TOPMOST.load(Ordering::SeqCst)
                {
                    debounced(3).then_some((WM_HOTKEY, HK_TOPMOST as usize))
                } else if vk == 'M' as u32 && ctrl && shift && !alt
                    && HOOK_RULER.load(Ordering::SeqCst)
                {
                    debounced(4).then_some((WM_HOTKEY, HK_RULER as usize))
                } else if vk == VK_OEM_2.0 as u32 && shift && !ctrl && !alt
                    && HOOK_SHORTCUT_GUIDE.load(Ordering::SeqCst)
                {
                    debounced(5).then_some((WM_HOTKEY, HK_SHORTCUT_GUIDE as usize))
                } else if vk == 'F' as u32 && shift && !ctrl && !alt
                    && HOOK_FIND_MOUSE.load(Ordering::SeqCst)
                {
                    debounced(6).then_some((WM_HOTKEY, HK_FIND_MOUSE as usize))
                } else if vk == 'S' as u32 && ctrl && shift && !alt
                    && HOOK_CROP_LOCK.load(Ordering::SeqCst)
                {
                    debounced(7).then_some((WM_HOTKEY, HK_CROP_LOCK as usize))
                } else {
                    None
                };

                if let Some((msg, wp)) = hit {
                    // 哑键让 shell 认为这次 Win 按键"已被使用"，避免弹出开始菜单
                    crate::input::send_dummy_key();
                    let _ = PostMessageW(Some(msg_hwnd()), msg, WPARAM(wp), LPARAM(0));
                    return LRESULT(1); // 吞掉按键
                }
                // 去抖窗口内的重复按键：不再触发动作，但依然吞掉，
                // 防止长按时按键漏给系统（弹出原生剪贴板）
                let ours = (vk == VK_V.0 as u32 && !shift && !ctrl && !alt
                        && CLIP_TAKEOVER.load(Ordering::SeqCst))
                    || (vk == 'T' as u32 && shift && !ctrl && !alt
                        && HOOK_OCR.load(Ordering::SeqCst))
                    || (vk == 'C' as u32 && shift && !ctrl && !alt
                        && HOOK_PICKER.load(Ordering::SeqCst))
                    || (vk == 'T' as u32 && ctrl && !shift && !alt
                        && HOOK_TOPMOST.load(Ordering::SeqCst))
                    || (vk == 'M' as u32 && ctrl && shift && !alt
                        && HOOK_RULER.load(Ordering::SeqCst))
                    || (vk == VK_OEM_2.0 as u32 && shift && !ctrl && !alt
                        && HOOK_SHORTCUT_GUIDE.load(Ordering::SeqCst))
                    || (vk == 'F' as u32 && shift && !ctrl && !alt
                        && HOOK_FIND_MOUSE.load(Ordering::SeqCst))
                    || (vk == 'S' as u32 && ctrl && shift && !alt
                        && HOOK_CROP_LOCK.load(Ordering::SeqCst));
                if ours {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && MOUSE_CLICK_HIGHLIGHT.load(Ordering::SeqCst) {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN {
            let now = tick();
            let last = LAST_MOUSE_MARK_TICK.load(Ordering::SeqCst);
            if now.wrapping_sub(last) > 80 {
                LAST_MOUSE_MARK_TICK.store(now, Ordering::SeqCst);
                let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                let _ = PostMessageW(
                    Some(msg_hwnd()),
                    WM_APP_MOUSE_MARK,
                    WPARAM(ms.pt.x as isize as usize),
                    LPARAM(ms.pt.y as isize),
                );
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == TASKBAR_CREATED.load(Ordering::SeqCst) as u32 && msg != 0 {
        // Explorer 重启后托盘图标丢失，重新添加
        add_tray(hwnd);
        return LRESULT(0);
    }
    match msg {
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HK_OCR => post_event(AppEvent::OcrCapture),
                HK_PICKER => post_event(AppEvent::PickerCapture),
                HK_TOPMOST => toggle_topmost(hwnd),
                HK_RULER => post_event(AppEvent::RulerCapture),
                HK_SHORTCUT_GUIDE => post_event(AppEvent::ShortcutGuide),
                HK_FIND_MOUSE => post_event(AppEvent::FindMouse),
                HK_CROP_LOCK => post_event(AppEvent::CropLockCapture),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_CLIPKEY => {
            let prev = GetForegroundWindow();
            post_event(AppEvent::ClipPopup { prev_fg: prev.0 as isize });
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            if SUPPRESS_CLIPBOARD.load(Ordering::SeqCst) > 0 {
                SUPPRESS_CLIPBOARD.fetch_sub(1, Ordering::SeqCst);
            } else {
                // 键盘钩子装在本线程：读剪贴板 + PNG 压缩可能耗数百毫秒，
                // 若在此阻塞会让钩子超时、被系统绕过（全局按键卡顿）。
                // 必须丢到独立线程执行。
                std::thread::spawn(|| {
                    if read_clipboard() {
                        post_event(AppEvent::ClipboardChanged);
                    }
                });
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            match (lparam.0 & 0xFFFF) as u32 {
                WM_LBUTTONDBLCLK => post_event(AppEvent::OpenSettings),
                WM_RBUTTONUP => show_tray_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_REREG => {
            apply_hotkeys(hwnd);
            LRESULT(0)
        }
        WM_APP_AWAKE => {
            let on = wparam.0 != 0;
            AWAKE.store(on, Ordering::SeqCst);
            if on {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
            } else {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
            post_event(AppEvent::AwakeChanged(on));
            LRESULT(0)
        }
        WM_APP_MOUSE_MARK => {
            post_event(AppEvent::MouseMark {
                x: wparam.0 as isize as i32,
                y: lparam.0 as i32,
            });
            LRESULT(0)
        }
        WM_APP_QUIT => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray(hwnd);
            let _ = RemoveClipboardFormatListener(hwnd);
            SetThreadExecutionState(ES_CONTINUOUS);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 切换前台窗口的置顶状态（Win+Ctrl+T）
fn toggle_topmost(tray_hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return;
        }
        let ex = GetWindowLongW(fg, GWL_EXSTYLE);
        let is_topmost = ex as u32 & WS_EX_TOPMOST.0 != 0;
        let insert_after = if is_topmost { HWND_NOTOPMOST } else { HWND_TOPMOST };
        if SetWindowPos(fg, Some(insert_after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE).is_ok() {
            tray_balloon(
                tray_hwnd,
                if is_topmost { "已取消窗口置顶" } else { "已将当前窗口置顶" },
            );
        } else {
            // UIPI：普通权限进程无法操作管理员窗口
            tray_balloon(tray_hwnd, "置顶失败（目标可能是管理员权限窗口）");
        }
    }
}

/// 读取剪贴板到历史（在工作线程执行，PNG 压缩不阻塞 UI）
fn read_clipboard() -> bool {
    let cfg = config::get();
    if !cfg.clip_enabled {
        return false;
    }
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return false;
    };
    if let Ok(text) = cb.get_text() {
        let mut h = history::lock();
        let changed = h.add_text(text, cfg.clip_max_text);
        if changed {
            h.save();
        }
        return changed;
    }
    if let Ok(img) = cb.get_image() {
        let mut h = history::lock();
        return h.add_image(&img.bytes, img.width as u32, img.height as u32, cfg.clip_max_image);
    }
    false
}

// ---------- 托盘 ----------

fn copy_to_u16<const N: usize>(s: &str, dst: &mut [u16; N]) {
    let mut i = 0;
    for u in s.encode_utf16() {
        if i >= N - 1 {
            break;
        }
        dst[i] = u;
        i += 1;
    }
    dst[i] = 0;
}

fn base_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let mut nid = base_nid(hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = make_icon();
        copy_to_u16("RCopy — Win+V 剪贴板 · Win+Shift+/ 快捷键", &mut nid.szTip);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let nid = base_nid(hwnd);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

pub fn tray_balloon(hwnd: HWND, text: &str) {
    unsafe {
        let mut nid = base_nid(hwnd);
        nid.uFlags = NIF_INFO;
        copy_to_u16(text, &mut nid.szInfo);
        copy_to_u16("RCopy", &mut nid.szInfoTitle);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

pub fn balloon(text: &str) {
    let hwnd = msg_hwnd();
    if !hwnd.is_invalid() {
        tray_balloon(hwnd, text);
    }
}

fn show_tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_CLIP as usize, w!("剪贴板历史\tWin+V"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS as usize, w!("设置"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_GUIDE as usize, w!("快捷键面板\tWin+Shift+/"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_RULER as usize, w!("屏幕尺\tWin+Ctrl+Shift+M"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_CROP_LOCK as usize, w!("静态截图窗口\tWin+Ctrl+Shift+S"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_FIND_MOUSE as usize, w!("查找鼠标\tWin+Shift+F"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let awake_flags = if AWAKE.load(Ordering::SeqCst) {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, awake_flags, MENU_AWAKE as usize, w!("保持唤醒"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT as usize, w!("退出"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // 不先置前台的话菜单无法通过点击其他位置关闭
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);

        match cmd.0 as u32 {
            MENU_CLIP => post_event(AppEvent::ClipPopup { prev_fg: 0 }),
            MENU_SETTINGS => post_event(AppEvent::OpenSettings),
            MENU_GUIDE => post_event(AppEvent::ShortcutGuide),
            MENU_RULER => post_event(AppEvent::RulerCapture),
            MENU_CROP_LOCK => post_event(AppEvent::CropLockCapture),
            MENU_FIND_MOUSE => post_event(AppEvent::FindMouse),
            MENU_AWAKE => {
                let on = !AWAKE.load(Ordering::SeqCst);
                let _ = PostMessageW(Some(hwnd), WM_APP_AWAKE, WPARAM(on as usize), LPARAM(0));
            }
            MENU_QUIT => post_event(AppEvent::Quit),
            _ => {}
        }
    }
}

/// 程序化绘制 32×32 托盘图标：圆角蓝底 + 白色剪贴板轮廓
fn make_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    const S: i32 = 32;
    let mut bgra = vec![0u8; (S * S * 4) as usize];
    let put = |buf: &mut [u8], x: i32, y: i32, c: [u8; 4]| {
        if (0..S).contains(&x) && (0..S).contains(&y) {
            let i = ((y * S + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&c);
        }
    };
    let blue = [0xD4u8, 0x78, 0x00, 0xFF]; // BGRA: #0078D4
    let white = [0xFFu8, 0xFF, 0xFF, 0xFF];
    // 圆角矩形底
    for y in 0..S {
        for x in 0..S {
            let r = 7.0f32;
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let cx = fx.clamp(r, S as f32 - r);
            let cy = fy.clamp(r, S as f32 - r);
            let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            if d <= r {
                put(&mut bgra, x, y, blue);
            }
        }
    }
    // 剪贴板外框
    for y in 8..25 {
        for x in 9..23 {
            let edge = y == 8 || y == 24 || x == 9 || x == 22;
            if edge {
                put(&mut bgra, x, y, white);
            }
        }
    }
    // 顶部夹子
    for x in 13..19 {
        put(&mut bgra, x, 6, white);
        put(&mut bgra, x, 7, white);
    }
    // 两行"文本"
    for x in 12..20 {
        put(&mut bgra, x, 13, white);
        put(&mut bgra, x, 17, white);
    }
    for x in 12..17 {
        put(&mut bgra, x, 21, white);
    }

    unsafe {
        let color = CreateBitmap(S, S, 1, 32, Some(bgra.as_ptr() as *const _));
        let mask_bits = vec![0u8; (S * S / 8) as usize];
        let mask = CreateBitmap(S, S, 1, 1, Some(mask_bits.as_ptr() as *const _));
        let info = ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}
