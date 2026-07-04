//! 后台工作线程：隐藏窗口 + Win32 消息循环。
//! 承载全局热键（RegisterHotKey）、Win+V 低级键盘钩子、剪贴板监听、
//! 托盘图标，以及"窗口置顶 / 保持唤醒 / Grab移动 / 主题定时"这类纯 Win32 的模块逻辑。
//! 新增后台型模块时：在 `apply_hotkeys` 注册热键、在 `wndproc` 分发即可。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_DOWN, VK_LWIN, VK_MENU, VK_OEM_2, VK_RWIN,
    VK_SHIFT, VK_UP, VK_V,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, GetAncestor, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowRect, IsZoomed, KillTimer, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
    SetWindowPos, SetWindowsHookExW, TrackPopupMenu, TranslateMessage, UnhookWindowsHookEx,
    GA_ROOT, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, MF_CHECKED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, MSLLHOOKSTRUCT, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, TPM_RETURNCMD, TPM_RIGHTBUTTON, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_TIMER, WINDOW_STYLE, WNDCLASSW,
    WindowFromPoint, WS_OVERLAPPED,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};

use crate::{config, display, history, post_event, theme, topmost, AppEvent};

pub const WM_APP_TRAY: u32 = WM_APP + 1;
pub const WM_APP_CLIPKEY: u32 = WM_APP + 2;
pub const WM_APP_REREG: u32 = WM_APP + 3;
/// wparam：0 = 关闭，usize::MAX = 无限期，其他 = 分钟数
pub const WM_APP_AWAKE: u32 = WM_APP + 4;
pub const WM_APP_QUIT: u32 = WM_APP + 5;
pub const WM_APP_MOUSE_MARK: u32 = WM_APP + 6;
/// Grab移动：wparam = x, lparam = y（屏幕坐标）
pub const WM_APP_GRAB: u32 = WM_APP + 7;
/// 亮度：wparam 1 = 增，0 = 减
pub const WM_APP_BRIGHT: u32 = WM_APP + 8;
/// 取消全部置顶（设置页触发）
pub const WM_APP_UNPIN_ALL: u32 = WM_APP + 9;
/// 手动切换亮/暗主题
pub const WM_APP_THEME_TOGGLE: u32 = WM_APP + 10;

const HK_OCR: i32 = 2;
const HK_PICKER: i32 = 3;
const HK_TOPMOST: i32 = 4;
const HK_RULER: i32 = 5;
const HK_SHORTCUT_GUIDE: i32 = 6;
const HK_FIND_MOUSE: i32 = 7;
const HK_CROP_LOCK: i32 = 8;
const HK_PRESENTATION: i32 = 9;
const HK_THEME: i32 = 10;
const HK_PALETTE: i32 = 11;
const HK_BRIGHT_UP: i32 = 12;
const HK_BRIGHT_DOWN: i32 = 13;

const MENU_CLIP: u32 = 1;
const MENU_SETTINGS: u32 = 2;
const MENU_RULER: u32 = 4;
const MENU_GUIDE: u32 = 5;
const MENU_FIND_MOUSE: u32 = 6;
const MENU_CROP_LOCK: u32 = 7;
const MENU_QUIT: u32 = 8;
const MENU_PALETTE: u32 = 9;
const MENU_THEME: u32 = 10;
const MENU_PRESENT: u32 = 11;
const MENU_AWAKE_OFF: u32 = 20;
const MENU_AWAKE_INF: u32 = 21;
const MENU_AWAKE_30: u32 = 22;
const MENU_AWAKE_60: u32 = 23;
const MENU_AWAKE_120: u32 = 24;

const TIMER_AWAKE: usize = 1;
const TIMER_THEME: usize = 2;

static MSG_HWND: AtomicIsize = AtomicIsize::new(0);
/// 由本程序自己写入剪贴板时 +1，监听回调据此忽略自触发事件
pub static SUPPRESS_CLIPBOARD: AtomicI32 = AtomicI32::new(0);
static CLIP_TAKEOVER: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicI32 = AtomicI32::new(0);
static MOUSE_CLICK_HIGHLIGHT: AtomicBool = AtomicBool::new(false);
/// 演示模式：临时开启鼠标点击高亮（Win+Shift+H 切换，不写配置）
pub static PRESENTATION: AtomicBool = AtomicBool::new(false);
static CLIP_GUARD_UNTIL: AtomicU32 = AtomicU32::new(0);
static LAST_MOUSE_MARK_TICK: AtomicU32 = AtomicU32::new(0);

// 保持唤醒：0 = 关，1 = 无限期，2 = 定时
static AWAKE_MODE: AtomicU32 = AtomicU32::new(0);
static AWAKE_DEADLINE: AtomicU32 = AtomicU32::new(0);

// 主题定时：上次计算的期望状态（-1 未知，0 暗，1 亮）。
// 只在期望状态翻转时执行切换，尊重用户在切换点之间的手动修改。
static THEME_LAST_DESIRED: AtomicI32 = AtomicI32::new(-1);

// Grab And Move
static GRAB_ENABLED: AtomicBool = AtomicBool::new(false);
static GRAB_MODIFIER: AtomicU32 = AtomicU32::new(0);
/// 0 = 空闲，1 = 移动中，2 = 调整大小中
static GRAB_STATE: AtomicU32 = AtomicU32::new(0);
static GRAB_TARGET: AtomicIsize = AtomicIsize::new(0);
static GRAB_START_X: AtomicI32 = AtomicI32::new(0);
static GRAB_START_Y: AtomicI32 = AtomicI32::new(0);
static GRAB_ORIG_L: AtomicI32 = AtomicI32::new(0);
static GRAB_ORIG_T: AtomicI32 = AtomicI32::new(0);
static GRAB_ORIG_W: AtomicI32 = AtomicI32::new(0);
static GRAB_ORIG_H: AtomicI32 = AtomicI32::new(0);
static GRAB_LAST_POST: AtomicU32 = AtomicU32::new(0);

/// 键盘钩子去抖：按住不放产生的重复按键只触发一次动作
static LAST_FIRE_TICK: [AtomicU32; 16] = [
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
];

// RegisterHotKey 失败时（快捷键被其他程序占用）自动降级：改由键盘钩子拦截
static HOOK_OCR: AtomicBool = AtomicBool::new(false);
static HOOK_PICKER: AtomicBool = AtomicBool::new(false);
static HOOK_TOPMOST: AtomicBool = AtomicBool::new(false);
static HOOK_RULER: AtomicBool = AtomicBool::new(false);
static HOOK_SHORTCUT_GUIDE: AtomicBool = AtomicBool::new(false);
static HOOK_FIND_MOUSE: AtomicBool = AtomicBool::new(false);
static HOOK_CROP_LOCK: AtomicBool = AtomicBool::new(false);
static HOOK_PRESENTATION: AtomicBool = AtomicBool::new(false);
static HOOK_THEME: AtomicBool = AtomicBool::new(false);
static HOOK_PALETTE: AtomicBool = AtomicBool::new(false);
static HOOK_BRIGHT_UP: AtomicBool = AtomicBool::new(false);
static HOOK_BRIGHT_DOWN: AtomicBool = AtomicBool::new(false);

/// 键盘钩子兜底表：Win + (shift/ctrl 组合) + vk → 热键 id
struct Fallback {
    vk: u32,
    shift: bool,
    ctrl: bool,
    hook: &'static AtomicBool,
    hk: i32,
    action: usize, // 去抖槽位
}

fn fallbacks() -> [Fallback; 12] {
    [
        Fallback { vk: 'T' as u32, shift: true, ctrl: false, hook: &HOOK_OCR, hk: HK_OCR, action: 1 },
        Fallback { vk: 'C' as u32, shift: true, ctrl: false, hook: &HOOK_PICKER, hk: HK_PICKER, action: 2 },
        Fallback { vk: 'T' as u32, shift: false, ctrl: true, hook: &HOOK_TOPMOST, hk: HK_TOPMOST, action: 3 },
        Fallback { vk: 'M' as u32, shift: true, ctrl: true, hook: &HOOK_RULER, hk: HK_RULER, action: 4 },
        Fallback { vk: VK_OEM_2.0 as u32, shift: true, ctrl: false, hook: &HOOK_SHORTCUT_GUIDE, hk: HK_SHORTCUT_GUIDE, action: 5 },
        Fallback { vk: 'F' as u32, shift: true, ctrl: false, hook: &HOOK_FIND_MOUSE, hk: HK_FIND_MOUSE, action: 6 },
        Fallback { vk: 'S' as u32, shift: true, ctrl: true, hook: &HOOK_CROP_LOCK, hk: HK_CROP_LOCK, action: 7 },
        Fallback { vk: 'H' as u32, shift: true, ctrl: false, hook: &HOOK_PRESENTATION, hk: HK_PRESENTATION, action: 8 },
        Fallback { vk: 'D' as u32, shift: true, ctrl: true, hook: &HOOK_THEME, hk: HK_THEME, action: 9 },
        Fallback { vk: 'P' as u32, shift: true, ctrl: false, hook: &HOOK_PALETTE, hk: HK_PALETTE, action: 10 },
        Fallback { vk: VK_UP.0 as u32, shift: true, ctrl: true, hook: &HOOK_BRIGHT_UP, hk: HK_BRIGHT_UP, action: 11 },
        Fallback { vk: VK_DOWN.0 as u32, shift: true, ctrl: true, hook: &HOOK_BRIGHT_DOWN, hk: HK_BRIGHT_DOWN, action: 12 },
    ]
}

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
            WINDOW_STYLE(WS_OVERLAPPED.0),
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
    for f in fallbacks() {
        f.hook.store(false, Ordering::SeqCst);
    }
    MOUSE_CLICK_HIGHLIGHT.store(cfg.mouse_click_highlight, Ordering::SeqCst);
    GRAB_ENABLED.store(cfg.grab_move_enabled, Ordering::SeqCst);
    GRAB_MODIFIER.store(cfg.grab_move_modifier as u32, Ordering::SeqCst);

    unsafe {
        for id in HK_OCR..=HK_BRIGHT_DOWN {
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
        if cfg.mouse_click_highlight || cfg.mouse_find_enabled {
            reg(HK_PRESENTATION, MOD_WIN | MOD_SHIFT, 'H' as u32, &HOOK_PRESENTATION);
        }
        if cfg.light_switch_enabled {
            reg(HK_THEME, MOD_WIN | MOD_CONTROL | MOD_SHIFT, 'D' as u32, &HOOK_THEME);
        }
        if cfg.palette_enabled {
            reg(HK_PALETTE, MOD_WIN | MOD_SHIFT, 'P' as u32, &HOOK_PALETTE);
        }
        if cfg.display_ctrl_enabled {
            reg(HK_BRIGHT_UP, MOD_WIN | MOD_CONTROL | MOD_SHIFT, VK_UP.0 as u32, &HOOK_BRIGHT_UP);
            reg(HK_BRIGHT_DOWN, MOD_WIN | MOD_CONTROL | MOD_SHIFT, VK_DOWN.0 as u32, &HOOK_BRIGHT_DOWN);
        }
        post_event(AppEvent::HotkeyWarning(String::new()));

        // 主题定时器：仅调度模式下开启（60 秒粒度足够）
        let _ = KillTimer(Some(hwnd), TIMER_THEME);
        THEME_LAST_DESIRED.store(-1, Ordering::SeqCst);
        if cfg.light_switch_enabled && cfg.light_switch_mode > 0 {
            SetTimer(Some(hwnd), TIMER_THEME, 60_000, None);
            theme_tick(); // 配置变化立即生效一次
        }

        // 置顶边框配置可能变化
        topmost::refresh_borders();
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
            if win && !alt {
                // Win+V 接管
                if vk == VK_V.0 as u32 && !shift && !ctrl && CLIP_TAKEOVER.load(Ordering::SeqCst)
                {
                    arm_clip_guard();
                    if debounced(0) {
                        crate::input::send_dummy_key();
                        let _ = PostMessageW(
                            Some(msg_hwnd()),
                            WM_APP_CLIPKEY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return LRESULT(1);
                }
                // 表驱动的热键兜底
                for f in fallbacks() {
                    if vk == f.vk
                        && shift == f.shift
                        && ctrl == f.ctrl
                        && f.hook.load(Ordering::SeqCst)
                    {
                        if debounced(f.action) {
                            // 哑键让 shell 认为这次 Win 按键"已被使用"，避免弹出开始菜单
                            crate::input::send_dummy_key();
                            let _ = PostMessageW(
                                Some(msg_hwnd()),
                                WM_HOTKEY,
                                WPARAM(f.hk as usize),
                                LPARAM(0),
                            );
                        }
                        // 去抖窗口内的重复按键也吞掉，防止长按漏给系统
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

// ---------- 鼠标钩子：点击高亮 + Grab And Move ----------

fn grab_modifier_held() -> bool {
    let pressed = |vk: i32| unsafe { (GetAsyncKeyState(vk) as u16) & 0x8000 != 0 };
    let alt = pressed(VK_MENU.0 as i32);
    let ctrl = pressed(VK_CONTROL.0 as i32);
    let shift = pressed(VK_SHIFT.0 as i32);
    let win = pressed(VK_LWIN.0 as i32) || pressed(VK_RWIN.0 as i32);
    if win || !alt {
        return false;
    }
    match GRAB_MODIFIER.load(Ordering::SeqCst) {
        1 => ctrl && !shift,
        2 => shift && !ctrl,
        _ => !ctrl && !shift,
    }
}

/// Grab 开始检查：目标窗口有效、非本进程、非最大化、非排除/全屏。
/// 返回 true 表示接管本次拖动。
fn grab_begin(pt: POINT, resize: bool) -> bool {
    unsafe {
        let hwnd = WindowFromPoint(pt);
        if hwnd.is_invalid() {
            return false;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(root, Some(&mut pid));
        if pid == std::process::id() {
            return false;
        }
        let class = topmost::window_class_name(root);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        if IsZoomed(root).as_bool() {
            return false; // 最大化窗口不拖动，避免布局错乱
        }
        let cfg = config::get();
        if cfg.topmost_fullscreen_protect && topmost::is_fullscreen(root) {
            return false;
        }
        if topmost::matches_exclusion(&cfg.grab_move_exclude, root) {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(root, &mut rect).is_err() {
            return false;
        }
        GRAB_TARGET.store(root.0 as isize, Ordering::SeqCst);
        GRAB_START_X.store(pt.x, Ordering::SeqCst);
        GRAB_START_Y.store(pt.y, Ordering::SeqCst);
        GRAB_ORIG_L.store(rect.left, Ordering::SeqCst);
        GRAB_ORIG_T.store(rect.top, Ordering::SeqCst);
        GRAB_ORIG_W.store(rect.right - rect.left, Ordering::SeqCst);
        GRAB_ORIG_H.store(rect.bottom - rect.top, Ordering::SeqCst);
        GRAB_STATE.store(if resize { 2 } else { 1 }, Ordering::SeqCst);
        true
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = wparam.0 as u32;
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let injected = ms.flags & LLMHF_INJECTED != 0;

        // ---- Grab And Move ----
        if !injected && GRAB_ENABLED.load(Ordering::SeqCst) {
            let state = GRAB_STATE.load(Ordering::SeqCst);
            match msg {
                WM_LBUTTONDOWN | WM_RBUTTONDOWN if state == 0 && grab_modifier_held() => {
                    if grab_begin(ms.pt, msg == WM_RBUTTONDOWN) {
                        return LRESULT(1); // 吞掉按下，不传给目标窗口
                    }
                }
                WM_MOUSEMOVE if state != 0 => {
                    // 10ms 节流；实际 SetWindowPos 由 worker 消息循环执行
                    let now = tick();
                    let last = GRAB_LAST_POST.load(Ordering::SeqCst);
                    if now.wrapping_sub(last) >= 10 {
                        GRAB_LAST_POST.store(now, Ordering::SeqCst);
                        let _ = PostMessageW(
                            Some(msg_hwnd()),
                            WM_APP_GRAB,
                            WPARAM(ms.pt.x as isize as usize),
                            LPARAM(ms.pt.y as isize),
                        );
                    }
                }
                WM_LBUTTONUP if state == 1 => {
                    GRAB_STATE.store(0, Ordering::SeqCst);
                    return LRESULT(1);
                }
                WM_RBUTTONUP if state == 2 => {
                    GRAB_STATE.store(0, Ordering::SeqCst);
                    return LRESULT(1);
                }
                _ => {}
            }
        }

        // ---- 点击高亮 ----
        if (MOUSE_CLICK_HIGHLIGHT.load(Ordering::SeqCst) || PRESENTATION.load(Ordering::SeqCst))
            && GRAB_STATE.load(Ordering::SeqCst) == 0
            && (msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN)
        {
            let now = tick();
            let last = LAST_MOUSE_MARK_TICK.load(Ordering::SeqCst);
            if now.wrapping_sub(last) > 80 {
                LAST_MOUSE_MARK_TICK.store(now, Ordering::SeqCst);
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

// ---------- 保持唤醒 ----------

fn apply_awake_state(hwnd: HWND, on: bool) {
    unsafe {
        if on {
            let mut flags = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;
            if config::get().awake_keep_display {
                flags |= ES_DISPLAY_REQUIRED;
            }
            SetThreadExecutionState(flags);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
            let _ = KillTimer(Some(hwnd), TIMER_AWAKE);
        }
    }
}

fn awake_remaining_secs() -> u32 {
    if AWAKE_MODE.load(Ordering::SeqCst) != 2 {
        return 0;
    }
    let deadline = AWAKE_DEADLINE.load(Ordering::SeqCst);
    let diff = deadline.wrapping_sub(tick());
    if diff >= 0x8000_0000 {
        0
    } else {
        diff / 1000
    }
}

fn notify_awake() {
    let mode = AWAKE_MODE.load(Ordering::SeqCst);
    post_event(AppEvent::AwakeChanged {
        on: mode != 0,
        mode: mode as u8,
        remaining_secs: awake_remaining_secs(),
    });
}

fn set_awake(hwnd: HWND, request: usize) {
    match request {
        0 => {
            AWAKE_MODE.store(0, Ordering::SeqCst);
            apply_awake_state(hwnd, false);
        }
        usize::MAX => {
            AWAKE_MODE.store(1, Ordering::SeqCst);
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_AWAKE);
            }
            apply_awake_state(hwnd, true);
        }
        minutes => {
            AWAKE_MODE.store(2, Ordering::SeqCst);
            AWAKE_DEADLINE.store(
                tick().wrapping_add((minutes as u32).saturating_mul(60_000)),
                Ordering::SeqCst,
            );
            apply_awake_state(hwnd, true);
            unsafe {
                SetTimer(Some(hwnd), TIMER_AWAKE, 1000, None);
            }
        }
    }
    notify_awake();
}

// ---------- 主题定时 ----------

fn theme_tick() {
    let cfg = config::get();
    if !cfg.light_switch_enabled || cfg.light_switch_mode == 0 {
        return;
    }
    let Some(desired) = theme::desired_now(&cfg) else { return };
    let desired_i = desired as i32;
    let last = THEME_LAST_DESIRED.swap(desired_i, Ordering::SeqCst);
    if last != desired_i && theme::is_light() != desired {
        if theme::set_light(desired).is_ok() {
            balloon(if desired { "已切换到亮色主题" } else { "已切换到暗色主题" });
        }
    }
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
                HK_TOPMOST => {
                    let fg = GetForegroundWindow();
                    if !fg.is_invalid() {
                        let text = topmost::toggle(fg);
                        tray_balloon(hwnd, &text);
                        post_event(AppEvent::TopmostChanged);
                    }
                }
                HK_RULER => post_event(AppEvent::RulerCapture),
                HK_SHORTCUT_GUIDE => post_event(AppEvent::ShortcutGuide),
                HK_FIND_MOUSE => post_event(AppEvent::FindMouse),
                HK_CROP_LOCK => post_event(AppEvent::CropLockCapture),
                HK_PRESENTATION => toggle_presentation(),
                HK_THEME => {
                    let _ = PostMessageW(Some(hwnd), WM_APP_THEME_TOGGLE, WPARAM(0), LPARAM(0));
                }
                HK_PALETTE => {
                    let prev = GetForegroundWindow();
                    post_event(AppEvent::Palette { prev_fg: prev.0 as isize });
                }
                HK_BRIGHT_UP => {
                    let _ = PostMessageW(Some(hwnd), WM_APP_BRIGHT, WPARAM(1), LPARAM(0));
                }
                HK_BRIGHT_DOWN => {
                    let _ = PostMessageW(Some(hwnd), WM_APP_BRIGHT, WPARAM(0), LPARAM(0));
                }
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
            // 唤醒开着时，keep_display 变化需要重新应用
            if AWAKE_MODE.load(Ordering::SeqCst) != 0 {
                apply_awake_state(hwnd, true);
                if AWAKE_MODE.load(Ordering::SeqCst) == 2 {
                    SetTimer(Some(hwnd), TIMER_AWAKE, 1000, None);
                }
            }
            LRESULT(0)
        }
        WM_APP_AWAKE => {
            set_awake(hwnd, wparam.0);
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_AWAKE => {
                    if AWAKE_MODE.load(Ordering::SeqCst) == 2 && awake_remaining_secs() == 0 {
                        set_awake(hwnd, 0);
                        tray_balloon(hwnd, "保持唤醒已到期，已恢复系统默认电源行为");
                    } else {
                        notify_awake();
                    }
                }
                TIMER_THEME => theme_tick(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_MOUSE_MARK => {
            post_event(AppEvent::MouseMark {
                x: wparam.0 as isize as i32,
                y: lparam.0 as i32,
            });
            LRESULT(0)
        }
        WM_APP_GRAB => {
            let state = GRAB_STATE.load(Ordering::SeqCst);
            let target = GRAB_TARGET.load(Ordering::SeqCst);
            if state != 0 && target != 0 {
                let (px, py) = (wparam.0 as isize as i32, lparam.0 as i32);
                let dx = px - GRAB_START_X.load(Ordering::SeqCst);
                let dy = py - GRAB_START_Y.load(Ordering::SeqCst);
                let hwnd_t = HWND(target as *mut _);
                if state == 1 {
                    let _ = SetWindowPos(
                        hwnd_t,
                        None,
                        GRAB_ORIG_L.load(Ordering::SeqCst) + dx,
                        GRAB_ORIG_T.load(Ordering::SeqCst) + dy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                } else {
                    let _ = SetWindowPos(
                        hwnd_t,
                        None,
                        0,
                        0,
                        (GRAB_ORIG_W.load(Ordering::SeqCst) + dx).max(160),
                        (GRAB_ORIG_H.load(Ordering::SeqCst) + dy).max(120),
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                }
            }
            LRESULT(0)
        }
        WM_APP_BRIGHT => {
            let delta = if wparam.0 == 1 { 10 } else { -10 };
            // DDC 操作可能阻塞数百毫秒，放后台线程
            std::thread::spawn(move || match display::adjust_at_cursor(delta) {
                Some((name, pct)) => balloon(&format!("{name} 亮度：{pct}%")),
                None => balloon("当前显示器不支持 DDC/CI 亮度调节"),
            });
            LRESULT(0)
        }
        WM_APP_UNPIN_ALL => {
            topmost::unpin_all();
            post_event(AppEvent::TopmostChanged);
            LRESULT(0)
        }
        WM_APP_THEME_TOGGLE => {
            match theme::toggle() {
                Ok(light) => {
                    tray_balloon(hwnd, if light { "已切换到亮色主题" } else { "已切换到暗色主题" })
                }
                Err(e) => tray_balloon(hwnd, &format!("主题切换失败：{e}")),
            }
            LRESULT(0)
        }
        WM_APP_QUIT => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            topmost::shutdown();
            remove_tray(hwnd);
            let _ = RemoveClipboardFormatListener(hwnd);
            SetThreadExecutionState(ES_CONTINUOUS);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 切换演示模式（临时点击高亮），可从主线程（命令面板）或托盘调用
pub fn toggle_presentation() {
    let on = !PRESENTATION.load(Ordering::SeqCst);
    PRESENTATION.store(on, Ordering::SeqCst);
    balloon(if on { "演示模式已开启（点击高亮）" } else { "演示模式已关闭" });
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
        let cfg = config::get();
        let _ = AppendMenuW(menu, MF_STRING, MENU_CLIP as usize, w!("剪贴板历史\tWin+V"));
        if cfg.palette_enabled {
            let _ = AppendMenuW(menu, MF_STRING, MENU_PALETTE as usize, w!("命令面板\tWin+Shift+P"));
        }
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS as usize, w!("设置"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_GUIDE as usize, w!("快捷键面板\tWin+Shift+/"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_RULER as usize, w!("屏幕尺\tWin+Ctrl+Shift+M"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_CROP_LOCK as usize, w!("静态截图窗口\tWin+Ctrl+Shift+S"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_FIND_MOUSE as usize, w!("查找鼠标\tWin+Shift+F"));
        let present_flags = if PRESENTATION.load(Ordering::SeqCst) {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, present_flags, MENU_PRESENT as usize, w!("演示模式（点击高亮）\tWin+Shift+H"));
        if cfg.light_switch_enabled {
            let _ = AppendMenuW(menu, MF_STRING, MENU_THEME as usize, w!("切换亮/暗主题\tWin+Ctrl+Shift+D"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        // 保持唤醒子菜单
        let awake_menu = CreatePopupMenu().unwrap_or_default();
        let mode = AWAKE_MODE.load(Ordering::SeqCst);
        let check = |m: u32| if mode == m { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(awake_menu, check(0), MENU_AWAKE_OFF as usize, w!("关闭"));
        let _ = AppendMenuW(awake_menu, check(1), MENU_AWAKE_INF as usize, w!("直到手动关闭"));
        let timed = if mode == 2 { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(awake_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(awake_menu, timed, MENU_AWAKE_30 as usize, w!("30 分钟"));
        let _ = AppendMenuW(awake_menu, MF_STRING, MENU_AWAKE_60 as usize, w!("1 小时"));
        let _ = AppendMenuW(awake_menu, MF_STRING, MENU_AWAKE_120 as usize, w!("2 小时"));
        let awake_label = if mode == 0 { w!("保持唤醒") } else { w!("保持唤醒（已开启）") };
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            awake_menu.0 as usize,
            awake_label,
        );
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
            MENU_PALETTE => post_event(AppEvent::Palette { prev_fg: 0 }),
            MENU_THEME => {
                let _ = PostMessageW(Some(hwnd), WM_APP_THEME_TOGGLE, WPARAM(0), LPARAM(0));
            }
            MENU_PRESENT => toggle_presentation(),
            MENU_AWAKE_OFF => set_awake(hwnd, 0),
            MENU_AWAKE_INF => set_awake(hwnd, usize::MAX),
            MENU_AWAKE_30 => set_awake(hwnd, 30),
            MENU_AWAKE_60 => set_awake(hwnd, 60),
            MENU_AWAKE_120 => set_awake(hwnd, 120),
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
        let info = windows::Win32::UI::WindowsAndMessaging::ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        };
        let icon = windows::Win32::UI::WindowsAndMessaging::CreateIconIndirect(&info)
            .unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}
