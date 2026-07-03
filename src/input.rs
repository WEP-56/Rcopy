use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId,
    SetForegroundWindow, SetWindowLongW, GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

fn key_event(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                ..Default::default()
            },
        },
    }
}

fn send(inputs: &[INPUT]) {
    unsafe {
        SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 松开所有仍被按住的修饰键（用户触发热键后 Win/Shift 等往往还按着，
/// 若不先松开，注入的 Ctrl+V 会被目标程序看成 Win+Ctrl+Shift+V）
pub fn release_modifiers() {
    let mut inputs = Vec::new();
    for vk in [VK_LWIN, VK_RWIN, VK_SHIFT, VK_CONTROL, VK_MENU] {
        if unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000 != 0 {
            inputs.push(key_event(vk, true));
        }
    }
    if !inputs.is_empty() {
        send(&inputs);
    }
}

/// 注入 Ctrl+V
pub fn send_ctrl_v() {
    release_modifiers();
    send(&[
        key_event(VK_CONTROL, false),
        key_event(VK_V, false),
        key_event(VK_V, true),
        key_event(VK_CONTROL, true),
    ]);
}

/// 吞掉 Win+V 后注入一个哑键，防止松开 Win 键时弹出开始菜单
/// （与 PowerToys Keyboard Manager 相同的技巧，VK 0xFF 未被分配）
pub fn send_dummy_key() {
    let vk = VIRTUAL_KEY(0xFF);
    send(&[key_event(vk, false), key_event(vk, true)]);
}

/// 把窗口强制带到前台并给键盘焦点。
/// 后台进程直接调 SetForegroundWindow 会被系统拒绝，
/// 经典解法：临时 AttachThreadInput 到当前前台窗口的线程共享输入状态。
pub fn force_foreground(hwnd: HWND) {
    unsafe {
        release_modifiers();
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.is_invalid() || fg == hwnd {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let attached = fg_tid != 0 && fg_tid != cur_tid;
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, true);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

/// 按标题查找本进程创建的顶层窗口
pub fn find_window_by_title(title: &str) -> Option<HWND> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())).ok() }
}

pub fn is_foreground(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

pub fn make_overlay_passthrough(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let ex = ex | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, ex as i32);
    }
}
