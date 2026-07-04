//! RCopy — Win11 系统增强工具（Rust + Slint，无 Web 技术）
//!
//! 线程模型：
//! - 主线程跑 Slint 事件循环，UI 窗口全部**按需创建、关闭即销毁**（低内存核心）
//! - worker 线程跑 Win32 消息循环（热键 / 键盘钩子 / 剪贴板监听 / 托盘）
//! - worker 通过 `post_event` + `invoke_from_event_loop` 把事件送回主线程
//!
//! 新增功能模块的接入点：
//! 1. `config.rs` 加配置字段
//! 2. `worker.rs::apply_hotkeys` 注册热键（或纯 Win32 逻辑直接在 wndproc 处理）
//! 3. `AppEvent` 加事件 + `App::drain_events` 分发
//! 4. `ui/app.slint` 加设置页

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod capture;
mod clipboard;
mod color;
mod config;
mod display;
mod history;
mod input;
mod ocr;
mod tempfiles;
mod theme;
mod topmost;
mod worker;
mod workspace;

slint::include_modules!();

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Mutex;

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, MessageBoxW, MB_ICONINFORMATION, MB_OK,
};

use capture::Shot;
use history::ClipData;

// ---------- worker → 主线程事件 ----------

pub enum AppEvent {
    ClipPopup { prev_fg: isize },
    ClipboardChanged,
    OcrCapture,
    PickerCapture,
    RulerCapture,
    ShortcutGuide,
    FindMouse,
    MouseMark { x: i32, y: i32 },
    CropLockCapture,
    /// Ok((识别文本, 备注)) / Err(错误)
    OcrDone(Result<(String, String), String>),
    OpenSettings,
    AwakeChanged { on: bool, mode: u8, remaining_secs: u32 },
    HotkeyWarning(String),
    Palette { prev_fg: isize },
    TopmostChanged,
    Quit,
}

static EVENTS: Mutex<VecDeque<AppEvent>> = Mutex::new(VecDeque::new());

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

pub fn post_event(ev: AppEvent) {
    EVENTS.lock().unwrap().push_back(ev);
    let _ = slint::invoke_from_event_loop(|| {
        let app = APP.with(|a| a.borrow().clone());
        if let Some(app) = app {
            app.drain_events();
        }
    });
}

// ---------- 主线程应用状态 ----------

/// 所有窗口组件均为 Option：用时创建（连同 GL 上下文），关闭即销毁。
/// 空闲状态下本进程没有任何窗口，内存占用只剩运行时基础开销。
struct App {
    settings: RefCell<Option<SettingsWindow>>,
    popup: RefCell<Option<ClipboardPopup>>,
    ocr_overlay: RefCell<Option<OcrOverlay>>,
    picker: RefCell<Option<PickerOverlay>>,
    ruler: RefCell<Option<RulerOverlay>>,
    crop_overlay: RefCell<Option<CropLockOverlay>>,
    ocr_result: RefCell<Option<OcrResultWindow>>,
    shortcut_guide: RefCell<Option<ShortcutGuideWindow>>,
    mouse_marker: RefCell<Option<MouseMarkerOverlay>>,
    crop_lock: RefCell<Option<CropLockWindow>>,
    crop_lock_image: RefCell<Option<(Vec<u8>, u32, u32, Vec<u8>)>>,
    color_editor: RefCell<Option<ColorEditorWindow>>,
    palette: RefCell<Option<PaletteWindow>>,
    /// 当前冻结帧（OCR / 吸色器 / 屏幕尺 / 静态截图共用）
    shot: RefCell<Option<Shot>>,
    /// 弹出剪贴板前的前台窗口，自动粘贴目标
    prev_fg: Cell<isize>,
    /// 命令面板打开前的前台窗口（剪贴板动作的粘贴目标）
    palette_prev_fg: Cell<isize>,
    /// 弹窗当前搜索词
    filter: RefCell<String>,
    /// 弹窗列表索引 → 历史条目 id
    visible: RefCell<Vec<u64>>,
    popup_watch_active: Cell<bool>,
    palette_watch_active: Cell<bool>,
    /// 命令面板列表索引 → 命令 id
    palette_visible: RefCell<Vec<u32>>,
    /// 吸色器当前颜色与上次采样点
    picked_color: Cell<(u8, u8, u8)>,
    last_sample: Cell<(i32, i32)>,
    /// 吸色器放大镜缩放级别（0..=4，数值越大越放大）与复制格式缓存
    picker_zoom: Cell<i32>,
    picker_fmt: Cell<u8>,
    picker_pos: Cell<(f32, f32)>,
    /// 颜色编辑器当前颜色
    editor_rgb: Cell<(u8, u8, u8)>,
    /// 最近一次 OCR 的裁剪图（重试用）
    last_ocr: RefCell<Option<(Vec<u8>, i32, i32)>>,
    mouse_marker_token: Cell<u32>,
    /// 快捷键面板搜索词
    guide_filter: RefCell<String>,
    /// OCR 语言下拉索引 → BCP-47 标签（0 = 跟随系统）
    ocr_lang_tags: RefCell<Vec<String>>,
    /// 亮度列表索引 → HMONITOR
    brightness_hmons: RefCell<Vec<isize>>,
    brightness_token: Cell<u32>,
    /// 工作区列表索引 → 原始名称
    workspace_names: RefCell<Vec<String>>,
    /// 设置窗口未打开时暂存的状态
    hotkey_warning: RefCell<String>,
    awake_on: Cell<bool>,
    awake_mode: Cell<u8>,
    awake_remaining: Cell<u32>,
}

fn main() -> Result<(), slint::PlatformError> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if !ensure_single_instance() {
        return Ok(());
    }
    config::init();
    history::init();
    std::thread::spawn(tempfiles::cleanup);

    let app = Rc::new(App {
        settings: RefCell::new(None),
        popup: RefCell::new(None),
        ocr_overlay: RefCell::new(None),
        picker: RefCell::new(None),
        ruler: RefCell::new(None),
        crop_overlay: RefCell::new(None),
        ocr_result: RefCell::new(None),
        shortcut_guide: RefCell::new(None),
        mouse_marker: RefCell::new(None),
        crop_lock: RefCell::new(None),
        crop_lock_image: RefCell::new(None),
        color_editor: RefCell::new(None),
        palette: RefCell::new(None),
        shot: RefCell::new(None),
        prev_fg: Cell::new(0),
        palette_prev_fg: Cell::new(0),
        filter: RefCell::new(String::new()),
        visible: RefCell::new(Vec::new()),
        popup_watch_active: Cell::new(false),
        palette_watch_active: Cell::new(false),
        palette_visible: RefCell::new(Vec::new()),
        picked_color: Cell::new((0, 0, 0)),
        last_sample: Cell::new((-1, -1)),
        picker_zoom: Cell::new(1),
        picker_fmt: Cell::new(0),
        picker_pos: Cell::new((0.0, 0.0)),
        editor_rgb: Cell::new((0, 120, 212)),
        last_ocr: RefCell::new(None),
        mouse_marker_token: Cell::new(0),
        guide_filter: RefCell::new(String::new()),
        ocr_lang_tags: RefCell::new(Vec::new()),
        brightness_hmons: RefCell::new(Vec::new()),
        brightness_token: Cell::new(0),
        workspace_names: RefCell::new(Vec::new()),
        hotkey_warning: RefCell::new(String::new()),
        awake_on: Cell::new(false),
        awake_mode: Cell::new(0),
        awake_remaining: Cell::new(0),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    worker::spawn();

    if !std::env::args().any(|a| a == "--silent") {
        app.show_settings();
    }

    slint::run_event_loop_until_quit()?;

    history::lock().save();
    worker::post_to_worker(worker::WM_APP_QUIT, 0);
    std::thread::sleep(std::time::Duration::from_millis(150));
    Ok(())
}

fn ensure_single_instance() -> bool {
    unsafe {
        let handle = CreateMutexW(None, true, w!("RCopy_SingleInstance_Mutex"));
        if handle.is_ok() && GetLastError() == ERROR_ALREADY_EXISTS {
            MessageBoxW(
                None,
                w!("RCopy 已在运行，请查看系统托盘图标。"),
                w!("RCopy"),
                MB_OK | MB_ICONINFORMATION,
            );
            return false;
        }
        // 有意泄漏句柄，保持互斥体存活到进程结束
        std::mem::forget(handle);
        true
    }
}

/// 大对象（截图纹理、窗口）销毁后把物理页还给系统，
/// 让任务管理器里的占用数字反映真实水位
fn trim_working_set() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

/// 按配置为窗口应用亮/暗配色（Slint 的 Palette 全局是按组件实例隔离的，
/// 每个窗口创建时都要设置一次；"跟随系统"不干预，交给 Slint 默认行为）
fn apply_palette<'a, C: ComponentHandle>(c: &'a C)
where
    ThemeBridge<'a>: slint::Global<'a, C>,
{
    let mode = config::get().ui_theme;
    if mode == 1 || mode == 2 {
        c.global::<ThemeBridge>().invoke_apply(mode as i32);
    }
}

/// 关闭弹窗后延迟粘贴到之前的前台窗口
fn auto_paste_to(prev: isize) {
    if prev == 0 {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(120));
        input::force_foreground(HWND(prev as *mut _));
        std::thread::sleep(std::time::Duration::from_millis(80));
        input::send_ctrl_v();
    });
}

impl App {
    fn drain_events(self: &Rc<Self>) {
        loop {
            let ev = EVENTS.lock().unwrap().pop_front();
            let Some(ev) = ev else { break };
            match ev {
                AppEvent::ClipPopup { prev_fg } => self.show_popup(prev_fg),
                AppEvent::ClipboardChanged => {
                    let popup = self.popup.borrow().as_ref().map(|p| p.clone_strong());
                    if let Some(p) = popup {
                        if p.window().is_visible() {
                            self.rebuild_popup(&p);
                        }
                    }
                }
                AppEvent::OcrCapture => self.start_ocr(),
                AppEvent::PickerCapture => self.start_picker(),
                AppEvent::RulerCapture => self.start_ruler(),
                AppEvent::ShortcutGuide => self.show_shortcut_guide(),
                AppEvent::FindMouse => self.find_mouse(),
                AppEvent::MouseMark { x, y } => self.show_click_marker(x, y),
                AppEvent::CropLockCapture => self.start_crop_lock(),
                AppEvent::OcrDone(res) => self.show_ocr_result(res),
                AppEvent::OpenSettings => self.show_settings(),
                AppEvent::AwakeChanged { on, mode, remaining_secs } => {
                    self.awake_on.set(on);
                    self.awake_mode.set(mode);
                    self.awake_remaining.set(remaining_secs);
                    if let Some(s) = self.settings.borrow().as_ref() {
                        s.set_awake_active(on);
                        s.set_awake_status(self.awake_status_text().into());
                    }
                }
                AppEvent::HotkeyWarning(text) => {
                    if let Some(s) = self.settings.borrow().as_ref() {
                        s.set_hotkey_warning(text.clone().into());
                    }
                    *self.hotkey_warning.borrow_mut() = text;
                }
                AppEvent::Palette { prev_fg } => self.show_palette(prev_fg),
                AppEvent::TopmostChanged => self.refresh_topmost_list(),
                AppEvent::Quit => {
                    let _ = slint::quit_event_loop();
                }
            }
        }
    }

    fn awake_status_text(&self) -> String {
        match self.awake_mode.get() {
            1 => "无限期保持唤醒中（直到手动关闭）".into(),
            2 => {
                let r = self.awake_remaining.get();
                format!("定时保持唤醒中 · 剩余 {}:{:02}:{:02}", r / 3600, r % 3600 / 60, r % 60)
            }
            _ => "未开启，使用系统默认电源计划".into(),
        }
    }

    // ---------- 设置窗口 ----------

    fn ensure_settings(self: &Rc<Self>) -> SettingsWindow {
        if let Some(s) = self.settings.borrow().as_ref() {
            return s.clone_strong();
        }
        let s = SettingsWindow::new().expect("create settings window");
        apply_palette(&s);
        let cfg = config::get();
        s.set_ui_theme(cfg.ui_theme as i32);
        s.set_clip_enabled(cfg.clip_enabled);
        s.set_clip_auto_paste(cfg.clip_auto_paste);
        s.set_clip_max_text(cfg.clip_max_text as i32);
        s.set_clip_max_image(cfg.clip_max_image as i32);
        s.set_clip_default_action(cfg.clip_default_action as i32);
        s.set_ocr_enabled(cfg.ocr_enabled);
        s.set_picker_enabled(cfg.picker_enabled);
        s.set_picker_format(cfg.picker_format as i32);
        s.set_topmost_enabled(cfg.topmost_enabled);
        s.set_topmost_border(cfg.topmost_border);
        s.set_topmost_border_color(cfg.topmost_border_color.clone().into());
        s.set_topmost_border_thickness(cfg.topmost_border_thickness as i32);
        s.set_topmost_border_opacity(cfg.topmost_border_opacity as i32);
        s.set_topmost_fullscreen_protect(cfg.topmost_fullscreen_protect);
        s.set_topmost_exclude(cfg.topmost_exclude.clone().into());
        s.set_awake_keep_display(cfg.awake_keep_display);
        s.set_ruler_enabled(cfg.ruler_enabled);
        s.set_shortcut_guide_enabled(cfg.shortcut_guide_enabled);
        s.set_mouse_find_enabled(cfg.mouse_find_enabled);
        s.set_mouse_click_highlight(cfg.mouse_click_highlight);
        s.set_mouse_highlight_color(cfg.mouse_highlight_color.clone().into());
        s.set_mouse_highlight_radius(cfg.mouse_highlight_radius as i32);
        s.set_mouse_highlight_duration(cfg.mouse_highlight_duration as i32);
        s.set_crop_lock_enabled(cfg.crop_lock_enabled);
        s.set_palette_enabled(cfg.palette_enabled);
        s.set_grab_move_enabled(cfg.grab_move_enabled);
        s.set_grab_move_modifier(cfg.grab_move_modifier as i32);
        s.set_grab_move_exclude(cfg.grab_move_exclude.clone().into());
        s.set_light_switch_enabled(cfg.light_switch_enabled);
        s.set_light_switch_mode(cfg.light_switch_mode as i32);
        s.set_light_time_light(cfg.light_time_light.clone().into());
        s.set_light_time_dark(cfg.light_time_dark.clone().into());
        s.set_light_lat(format!("{}", cfg.light_lat).into());
        s.set_light_lon(format!("{}", cfg.light_lon).into());
        s.set_display_ctrl_enabled(cfg.display_ctrl_enabled);
        s.set_autostart(cfg.autostart);
        s.set_ocr_langs(ocr::available_languages().into());
        s.set_awake_active(self.awake_on.get());
        s.set_awake_status(self.awake_status_text().into());
        s.set_hotkey_warning(self.hotkey_warning.borrow().clone().into());
        s.set_picker_history(color_history_model());

        // OCR 语言下拉：0 = 跟随系统
        {
            let langs = ocr::language_list();
            let mut names = vec![SharedString::from("跟随系统")];
            let mut tags = vec![String::new()];
            let mut idx = 0;
            for (i, (tag, name)) in langs.iter().enumerate() {
                if *tag == cfg.ocr_language {
                    idx = i as i32 + 1;
                }
                names.push(format!("{name}（{tag}）").into());
                tags.push(tag.clone());
            }
            s.set_ocr_lang_names(ModelRc::new(VecModel::from(names)));
            s.set_ocr_lang_index(idx);
            *self.ocr_lang_tags.borrow_mut() = tags;
        }

        let app = self.clone();
        s.on_config_changed(move || {
            let slot = app.settings.borrow();
            let Some(s) = slot.as_ref() else { return };
            let autostart = s.get_autostart();
            let lang_idx = s.get_ocr_lang_index().max(0) as usize;
            let lang_tag = app
                .ocr_lang_tags
                .borrow()
                .get(lang_idx)
                .cloned()
                .unwrap_or_default();
            config::update(|c| {
                c.clip_enabled = s.get_clip_enabled();
                c.clip_auto_paste = s.get_clip_auto_paste();
                c.clip_max_text = s.get_clip_max_text().max(1) as usize;
                c.clip_max_image = s.get_clip_max_image().max(0) as usize;
                c.clip_default_action = s.get_clip_default_action().clamp(0, 2) as u8;
                c.ocr_enabled = s.get_ocr_enabled();
                c.ocr_language = lang_tag;
                c.picker_enabled = s.get_picker_enabled();
                c.picker_format = s.get_picker_format().clamp(0, 4) as u8;
                c.topmost_enabled = s.get_topmost_enabled();
                c.topmost_border = s.get_topmost_border();
                c.topmost_border_color = s.get_topmost_border_color().to_string();
                c.topmost_border_thickness = s.get_topmost_border_thickness().clamp(1, 12) as u32;
                c.topmost_border_opacity = s.get_topmost_border_opacity().clamp(10, 100) as u32;
                c.topmost_fullscreen_protect = s.get_topmost_fullscreen_protect();
                c.topmost_exclude = s.get_topmost_exclude().to_string();
                c.awake_keep_display = s.get_awake_keep_display();
                c.ruler_enabled = s.get_ruler_enabled();
                c.shortcut_guide_enabled = s.get_shortcut_guide_enabled();
                c.mouse_find_enabled = s.get_mouse_find_enabled();
                c.mouse_click_highlight = s.get_mouse_click_highlight();
                c.mouse_highlight_color = s.get_mouse_highlight_color().to_string();
                c.mouse_highlight_radius = s.get_mouse_highlight_radius().clamp(8, 90) as u32;
                c.mouse_highlight_duration = s.get_mouse_highlight_duration().clamp(150, 3000) as u32;
                c.crop_lock_enabled = s.get_crop_lock_enabled();
                c.palette_enabled = s.get_palette_enabled();
                c.grab_move_enabled = s.get_grab_move_enabled();
                c.grab_move_modifier = s.get_grab_move_modifier().clamp(0, 2) as u8;
                c.grab_move_exclude = s.get_grab_move_exclude().to_string();
                c.light_switch_enabled = s.get_light_switch_enabled();
                c.light_switch_mode = s.get_light_switch_mode().clamp(0, 2) as u8;
                c.light_time_light = s.get_light_time_light().to_string();
                c.light_time_dark = s.get_light_time_dark().to_string();
                c.light_lat = s.get_light_lat().to_string().trim().parse().unwrap_or(c.light_lat);
                c.light_lon = s.get_light_lon().to_string().trim().parse().unwrap_or(c.light_lon);
                c.display_ctrl_enabled = s.get_display_ctrl_enabled();
                c.ui_theme = s.get_ui_theme().clamp(0, 2) as u8;
                c.autostart = autostart;
            });
            // 主题变化立即作用于设置窗口本身；其余窗口按需创建时生效
            apply_palette(s);
            drop(slot);
            autostart::apply(autostart);
            worker::post_to_worker(worker::WM_APP_REREG, 0);
        });

        s.on_clear_history(move || {
            let mut h = history::lock();
            h.clear();
            h.save();
        });

        s.on_toggle_awake(move |on| {
            worker::post_to_worker(worker::WM_APP_AWAKE, if on { usize::MAX } else { 0 });
        });

        s.on_awake_for(move |minutes| {
            if minutes > 0 {
                worker::post_to_worker(worker::WM_APP_AWAKE, minutes as usize);
            }
        });

        s.on_awake_until_time(move |text| {
            let Some(target) = config::parse_hhmm(&text) else {
                worker::balloon("时间格式无效，请使用 HH:MM（如 22:30）");
                return;
            };
            let now = theme::local_minutes();
            let delta = if target > now { target - now } else { target + 1440 - now };
            worker::post_to_worker(worker::WM_APP_AWAKE, delta.max(1) as usize);
        });

        let app = self.clone();
        s.on_open_shortcut_guide(move || app.show_shortcut_guide());

        let app = self.clone();
        s.on_start_ruler(move || app.start_ruler());

        let app = self.clone();
        s.on_find_mouse(move || app.find_mouse());

        let app = self.clone();
        s.on_start_crop_lock(move || app.start_crop_lock());

        s.on_copy_color(move |hex| {
            let fmt = config::get().picker_format;
            let text = match color::parse_hex(&hex) {
                Some((r, g, b)) => color::format(fmt, r, g, b),
                None => hex.to_string(),
            };
            worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            worker::balloon(&format!("已复制 {}", text));
        });

        let app = self.clone();
        s.on_clear_color_history(move || {
            config::update(|c| c.picker_history.clear());
            if let Some(s) = app.settings.borrow().as_ref() {
                s.set_picker_history(color_history_model());
            }
        });

        let app = self.clone();
        s.on_open_color_editor(move || {
            let (r, g, b) = app.editor_rgb.get();
            app.show_color_editor(r, g, b);
        });

        let app = self.clone();
        s.on_refresh_topmost(move || app.refresh_topmost_list());

        s.on_unpin_all_topmost(move || {
            worker::post_to_worker(worker::WM_APP_UNPIN_ALL, 0);
        });

        s.on_theme_toggle_now(move || {
            worker::post_to_worker(worker::WM_APP_THEME_TOGGLE, 0);
        });

        let app = self.clone();
        s.on_refresh_brightness(move || app.refresh_brightness());

        let app = self.clone();
        s.on_set_brightness(move |idx, val| {
            // 滑条拖动期间会连续触发，用 token + 延时只应用最后一次
            let token = app.brightness_token.get().wrapping_add(1);
            app.brightness_token.set(token);
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(250), move || {
                if app2.brightness_token.get() != token {
                    return;
                }
                let hmon = app2.brightness_hmons.borrow().get(idx as usize).copied();
                if let Some(hmon) = hmon {
                    std::thread::spawn(move || {
                        if !display::set(hmon, val.clamp(0, 100) as u32) {
                            worker::balloon("亮度设置失败（显示器可能不支持 DDC/CI）");
                        }
                    });
                }
            });
        });

        let app = self.clone();
        s.on_save_workspace(move |name| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            match workspace::save_current(&name) {
                Ok(n) => worker::balloon(&format!("已保存工作区「{name}」（{n} 个窗口）")),
                Err(e) => worker::balloon(&e),
            }
            app.refresh_workspaces();
        });

        let app = self.clone();
        s.on_launch_workspace(move |idx| {
            let name = app.workspace_names.borrow().get(idx as usize).cloned();
            if let Some(name) = name {
                match workspace::launch(&name) {
                    Ok(n) => worker::balloon(&format!("正在启动 {n} 个应用，稍后尝试恢复窗口位置")),
                    Err(e) => worker::balloon(&e),
                }
            }
        });

        let app = self.clone();
        s.on_delete_workspace(move |idx| {
            let name = app.workspace_names.borrow().get(idx as usize).cloned();
            if let Some(name) = name {
                workspace::delete(&name);
                app.refresh_workspaces();
            }
        });

        let app = self.clone();
        s.window().on_close_requested(move || {
            // 隐藏后销毁组件，释放窗口与 GL 上下文
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                app2.settings.borrow_mut().take();
                trim_working_set();
            });
            slint::CloseRequestResponse::HideWindow
        });

        *self.settings.borrow_mut() = Some(s.clone_strong());
        self.refresh_topmost_list();
        self.refresh_workspaces();
        s
    }

    fn show_settings(self: &Rc<Self>) {
        let s = self.ensure_settings();
        let _ = s.show();
        if let Some(hwnd) = input::find_window_by_title("RCopy 设置") {
            input::force_foreground(hwnd);
        }
    }

    fn refresh_topmost_list(&self) {
        if let Some(s) = self.settings.borrow().as_ref() {
            let titles: Vec<SharedString> = topmost::tracked_titles()
                .into_iter()
                .map(SharedString::from)
                .collect();
            s.set_topmost_list(ModelRc::new(VecModel::from(titles)));
        }
    }

    fn refresh_workspaces(&self) {
        if let Some(s) = self.settings.borrow().as_ref() {
            let display: Vec<SharedString> =
                workspace::names().into_iter().map(SharedString::from).collect();
            s.set_workspace_list(ModelRc::new(VecModel::from(display)));
            *self.workspace_names.borrow_mut() = workspace::raw_names();
        }
    }

    fn refresh_brightness(self: &Rc<Self>) {
        std::thread::spawn(move || {
            let list = display::list();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                let Some(s) = app.settings.borrow().as_ref().map(|s| s.clone_strong()) else {
                    return;
                };
                let mut hmons = Vec::new();
                let mut items = Vec::new();
                for m in &list {
                    let span = m.max.saturating_sub(m.min).max(1);
                    let pct = (m.cur.saturating_sub(m.min)) * 100 / span;
                    hmons.push(m.hmon);
                    items.push(BrightnessItemUI {
                        name: m.name.clone().into(),
                        value: pct as i32,
                        supported: m.supported,
                    });
                }
                *app.brightness_hmons.borrow_mut() = hmons;
                s.set_brightness_list(ModelRc::new(VecModel::from(items)));
            });
        });
    }

    // ---------- 剪贴板弹窗 ----------

    fn ensure_popup(self: &Rc<Self>) -> ClipboardPopup {
        if let Some(p) = self.popup.borrow().as_ref() {
            return p.clone_strong();
        }
        let p = ClipboardPopup::new().expect("create clipboard popup");
        apply_palette(&p);

        let app = self.clone();
        p.on_choose(move |idx| {
            let action = config::get().clip_default_action;
            app.perform_clip_action(idx as usize, action);
        });

        // 键盘上下移动时让选中条目滚进可视区（文本 64px / 图片 96px 变高行）
        let app = self.clone();
        p.on_ensure_visible(move |idx| {
            let popup = app.popup.borrow().as_ref().map(|p| p.clone_strong());
            let Some(popup) = popup else { return };
            let items = popup.get_items();
            let row_h = |i: usize| -> f32 {
                items.row_data(i).map(|it| if it.kind == 0 { 64.0 } else { 96.0 }).unwrap_or(64.0)
            };
            let idx = idx.max(0) as usize;
            let mut y0 = 0.0f32;
            for i in 0..idx {
                y0 += row_h(i);
            }
            let h = row_h(idx);
            let vp = -popup.get_list_vp_y();
            let vh = popup.get_list_h();
            if y0 < vp {
                popup.set_list_vp_y(-y0);
            } else if y0 + h > vp + vh {
                popup.set_list_vp_y(-(y0 + h - vh));
            }
        });

        let app = self.clone();
        p.on_action(move |idx, action| app.perform_clip_action(idx as usize, action as u8));

        let app = self.clone();
        p.on_pin_toggle(move |idx| {
            if let Some(&id) = app.visible.borrow().get(idx as usize) {
                let mut h = history::lock();
                h.toggle_pin(id);
                h.save();
                drop(h);
                let popup = app.popup.borrow().as_ref().map(|p| p.clone_strong());
                if let Some(p) = popup {
                    app.rebuild_popup(&p);
                }
            }
        });

        let app = self.clone();
        p.on_remove(move |idx| {
            if let Some(&id) = app.visible.borrow().get(idx as usize) {
                let mut h = history::lock();
                h.remove(id);
                h.save();
                drop(h);
                let popup = app.popup.borrow().as_ref().map(|p| p.clone_strong());
                if let Some(p) = popup {
                    app.rebuild_popup(&p);
                }
            }
        });

        let app = self.clone();
        p.on_filter_changed(move |text| {
            *app.filter.borrow_mut() = text.to_string();
            let popup = app.popup.borrow().as_ref().map(|p| p.clone_strong());
            if let Some(p) = popup {
                app.rebuild_popup(&p);
            }
        });

        let app = self.clone();
        p.on_dismiss(move || app.close_popup());

        *self.popup.borrow_mut() = Some(p.clone_strong());
        p
    }

    fn close_popup(self: &Rc<Self>) {
        if let Some(p) = self.popup.borrow().as_ref() {
            let _ = p.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.popup.borrow_mut().take();
            trim_working_set();
        });
    }

    fn show_popup(self: &Rc<Self>, prev_fg: isize) {
        self.prev_fg.set(prev_fg);
        self.filter.borrow_mut().clear();
        let p = self.ensure_popup();
        self.rebuild_popup(&p);

        // 在光标附近弹出，并限制在工作区内
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let scale = p.window().scale_factor().max(1.0);
        let (w, h) = ((384.0 * scale) as i32, (520.0 * scale) as i32);
        let (x0, y0, x1, y1) = work_area_at(pt);
        let x = pt.x.min(x1 - w).max(x0);
        let y = pt.y.min(y1 - h).max(y0);
        p.window().set_position(slint::PhysicalPosition::new(x, y));

        let _ = p.show();
        if let Some(hwnd) = input::find_window_by_title("RCopyClipboardPopup") {
            input::force_foreground(hwnd);
        }
        p.invoke_reset();
        let p2 = p.clone_strong();
        slint::Timer::single_shot(std::time::Duration::from_millis(60), move || {
            if let Some(hwnd) = input::find_window_by_title("RCopyClipboardPopup") {
                input::force_foreground(hwnd);
            }
            p2.invoke_reset();
        });
        self.start_popup_focus_watch();
    }

    fn start_popup_focus_watch(self: &Rc<Self>) {
        if self.popup_watch_active.replace(true) {
            return;
        }
        self.schedule_popup_focus_check();
    }

    fn schedule_popup_focus_check(self: &Rc<Self>) {
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(120), move || {
            let popup = app.popup.borrow().as_ref().map(|p| p.clone_strong());
            let Some(popup) = popup else {
                app.popup_watch_active.set(false);
                return;
            };
            if !popup.window().is_visible() {
                app.popup_watch_active.set(false);
                return;
            }
            if let Some(hwnd) = input::find_window_by_title("RCopyClipboardPopup") {
                if !input::is_foreground(hwnd) {
                    app.popup_watch_active.set(false);
                    app.close_popup();
                    return;
                }
            }
            app.schedule_popup_focus_check();
        });
    }

    fn rebuild_popup(&self, popup: &ClipboardPopup) {
        let filter = self.filter.borrow().to_lowercase();
        let h = history::lock();
        let mut ids = Vec::new();
        let mut items = Vec::new();
        // 固定条目排最前
        for pinned_pass in [true, false] {
            for e in h.entries.iter().filter(|e| e.pinned == pinned_pass) {
                let item = match &e.data {
                    ClipData::Text(t) => {
                        if !filter.is_empty() && !t.to_lowercase().contains(&filter) {
                            continue;
                        }
                        ClipItemUI {
                            id: e.id as i32,
                            kind: 0,
                            text: preview_text(t).into(),
                            thumb: Image::default(),
                            pinned: e.pinned,
                            time: history::relative_time(e.at).into(),
                        }
                    }
                    ClipData::Image { w, h: ih, thumb_rgba, thumb_w, thumb_h, .. } => {
                        if !filter.is_empty() {
                            continue;
                        }
                        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                            thumb_rgba, *thumb_w, *thumb_h,
                        );
                        ClipItemUI {
                            id: e.id as i32,
                            kind: 1,
                            text: format!("图片 {}×{}", w, ih).into(),
                            thumb: Image::from_rgba8(buf),
                            pinned: e.pinned,
                            time: history::relative_time(e.at).into(),
                        }
                    }
                };
                ids.push(e.id);
                items.push(item);
            }
        }
        drop(h);
        popup.set_items(ModelRc::new(VecModel::from(items)));
        *self.visible.borrow_mut() = ids;
        let count = popup.get_items().row_count() as i32;
        if popup.get_selected() >= count {
            popup.set_selected((count - 1).max(0));
        }
    }

    /// 剪贴板条目动作。action：0 = 直接粘贴，1 = 纯文本（图片则 OCR），2 = 临时文件
    fn perform_clip_action(self: &Rc<Self>, idx: usize, action: u8) {
        let Some(&id) = self.visible.borrow().get(idx) else {
            return;
        };
        enum Payload {
            Text(String),
            Image(Vec<u8>),
        }
        let payload = {
            let h = history::lock();
            match h.get(id).map(|e| &e.data) {
                Some(ClipData::Text(t)) => Payload::Text(t.clone()),
                Some(ClipData::Image { png, .. }) => Payload::Image(png.clone()),
                None => return,
            }
        };
        self.close_popup();
        let prev = self.prev_fg.get();
        let auto = config::get().clip_auto_paste;

        match (action, payload) {
            // 粘贴为临时文件
            (2, Payload::Text(t)) => {
                match tempfiles::write_text(&t) {
                    Ok(path) => {
                        worker::SUPPRESS_CLIPBOARD
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if clipboard::set_file_drop(&[path]).is_ok() {
                            if auto {
                                auto_paste_to(prev);
                            }
                        } else {
                            worker::balloon("写入剪贴板文件列表失败");
                        }
                    }
                    Err(e) => worker::balloon(&e),
                }
            }
            (2, Payload::Image(png)) => {
                match tempfiles::write_png(&png) {
                    Ok(path) => {
                        worker::SUPPRESS_CLIPBOARD
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if clipboard::set_file_drop(&[path]).is_ok() {
                            if auto {
                                auto_paste_to(prev);
                            }
                        } else {
                            worker::balloon("写入剪贴板文件列表失败");
                        }
                    }
                    Err(e) => worker::balloon(&e),
                }
            }
            // 图片 OCR 后粘贴文字（不动原图历史条目）
            (1, Payload::Image(png)) => {
                worker::balloon("正在识别图片文字…");
                std::thread::spawn(move || {
                    let Some((rgba, w, h)) = history::decode_png(&png) else {
                        worker::balloon("图片解码失败");
                        return;
                    };
                    let mut bgra = rgba;
                    for px in bgra.chunks_exact_mut(4) {
                        px.swap(0, 2);
                    }
                    match ocr::recognize_bgra(bgra, w as i32, h as i32) {
                        Ok((text, _)) => {
                            let ok = arboard::Clipboard::new()
                                .and_then(|mut cb| cb.set_text(text))
                                .is_ok();
                            if ok {
                                if auto {
                                    auto_paste_to(prev);
                                }
                                worker::balloon("图片文字已识别并复制");
                            } else {
                                worker::balloon("写入剪贴板失败");
                            }
                        }
                        Err(e) => worker::balloon(&format!("OCR 失败：{e}")),
                    }
                });
            }
            // 直接粘贴 / 文本纯文本粘贴（历史里的文本本就是纯文本）
            (_, Payload::Text(t)) => {
                worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let ok = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(t)).is_ok();
                if ok && auto {
                    auto_paste_to(prev);
                }
            }
            (_, Payload::Image(png)) => {
                worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let ok = match history::decode_png(&png) {
                    Some((rgba, w, h)) => clipboard::set_image_rgba(&rgba, w, h, &png).is_ok(),
                    None => false,
                };
                if ok && auto {
                    auto_paste_to(prev);
                }
            }
        }
    }

    // ---------- 截图 OCR ----------

    fn ensure_ocr_overlay(self: &Rc<Self>) -> OcrOverlay {
        if let Some(o) = self.ocr_overlay.borrow().as_ref() {
            return o.clone_strong();
        }
        let o = OcrOverlay::new().expect("create ocr overlay");

        let app = self.clone();
        o.on_done(move |x, y, w, h| {
            let dpr = app
                .ocr_overlay
                .borrow()
                .as_ref()
                .map(|o| o.window().scale_factor())
                .unwrap_or(1.0)
                .max(0.5);
            app.close_ocr_overlay();
            let shot = app.shot.borrow_mut().take();
            if let Some(shot) = shot {
                let (bgra, cw, ch) = shot.crop(
                    (x * dpr) as i32,
                    (y * dpr) as i32,
                    (w * dpr).ceil() as i32,
                    (h * dpr).ceil() as i32,
                );
                *app.last_ocr.borrow_mut() = Some((bgra.clone(), cw, ch));
                std::thread::spawn(move || {
                    post_event(AppEvent::OcrDone(ocr::recognize_bgra(bgra, cw, ch)));
                });
            }
        });

        let app = self.clone();
        o.on_cancel(move || {
            app.close_ocr_overlay();
            app.shot.borrow_mut().take();
        });

        *self.ocr_overlay.borrow_mut() = Some(o.clone_strong());
        o
    }

    fn close_ocr_overlay(self: &Rc<Self>) {
        if let Some(o) = self.ocr_overlay.borrow().as_ref() {
            let _ = o.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.ocr_overlay.borrow_mut().take();
            trim_working_set();
        });
    }

    fn start_ocr(self: &Rc<Self>) {
        if self.overlay_busy() {
            return;
        }
        let Some(shot) = capture::capture_monitor_at_cursor() else {
            worker::balloon("屏幕捕获失败");
            return;
        };
        let o = self.ensure_ocr_overlay();
        let rgba = shot.to_rgba();
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, shot.w as u32, shot.h as u32);
        o.set_shot(Image::from_rgba8(buf));
        o.set_selecting(false);
        o.window()
            .set_position(slint::PhysicalPosition::new(shot.origin_x, shot.origin_y));
        o.window()
            .set_size(slint::PhysicalSize::new(shot.w as u32, shot.h as u32));
        *self.shot.borrow_mut() = Some(shot);
        let _ = o.show();
        o.set_dpr(o.window().scale_factor().max(0.5));
        if let Some(hwnd) = input::find_window_by_title("RCopyOcrOverlay") {
            input::force_foreground(hwnd);
        }
    }

    fn show_ocr_result(self: &Rc<Self>, res: Result<(String, String), String>) {
        let r = self.ensure_ocr_result();
        match res {
            Ok((text, note)) => {
                // OCR 结果直接进剪贴板（不抑制监听，顺便留在历史里）
                let chars = text.chars().count();
                let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
                r.set_result_text(text.into());
                r.set_status_text(format!("已复制到剪贴板 · {} 字", chars).into());
                r.set_note_text(note.into());
                r.set_failed(false);
            }
            Err(e) => {
                r.set_result_text("".into());
                r.set_status_text(format!("识别失败：{}", e).into());
                r.set_note_text("".into());
                r.set_failed(true);
            }
        }
        let _ = r.show();
        if let Some(hwnd) = input::find_window_by_title("OCR 识别结果") {
            input::force_foreground(hwnd);
        }
    }

    fn ensure_ocr_result(self: &Rc<Self>) -> OcrResultWindow {
        let existing = self.ocr_result.borrow().as_ref().map(|r| r.clone_strong());
        if let Some(r) = existing {
            return r;
        }

        let r = OcrResultWindow::new().expect("create ocr result window");
        apply_palette(&r);
        let app = self.clone();
        r.on_copy_clicked(move || {
            let r = app.ocr_result.borrow().as_ref().map(|r| r.clone_strong());
            let Some(r) = r else { return };
            let text = r.get_result_text().to_string();
            worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text));
            r.set_status_text("已复制".into());
        });
        let app = self.clone();
        r.on_retry_clicked(move || {
            let crop = app.last_ocr.borrow().clone();
            let Some((bgra, w, h)) = crop else {
                worker::balloon("没有可重试的截图");
                return;
            };
            if let Some(r) = app.ocr_result.borrow().as_ref() {
                r.set_status_text("重新识别中…".into());
                r.set_failed(false);
            }
            std::thread::spawn(move || {
                post_event(AppEvent::OcrDone(ocr::recognize_bgra(bgra, w, h)));
            });
        });
        let app = self.clone();
        r.window().on_close_requested(move || {
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                if let Ok(mut slot) = app2.ocr_result.try_borrow_mut() {
                    slot.take();
                    trim_working_set();
                }
            });
            slint::CloseRequestResponse::HideWindow
        });
        *self.ocr_result.borrow_mut() = Some(r.clone_strong());
        r
    }

    // ---------- 吸色器 ----------

    fn ensure_picker(self: &Rc<Self>) -> PickerOverlay {
        if let Some(p) = self.picker.borrow().as_ref() {
            return p.clone_strong();
        }
        let p = PickerOverlay::new().expect("create picker overlay");
        apply_palette(&p);

        let app = self.clone();
        p.on_moved(move |x, y| {
            app.picker_pos.set((x, y));
            app.picker_sample(x, y);
        });

        let app = self.clone();
        p.on_picked(move || {
            let (r, g, b) = app.picked_color.get();
            let text = color::format(app.picker_fmt.get(), r, g, b);
            app.close_picker();
            app.shot.borrow_mut().take();
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            // 记录颜色历史（小容量，去重后最新在前）
            let hex = color::hex(r, g, b);
            config::update(|c| {
                c.picker_history.retain(|h| *h != hex);
                c.picker_history.insert(0, hex);
                c.picker_history.truncate(12);
            });
            app.editor_rgb.set((r, g, b));
            if let Some(s) = app.settings.borrow().as_ref() {
                s.set_picker_history(color_history_model());
            }
            worker::balloon(&format!("已复制颜色 {}", text));
        });

        let app = self.clone();
        p.on_zoom(move |delta| {
            let z = (app.picker_zoom.get() + delta).clamp(0, 4);
            if z != app.picker_zoom.get() {
                app.picker_zoom.set(z);
                app.last_sample.set((-1, -1));
                let (x, y) = app.picker_pos.get();
                app.picker_sample(x, y);
            }
        });

        let app = self.clone();
        p.on_open_editor(move || {
            let (r, g, b) = app.picked_color.get();
            app.close_picker();
            app.shot.borrow_mut().take();
            app.show_color_editor(r, g, b);
        });

        let app = self.clone();
        p.on_cancel(move || {
            app.close_picker();
            app.shot.borrow_mut().take();
        });

        *self.picker.borrow_mut() = Some(p.clone_strong());
        p
    }

    fn close_picker(self: &Rc<Self>) {
        if let Some(p) = self.picker.borrow().as_ref() {
            let _ = p.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.picker.borrow_mut().take();
            trim_working_set();
        });
    }

    fn start_picker(self: &Rc<Self>) {
        if self.overlay_busy() {
            return;
        }
        let Some(shot) = capture::capture_monitor_at_cursor() else {
            worker::balloon("屏幕捕获失败");
            return;
        };
        self.picker_fmt.set(config::get().picker_format);
        let p = self.ensure_picker();
        let rgba = shot.to_rgba();
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, shot.w as u32, shot.h as u32);
        p.set_shot(Image::from_rgba8(buf));
        p.set_frozen(false);
        p.window()
            .set_position(slint::PhysicalPosition::new(shot.origin_x, shot.origin_y));
        p.window()
            .set_size(slint::PhysicalSize::new(shot.w as u32, shot.h as u32));

        // 初始位置 = 当前光标
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let (ox, oy) = (shot.origin_x, shot.origin_y);
        *self.shot.borrow_mut() = Some(shot);
        self.last_sample.set((-1, -1));
        let _ = p.show();
        let dpr = p.window().scale_factor().max(0.5);
        let lx = (pt.x - ox) as f32 / dpr;
        let ly = (pt.y - oy) as f32 / dpr;
        p.set_mx(lx);
        p.set_my(ly);
        self.picker_pos.set((lx, ly));
        self.picker_sample(lx, ly);
        if let Some(hwnd) = input::find_window_by_title("RCopyPickerOverlay") {
            input::force_foreground(hwnd);
        }
    }

    fn picker_sample(&self, lx: f32, ly: f32) {
        let picker = self.picker.borrow().as_ref().map(|p| p.clone_strong());
        let Some(picker) = picker else { return };
        let dpr = picker.window().scale_factor().max(0.5);
        let shot = self.shot.borrow();
        let Some(shot) = shot.as_ref() else { return };
        let px = ((lx * dpr) as i32).clamp(0, shot.w - 1);
        let py = ((ly * dpr) as i32).clamp(0, shot.h - 1);
        if self.last_sample.get() == (px, py) {
            return; // 同一物理像素不重复刷新
        }
        self.last_sample.set((px, py));
        let Some((r, g, b)) = shot.pixel(px, py) else {
            return;
        };
        self.picked_color.set((r, g, b));
        picker.set_hex_text(color::hex(r, g, b).into());
        picker.set_rgb_text(color::rgb(r, g, b).into());
        picker.set_fmt_text(color::format(self.picker_fmt.get(), r, g, b).into());
        picker.set_current(slint::Color::from_rgb_u8(r, g, b));

        // 放大镜网格：缩放级别越高网格越小（放得越大）
        const GRIDS: [(i32, i32); 5] = [(25, 19), (15, 11), (9, 7), (5, 5), (3, 3)];
        let (lw, lh) = GRIDS[self.picker_zoom.get().clamp(0, 4) as usize];
        let mut loupe = Vec::with_capacity((lw * lh * 4) as usize);
        for dy in -(lh / 2)..=(lh / 2) {
            for dx in -(lw / 2)..=(lw / 2) {
                let (sr, sg, sb) = shot.pixel(px + dx, py + dy).unwrap_or((30, 30, 30));
                loupe.extend_from_slice(&[sr, sg, sb, 255]);
            }
        }
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&loupe, lw as u32, lh as u32);
        picker.set_loupe(Image::from_rgba8(buf));
    }

    // ---------- 颜色编辑器 ----------

    fn ensure_color_editor(self: &Rc<Self>) -> ColorEditorWindow {
        let existing = self.color_editor.borrow().as_ref().map(|e| e.clone_strong());
        if let Some(e) = existing {
            return e;
        }
        let e = ColorEditorWindow::new().expect("create color editor");
        apply_palette(&e);

        let app = self.clone();
        e.on_rgb_changed(move || {
            let ed = app.color_editor.borrow().as_ref().map(|e| e.clone_strong());
            let Some(ed) = ed else { return };
            let r = ed.get_cr().round().clamp(0.0, 255.0) as u8;
            let g = ed.get_cg().round().clamp(0.0, 255.0) as u8;
            let b = ed.get_cb().round().clamp(0.0, 255.0) as u8;
            app.editor_rgb.set((r, g, b));
            app.update_editor_derived(&ed, r, g, b, true);
        });

        let app = self.clone();
        e.on_hsv_changed(move || {
            let ed = app.color_editor.borrow().as_ref().map(|e| e.clone_strong());
            let Some(ed) = ed else { return };
            let (r, g, b) = color::hsv_to_rgb(
                ed.get_ch() as f64,
                ed.get_cs() as f64,
                ed.get_cv() as f64,
            );
            app.editor_rgb.set((r, g, b));
            ed.set_cr(r as f32);
            ed.set_cg(g as f32);
            ed.set_cb(b as f32);
            app.update_editor_derived(&ed, r, g, b, false);
        });

        let app = self.clone();
        e.on_hex_accepted(move |text| {
            let ed = app.color_editor.borrow().as_ref().map(|e| e.clone_strong());
            let Some(ed) = ed else { return };
            match color::parse_hex(&text) {
                Some((r, g, b)) => {
                    app.editor_rgb.set((r, g, b));
                    app.sync_editor(&ed, r, g, b);
                }
                None => ed.set_copied_hint("HEX 格式无效".into()),
            }
        });

        let app = self.clone();
        e.on_copy_format(move |fmt| {
            let ed = app.color_editor.borrow().as_ref().map(|e| e.clone_strong());
            let Some(ed) = ed else { return };
            let (r, g, b) = app.editor_rgb.get();
            let text = color::format(fmt.clamp(0, 4) as u8, r, g, b);
            worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            ed.set_copied_hint(format!("已复制 {}", text).into());
        });

        let app = self.clone();
        e.window().on_close_requested(move || {
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                app2.color_editor.borrow_mut().take();
                trim_working_set();
            });
            slint::CloseRequestResponse::HideWindow
        });

        *self.color_editor.borrow_mut() = Some(e.clone_strong());
        e
    }

    /// 同步编辑器全部字段（含 RGB / HSV 滑条）
    fn sync_editor(&self, ed: &ColorEditorWindow, r: u8, g: u8, b: u8) {
        ed.set_cr(r as f32);
        ed.set_cg(g as f32);
        ed.set_cb(b as f32);
        let (h, s, v) = color::to_hsv(r, g, b);
        ed.set_ch(h as f32);
        ed.set_cs(s as f32);
        ed.set_cv(v as f32);
        self.update_editor_derived(ed, r, g, b, false);
        ed.set_hex_input(color::hex(r, g, b).into());
    }

    /// 只更新派生显示（预览、各格式文本）。update_hsv 时同时刷新 HSV 滑条。
    fn update_editor_derived(&self, ed: &ColorEditorWindow, r: u8, g: u8, b: u8, update_hsv: bool) {
        if update_hsv {
            let (h, s, v) = color::to_hsv(r, g, b);
            ed.set_ch(h as f32);
            ed.set_cs(s as f32);
            ed.set_cv(v as f32);
        }
        ed.set_preview(slint::Color::from_rgb_u8(r, g, b));
        ed.set_hex_text(color::format(0, r, g, b).into());
        ed.set_rgb_text(color::format(1, r, g, b).into());
        ed.set_hsl_text(color::format(2, r, g, b).into());
        ed.set_hsv_text(color::format(3, r, g, b).into());
        ed.set_cmyk_text(color::format(4, r, g, b).into());
        ed.set_hex_input(color::hex(r, g, b).into());
        ed.set_copied_hint("".into());
    }

    fn show_color_editor(self: &Rc<Self>, r: u8, g: u8, b: u8) {
        let e = self.ensure_color_editor();
        self.editor_rgb.set((r, g, b));
        self.sync_editor(&e, r, g, b);
        let _ = e.show();
        if let Some(hwnd) = input::find_window_by_title("RCopy 颜色编辑器") {
            input::force_foreground(hwnd);
        }
    }

    // ---------- 屏幕尺 ----------

    fn ensure_ruler(self: &Rc<Self>) -> RulerOverlay {
        if let Some(r) = self.ruler.borrow().as_ref() {
            return r.clone_strong();
        }
        let r = RulerOverlay::new().expect("create ruler overlay");

        let app = self.clone();
        r.on_done(move |_x, _y, w, h| {
            let dpr = app
                .ruler
                .borrow()
                .as_ref()
                .map(|r| r.window().scale_factor())
                .unwrap_or(1.0)
                .max(0.5);
            app.close_ruler();
            app.shot.borrow_mut().take();
            let pw = (w * dpr).round().max(1.0) as i32;
            let ph = (h * dpr).round().max(1.0) as i32;
            let text = format!("{} × {} px", pw, ph);
            worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            worker::balloon(&format!("已复制测量结果 {}", text));
        });

        let app = self.clone();
        r.on_probe(move |lx, ly| app.ruler_probe(lx, ly));

        let app = self.clone();
        r.on_done_line(move || {
            let ruler = app.ruler.borrow().as_ref().map(|r| r.clone_strong());
            let Some(ruler) = ruler else { return };
            let text = ruler.get_measure_text().to_string();
            if text.is_empty() {
                return;
            }
            app.close_ruler();
            app.shot.borrow_mut().take();
            worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            worker::balloon(&format!("已复制测量结果 {}", text));
        });

        let app = self.clone();
        r.on_cancel(move || {
            app.close_ruler();
            app.shot.borrow_mut().take();
        });

        *self.ruler.borrow_mut() = Some(r.clone_strong());
        r
    }

    /// H/V 模式：从鼠标位置沿水平/垂直方向做边缘检测
    fn ruler_probe(&self, lx: f32, ly: f32) {
        let ruler = self.ruler.borrow().as_ref().map(|r| r.clone_strong());
        let Some(ruler) = ruler else { return };
        let mode = ruler.get_mode();
        if mode == 0 {
            return;
        }
        let dpr = ruler.window().scale_factor().max(0.5);
        let shot = self.shot.borrow();
        let Some(shot) = shot.as_ref() else { return };
        let px = ((lx * dpr) as i32).clamp(0, shot.w - 1);
        let py = ((ly * dpr) as i32).clamp(0, shot.h - 1);
        let Some(start) = shot.pixel(px, py) else { return };
        // 颜色差阈值：三通道绝对差之和
        let similar = |p: Option<(u8, u8, u8)>| -> bool {
            match p {
                Some((r, g, b)) => {
                    (r as i32 - start.0 as i32).abs()
                        + (g as i32 - start.1 as i32).abs()
                        + (b as i32 - start.2 as i32).abs()
                        <= 72
                }
                None => false,
            }
        };
        if mode == 1 {
            let mut x0 = px;
            while x0 > 0 && similar(shot.pixel(x0 - 1, py)) {
                x0 -= 1;
            }
            let mut x1 = px;
            while x1 < shot.w - 1 && similar(shot.pixel(x1 + 1, py)) {
                x1 += 1;
            }
            ruler.set_la_x(x0 as f32 / dpr);
            ruler.set_la_y(ly);
            ruler.set_lb_x((x1 + 1) as f32 / dpr);
            ruler.set_lb_y(ly);
            ruler.set_measure_text(format!("{} px", x1 - x0 + 1).into());
        } else {
            let mut y0 = py;
            while y0 > 0 && similar(shot.pixel(px, y0 - 1)) {
                y0 -= 1;
            }
            let mut y1 = py;
            while y1 < shot.h - 1 && similar(shot.pixel(px, y1 + 1)) {
                y1 += 1;
            }
            ruler.set_la_x(lx);
            ruler.set_la_y(y0 as f32 / dpr);
            ruler.set_lb_x(lx);
            ruler.set_lb_y((y1 + 1) as f32 / dpr);
            ruler.set_measure_text(format!("{} px", y1 - y0 + 1).into());
        }
    }

    fn close_ruler(self: &Rc<Self>) {
        if let Some(r) = self.ruler.borrow().as_ref() {
            let _ = r.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.ruler.borrow_mut().take();
            trim_working_set();
        });
    }

    fn start_ruler(self: &Rc<Self>) {
        if !config::get().ruler_enabled {
            worker::balloon("屏幕尺已禁用");
            return;
        }
        if self.overlay_busy() {
            return;
        }
        let Some(shot) = capture::capture_monitor_at_cursor() else {
            worker::balloon("屏幕捕获失败");
            return;
        };
        let r = self.ensure_ruler();
        let rgba = shot.to_rgba();
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, shot.w as u32, shot.h as u32);
        r.set_shot(Image::from_rgba8(buf));
        r.set_measuring(false);
        r.set_mode(0);
        r.set_measure_text("".into());
        r.window()
            .set_position(slint::PhysicalPosition::new(shot.origin_x, shot.origin_y));
        r.window()
            .set_size(slint::PhysicalSize::new(shot.w as u32, shot.h as u32));
        *self.shot.borrow_mut() = Some(shot);
        let _ = r.show();
        r.set_dpr(r.window().scale_factor().max(0.5));
        if let Some(hwnd) = input::find_window_by_title("RCopyRulerOverlay") {
            input::force_foreground(hwnd);
        }
    }

    // ---------- 静态截图窗口 ----------

    fn ensure_crop_overlay(self: &Rc<Self>) -> CropLockOverlay {
        if let Some(c) = self.crop_overlay.borrow().as_ref() {
            return c.clone_strong();
        }
        let c = CropLockOverlay::new().expect("create crop lock overlay");

        let app = self.clone();
        c.on_done(move |x, y, w, h| {
            let dpr = app
                .crop_overlay
                .borrow()
                .as_ref()
                .map(|c| c.window().scale_factor())
                .unwrap_or(1.0)
                .max(0.5);
            app.close_crop_overlay();
            let shot = app.shot.borrow_mut().take();
            if let Some(shot) = shot {
                let (bgra, cw, ch) = shot.crop(
                    (x * dpr) as i32,
                    (y * dpr) as i32,
                    (w * dpr).ceil() as i32,
                    (h * dpr).ceil() as i32,
                );
                if cw <= 0 || ch <= 0 {
                    return;
                }
                let rgba = capture::bgra_to_rgba(&bgra);
                let Some(png) = history::encode_png(&rgba, cw as u32, ch as u32) else {
                    worker::balloon("截图编码失败");
                    return;
                };
                app.show_crop_lock(rgba, cw as u32, ch as u32, png);
            }
        });

        let app = self.clone();
        c.on_cancel(move || {
            app.close_crop_overlay();
            app.shot.borrow_mut().take();
        });

        *self.crop_overlay.borrow_mut() = Some(c.clone_strong());
        c
    }

    fn close_crop_overlay(self: &Rc<Self>) {
        if let Some(c) = self.crop_overlay.borrow().as_ref() {
            let _ = c.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.crop_overlay.borrow_mut().take();
            trim_working_set();
        });
    }

    fn start_crop_lock(self: &Rc<Self>) {
        if !config::get().crop_lock_enabled {
            worker::balloon("静态截图窗口已禁用");
            return;
        }
        if self.overlay_busy() {
            return;
        }
        let Some(shot) = capture::capture_monitor_at_cursor() else {
            worker::balloon("屏幕捕获失败");
            return;
        };
        let c = self.ensure_crop_overlay();
        let rgba = shot.to_rgba();
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, shot.w as u32, shot.h as u32);
        c.set_shot(Image::from_rgba8(buf));
        c.set_selecting(false);
        c.window()
            .set_position(slint::PhysicalPosition::new(shot.origin_x, shot.origin_y));
        c.window()
            .set_size(slint::PhysicalSize::new(shot.w as u32, shot.h as u32));
        *self.shot.borrow_mut() = Some(shot);
        let _ = c.show();
        c.set_dpr(c.window().scale_factor().max(0.5));
        if let Some(hwnd) = input::find_window_by_title("RCopyCropLockOverlay") {
            input::force_foreground(hwnd);
        }
    }

    fn ensure_crop_lock(self: &Rc<Self>) -> CropLockWindow {
        let existing = self.crop_lock.borrow().as_ref().map(|c| c.clone_strong());
        if let Some(c) = existing {
            return c;
        }

        let c = CropLockWindow::new().expect("create crop lock window");
        apply_palette(&c);
        let app = self.clone();
        c.on_copy_clicked(move || app.copy_crop_lock());

        let app = self.clone();
        c.on_recapture_clicked(move || {
            app.close_crop_lock();
            let app2 = app.clone();
            // 等旧窗口销毁后再截屏，避免把自己截进去
            slint::Timer::single_shot(std::time::Duration::from_millis(180), move || {
                app2.start_crop_lock();
            });
        });

        let app = self.clone();
        c.on_close_clicked(move || app.close_crop_lock());

        let app = self.clone();
        c.window().on_close_requested(move || {
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                app2.crop_lock.borrow_mut().take();
                app2.crop_lock_image.borrow_mut().take();
                trim_working_set();
            });
            slint::CloseRequestResponse::HideWindow
        });

        *self.crop_lock.borrow_mut() = Some(c.clone_strong());
        c
    }

    fn show_crop_lock(self: &Rc<Self>, rgba: Vec<u8>, w: u32, h: u32, png: Vec<u8>) {
        let c = self.ensure_crop_lock();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
        c.set_shot(Image::from_rgba8(buf));
        c.set_size_text(format!("{} × {} px", w, h).into());
        *self.crop_lock_image.borrow_mut() = Some((rgba, w, h, png));

        let max_w = 900.0f32;
        let max_h = 680.0f32;
        let scale = (max_w / w as f32).min(max_h / h as f32).min(1.0);
        let ww = (w as f32 * scale).round().max(300.0) as u32;
        let wh = (h as f32 * scale + 42.0).round().max(180.0) as u32;
        c.window().set_size(slint::PhysicalSize::new(ww, wh));

        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let (x0, y0, x1, y1) = work_area_at(pt);
        let x = x0 + ((x1 - x0 - ww as i32) / 2).max(0);
        let y = y0 + ((y1 - y0 - wh as i32) / 2).max(0);
        c.window().set_position(slint::PhysicalPosition::new(x, y));

        let _ = c.show();
        if let Some(hwnd) = input::find_window_by_title("RCopy 静态截图") {
            input::force_foreground(hwnd);
        }
    }

    fn copy_crop_lock(&self) {
        let data = self.crop_lock_image.borrow().clone();
        let Some((rgba, w, h, png)) = data else { return };
        worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if clipboard::set_image_rgba(&rgba, w, h, &png).is_ok() {
            worker::balloon("已复制静态截图");
        } else {
            worker::balloon("复制静态截图失败");
        }
    }

    fn close_crop_lock(self: &Rc<Self>) {
        if let Some(c) = self.crop_lock.borrow().as_ref() {
            let _ = c.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.crop_lock.borrow_mut().take();
            app.crop_lock_image.borrow_mut().take();
            trim_working_set();
        });
    }

    // ---------- 快捷键面板 ----------

    fn ensure_shortcut_guide(self: &Rc<Self>) -> ShortcutGuideWindow {
        let existing = self.shortcut_guide.borrow().as_ref().map(|s| s.clone_strong());
        if let Some(s) = existing {
            return s;
        }

        let s = ShortcutGuideWindow::new().expect("create shortcut guide");
        apply_palette(&s);
        let app = self.clone();
        s.on_dismiss(move || app.close_shortcut_guide());

        let app = self.clone();
        s.on_filter_changed(move |text| {
            *app.guide_filter.borrow_mut() = text.to_string();
            app.rebuild_guide();
        });

        let app = self.clone();
        s.window().on_close_requested(move || {
            let app2 = app.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                app2.shortcut_guide.borrow_mut().take();
                trim_working_set();
            });
            slint::CloseRequestResponse::HideWindow
        });

        *self.shortcut_guide.borrow_mut() = Some(s.clone_strong());
        s
    }

    fn rebuild_guide(&self) {
        let Some(s) = self.shortcut_guide.borrow().as_ref().map(|s| s.clone_strong()) else {
            return;
        };
        let q = self.guide_filter.borrow().to_lowercase();
        let items: Vec<ShortcutItemUI> = shortcut_items()
            .into_iter()
            .filter(|it| {
                q.is_empty()
                    || it.name.to_lowercase().contains(&q)
                    || it.desc.to_lowercase().contains(&q)
                    || it.keys.to_lowercase().contains(&q)
            })
            .collect();
        s.set_items(ModelRc::new(VecModel::from(items)));
    }

    fn show_shortcut_guide(self: &Rc<Self>) {
        if !config::get().shortcut_guide_enabled {
            worker::balloon("快捷键面板已禁用");
            return;
        }
        let _ = self.ensure_shortcut_guide();
        self.guide_filter.borrow_mut().clear();
        self.rebuild_guide();
        if let Some(s) = self.shortcut_guide.borrow().as_ref() {
            let _ = s.show();
        }
        if let Some(hwnd) = input::find_window_by_title("RCopy 快捷键") {
            input::force_foreground(hwnd);
        }
    }

    fn close_shortcut_guide(self: &Rc<Self>) {
        if let Some(s) = self.shortcut_guide.borrow().as_ref() {
            let _ = s.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.shortcut_guide.borrow_mut().take();
            trim_working_set();
        });
    }

    // ---------- 鼠标辅助 ----------

    fn ensure_mouse_marker(self: &Rc<Self>) -> MouseMarkerOverlay {
        let existing = self.mouse_marker.borrow().as_ref().map(|m| m.clone_strong());
        if let Some(m) = existing {
            return m;
        }
        let m = MouseMarkerOverlay::new().expect("create mouse marker");
        *self.mouse_marker.borrow_mut() = Some(m.clone_strong());
        m
    }

    fn find_mouse(self: &Rc<Self>) {
        if !config::get().mouse_find_enabled {
            worker::balloon("查找鼠标已禁用");
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let cfg = config::get();
        self.show_mouse_marker(pt.x, pt.y, "鼠标位置", 76, &cfg.mouse_highlight_color, 900);
    }

    fn show_click_marker(self: &Rc<Self>, x: i32, y: i32) {
        let cfg = config::get();
        self.show_mouse_marker(
            x,
            y,
            "",
            cfg.mouse_highlight_radius as i32,
            &cfg.mouse_highlight_color,
            cfg.mouse_highlight_duration as u64,
        );
    }

    fn show_mouse_marker(
        self: &Rc<Self>,
        x: i32,
        y: i32,
        label: &str,
        radius: i32,
        color_hex: &str,
        duration_ms: u64,
    ) {
        let m = self.ensure_mouse_marker();
        let (r, g, b) = config::parse_hex_color(color_hex);
        m.set_label(label.into());
        m.set_radius(radius);
        m.set_accent(slint::Color::from_rgb_u8(r, g, b));
        m.window().set_position(slint::PhysicalPosition::new(x - 110, y - 110));
        let _ = m.show();
        if let Some(hwnd) = input::find_window_by_title("RCopyMouseMarker") {
            input::make_overlay_passthrough(hwnd);
        }

        let token = self.mouse_marker_token.get().wrapping_add(1);
        self.mouse_marker_token.set(token);
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(duration_ms), move || {
            if app.mouse_marker_token.get() != token {
                return;
            }
            if let Some(m) = app.mouse_marker.borrow().as_ref() {
                let _ = m.hide();
            }
            app.mouse_marker.borrow_mut().take();
            trim_working_set();
        });
    }

    // ---------- 命令面板 ----------

    fn ensure_palette(self: &Rc<Self>) -> PaletteWindow {
        if let Some(p) = self.palette.borrow().as_ref() {
            return p.clone_strong();
        }
        let p = PaletteWindow::new().expect("create palette");
        apply_palette(&p);

        let app = self.clone();
        p.on_execute(move |idx| {
            let id = app.palette_visible.borrow().get(idx as usize).copied();
            if let Some(id) = id {
                app.close_palette();
                app.run_command(id);
            }
        });

        let app = self.clone();
        p.on_filter_changed(move |text| app.rebuild_palette(&text));

        let app = self.clone();
        p.on_dismiss(move || app.close_palette());

        *self.palette.borrow_mut() = Some(p.clone_strong());
        p
    }

    fn close_palette(self: &Rc<Self>) {
        if let Some(p) = self.palette.borrow().as_ref() {
            let _ = p.hide();
        }
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            app.palette.borrow_mut().take();
            trim_working_set();
        });
    }

    fn show_palette(self: &Rc<Self>, prev_fg: isize) {
        if !config::get().palette_enabled {
            return;
        }
        self.palette_prev_fg.set(prev_fg);
        let p = self.ensure_palette();
        self.rebuild_palette("");

        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let scale = p.window().scale_factor().max(1.0);
        let (w, h) = ((480.0 * scale) as i32, (420.0 * scale) as i32);
        let (x0, y0, x1, y1) = work_area_at(pt);
        let x = x0 + ((x1 - x0 - w) / 2).max(0);
        let y = y0 + ((y1 - y0 - h) / 3).max(0);
        p.window().set_position(slint::PhysicalPosition::new(x, y));

        let _ = p.show();
        if let Some(hwnd) = input::find_window_by_title("RCopyPalette") {
            input::force_foreground(hwnd);
        }
        p.invoke_reset();
        let p2 = p.clone_strong();
        slint::Timer::single_shot(std::time::Duration::from_millis(60), move || {
            if let Some(hwnd) = input::find_window_by_title("RCopyPalette") {
                input::force_foreground(hwnd);
            }
            p2.invoke_reset();
        });
        self.start_palette_focus_watch();
    }

    fn start_palette_focus_watch(self: &Rc<Self>) {
        if self.palette_watch_active.replace(true) {
            return;
        }
        self.schedule_palette_focus_check();
    }

    fn schedule_palette_focus_check(self: &Rc<Self>) {
        let app = self.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(120), move || {
            let palette = app.palette.borrow().as_ref().map(|p| p.clone_strong());
            let Some(palette) = palette else {
                app.palette_watch_active.set(false);
                return;
            };
            if !palette.window().is_visible() {
                app.palette_watch_active.set(false);
                return;
            }
            if let Some(hwnd) = input::find_window_by_title("RCopyPalette") {
                if !input::is_foreground(hwnd) {
                    app.palette_watch_active.set(false);
                    app.close_palette();
                    return;
                }
            }
            app.schedule_palette_focus_check();
        });
    }

    fn rebuild_palette(&self, query: &str) {
        let Some(p) = self.palette.borrow().as_ref().map(|p| p.clone_strong()) else {
            return;
        };
        let q = query.to_lowercase();
        let mut ids = Vec::new();
        let mut items = Vec::new();
        for (id, name, desc, keys) in palette_commands() {
            if !q.is_empty()
                && !name.to_lowercase().contains(&q)
                && !desc.to_lowercase().contains(&q)
                && !keys.to_lowercase().contains(&q)
            {
                continue;
            }
            ids.push(id);
            items.push(CommandItemUI {
                name: name.into(),
                desc: desc.into(),
                keys: keys.into(),
            });
        }
        *self.palette_visible.borrow_mut() = ids;
        p.set_items(ModelRc::new(VecModel::from(items)));
        if p.get_selected() >= p.get_items().row_count() as i32 {
            p.set_selected(0);
        }
    }

    fn run_command(self: &Rc<Self>, id: u32) {
        let prev = self.palette_prev_fg.get();
        match id {
            1 => self.show_popup(prev),
            2 => self.start_ocr(),
            3 => self.start_picker(),
            4 => self.start_ruler(),
            5 => self.start_crop_lock(),
            6 => self.show_shortcut_guide(),
            7 => self.find_mouse(),
            8 => {
                let (r, g, b) = self.editor_rgb.get();
                self.show_color_editor(r, g, b);
            }
            9 => self.show_settings(),
            // 设置子页
            10..=19 => {
                let s = self.ensure_settings();
                s.set_page((id - 10) as i32);
                let _ = s.show();
                if let Some(hwnd) = input::find_window_by_title("RCopy 设置") {
                    input::force_foreground(hwnd);
                }
            }
            20 => worker::post_to_worker(worker::WM_APP_AWAKE, 30),
            21 => worker::post_to_worker(worker::WM_APP_AWAKE, usize::MAX),
            22 => worker::post_to_worker(worker::WM_APP_AWAKE, 0),
            23 => worker::post_to_worker(worker::WM_APP_THEME_TOGGLE, 0),
            24 => worker::toggle_presentation(),
            // 当前剪贴板动作
            25 => clip_current_plain(prev),
            26 => clip_current_ocr(prev),
            27 => clip_current_to_file(prev),
            // 系统小命令
            30 => spawn_cmd("taskmgr.exe"),
            31 => spawn_cmd("notepad.exe"),
            32 => spawn_cmd("calc.exe"),
            33 => spawn_cmd("control.exe"),
            34 => unsafe {
                let _ = windows::Win32::System::Shutdown::LockWorkStation();
            },
            35 => {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(config::data_dir())
                    .spawn();
            }
            _ => {}
        }
    }

    // ---------- 公共 ----------

    fn overlay_busy(&self) -> bool {
        let visible = |w: Option<&slint::Window>| w.map(|w| w.is_visible()).unwrap_or(false);
        visible(self.ocr_overlay.borrow().as_ref().map(|o| o.window()))
            || visible(self.picker.borrow().as_ref().map(|p| p.window()))
            || visible(self.ruler.borrow().as_ref().map(|r| r.window()))
            || visible(self.crop_overlay.borrow().as_ref().map(|c| c.window()))
    }
}

fn spawn_cmd(exe: &str) {
    let _ = std::process::Command::new(exe).spawn();
}

/// 命令面板：粘贴当前剪贴板为纯文本（丢弃富文本格式）
fn clip_current_plain(prev: isize) {
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            worker::balloon("打开剪贴板失败");
            return;
        };
        let Ok(text) = cb.get_text() else {
            worker::balloon("当前剪贴板没有文本内容");
            return;
        };
        worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if cb.set_text(text).is_ok() {
            auto_paste_to(prev);
        } else {
            worker::balloon("写入剪贴板失败");
        }
    });
}

/// 命令面板：OCR 当前剪贴板图片并粘贴文字
fn clip_current_ocr(prev: isize) {
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            worker::balloon("打开剪贴板失败");
            return;
        };
        let Ok(img) = cb.get_image() else {
            worker::balloon("当前剪贴板没有图片");
            return;
        };
        let mut bgra = img.bytes.into_owned();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        match ocr::recognize_bgra(bgra, img.width as i32, img.height as i32) {
            Ok((text, _)) => {
                if cb.set_text(text).is_ok() {
                    auto_paste_to(prev);
                    worker::balloon("剪贴板图片文字已识别并复制");
                } else {
                    worker::balloon("写入剪贴板失败");
                }
            }
            Err(e) => worker::balloon(&format!("OCR 失败：{e}")),
        }
    });
}

/// 命令面板：把当前剪贴板内容存成临时文件并以文件形式粘贴
fn clip_current_to_file(prev: isize) {
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            worker::balloon("打开剪贴板失败");
            return;
        };
        let path = if let Ok(text) = cb.get_text() {
            tempfiles::write_text(&text)
        } else if let Ok(img) = cb.get_image() {
            let rgba = img.bytes.into_owned();
            match history::encode_png(&rgba, img.width as u32, img.height as u32) {
                Some(png) => tempfiles::write_png(&png),
                None => Err("图片编码失败".into()),
            }
        } else {
            Err("当前剪贴板没有文本或图片".into())
        };
        match path {
            Ok(path) => {
                worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if clipboard::set_file_drop(&[path]).is_ok() {
                    auto_paste_to(prev);
                } else {
                    worker::balloon("写入剪贴板文件列表失败");
                }
            }
            Err(e) => worker::balloon(&e),
        }
    });
}

/// 命令面板命令表：(id, 名称, 说明, 快捷键)
fn palette_commands() -> Vec<(u32, &'static str, &'static str, &'static str)> {
    vec![
        (1, "剪贴板历史", "打开增强剪贴板历史弹窗", "Win+V"),
        (2, "截图 OCR", "框选屏幕区域识别文字", "Win+Shift+T"),
        (3, "吸色器", "拾取屏幕像素颜色", "Win+Shift+C"),
        (4, "屏幕尺", "测量屏幕像素尺寸", "Win+Ctrl+Shift+M"),
        (5, "静态截图窗口", "截取区域并置顶显示", "Win+Ctrl+Shift+S"),
        (6, "快捷键面板", "查看全部快捷键", "Win+Shift+/"),
        (7, "查找鼠标", "高亮当前鼠标位置", "Win+Shift+F"),
        (8, "颜色编辑器", "HEX/RGB/HSV 微调与复制", ""),
        (9, "设置", "打开 RCopy 设置", ""),
        (11, "设置：剪贴板历史", "打开剪贴板设置页", ""),
        (12, "设置：截图 OCR", "打开 OCR 设置页", ""),
        (13, "设置：吸色器", "打开吸色器设置页", ""),
        (14, "设置：窗口置顶", "打开窗口置顶设置页", ""),
        (15, "设置：保持唤醒", "打开保持唤醒设置页", ""),
        (16, "设置：扩展工具", "打开扩展工具设置页", ""),
        (17, "设置：窗口与主题", "拖动/主题/亮度设置页", ""),
        (18, "设置：工作区", "打开工作区设置页", ""),
        (20, "保持唤醒 30 分钟", "临时阻止系统睡眠半小时", ""),
        (21, "保持唤醒（无限期）", "直到手动关闭", ""),
        (22, "关闭保持唤醒", "恢复系统默认电源行为", ""),
        (23, "切换亮/暗主题", "同时切换系统与应用主题", "Win+Ctrl+Shift+D"),
        (24, "演示模式", "切换鼠标点击高亮", "Win+Shift+H"),
        (25, "粘贴为纯文本", "去除当前剪贴板的富文本格式后粘贴", ""),
        (26, "OCR 剪贴板图片", "识别当前剪贴板图片中的文字并粘贴", ""),
        (27, "剪贴板存为临时文件", "把当前剪贴板内容变成文件再粘贴", ""),
        (30, "任务管理器", "打开系统任务管理器", "Ctrl+Shift+Esc"),
        (31, "记事本", "打开记事本", ""),
        (32, "计算器", "打开计算器", ""),
        (33, "控制面板", "打开控制面板", ""),
        (34, "锁定电脑", "锁定当前会话", "Win+L"),
        (35, "打开数据目录", "查看 RCopy 配置与临时文件", ""),
    ]
}

/// 颜色历史 → 设置页色块模型
fn color_history_model() -> ModelRc<ColorSwatchUI> {
    let items: Vec<ColorSwatchUI> = config::get()
        .picker_history
        .iter()
        .filter_map(|hex| {
            color::parse_hex(hex).map(|(r, g, b)| ColorSwatchUI {
                hex: hex.clone().into(),
                c: slint::Color::from_rgb_u8(r, g, b),
            })
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn shortcut_items() -> Vec<ShortcutItemUI> {
    let cfg = config::get();
    let rc = |name: &str, keys: &str, desc: &str, enabled: bool| ShortcutItemUI {
        name: name.into(),
        keys: keys.into(),
        desc: desc.into(),
        section: "RCopy".into(),
        enabled,
    };
    let win = |name: &str, keys: &str, desc: &str| ShortcutItemUI {
        name: name.into(),
        keys: keys.into(),
        desc: desc.into(),
        section: "Windows".into(),
        enabled: true,
    };
    vec![
        rc("剪贴板历史", "Win + V", "打开增强剪贴板历史", cfg.clip_enabled),
        rc("截图 OCR", "Win + Shift + T", "框选屏幕区域并识别文字", cfg.ocr_enabled),
        rc("吸色器", "Win + Shift + C", "拾取屏幕像素颜色", cfg.picker_enabled),
        rc("窗口置顶", "Win + Ctrl + T", "切换当前窗口置顶状态", cfg.topmost_enabled),
        rc("屏幕尺", "Win + Ctrl + Shift + M", "测量像素尺寸，Tab 切换边缘检测", cfg.ruler_enabled),
        rc("快捷键面板", "Win + Shift + /", "查看快捷键（本窗口）", cfg.shortcut_guide_enabled),
        rc("查找鼠标", "Win + Shift + F", "在当前鼠标位置显示定位环", cfg.mouse_find_enabled),
        rc(
            "演示模式",
            "Win + Shift + H",
            "临时切换鼠标点击高亮",
            cfg.mouse_click_highlight || cfg.mouse_find_enabled,
        ),
        rc("静态截图窗口", "Win + Ctrl + Shift + S", "截取区域并置顶显示", cfg.crop_lock_enabled),
        rc("命令面板", "Win + Shift + P", "搜索并执行 RCopy 功能", cfg.palette_enabled),
        rc("切换亮/暗主题", "Win + Ctrl + Shift + D", "同时切换系统与应用主题", cfg.light_switch_enabled),
        rc("显示器亮度 +", "Win + Ctrl + Shift + ↑", "提高光标所在显示器亮度", cfg.display_ctrl_enabled),
        rc("显示器亮度 −", "Win + Ctrl + Shift + ↓", "降低光标所在显示器亮度", cfg.display_ctrl_enabled),
        rc(
            "任意拖动窗口",
            match cfg.grab_move_modifier {
                1 => "Ctrl + Alt + 拖动",
                2 => "Shift + Alt + 拖动",
                _ => "Alt + 拖动",
            },
            "左键拖动移动窗口，右键拖动调整大小",
            cfg.grab_move_enabled,
        ),
        rc("设置", "托盘双击", "打开 RCopy 设置窗口", true),
        rc("托盘菜单", "托盘右键", "打开常用功能入口", true),
        // 常用 Windows 快捷键
        win("显示桌面", "Win + D", "最小化/恢复所有窗口"),
        win("文件资源管理器", "Win + E", "打开资源管理器"),
        win("锁定电脑", "Win + L", "锁定当前会话"),
        win("任务视图", "Win + Tab", "查看虚拟桌面与窗口"),
        win("窗口贴靠", "Win + ←/→/↑/↓", "将窗口贴靠到屏幕边缘"),
        win("切换窗口", "Alt + Tab", "在打开的窗口间切换"),
        win("系统截图", "Win + Shift + S", "Windows 自带截图工具"),
        win("表情符号", "Win + .", "打开表情符号面板"),
        win("快速设置", "Win + A", "打开快速设置面板"),
        win("通知中心", "Win + N", "打开通知中心与日历"),
        win("快捷链接菜单", "Win + X", "打开高级用户菜单"),
        win("任务管理器", "Ctrl + Shift + Esc", "直接打开任务管理器"),
        win("投影设置", "Win + P", "切换多显示器投影模式"),
        win("运行", "Win + R", "打开运行对话框"),
    ]
}

/// 文本条目预览：最多 3 行 / 150 字符
fn preview_text(t: &str) -> String {
    let trimmed = t.trim();
    let line_count = trimmed.lines().count();
    let mut preview: String = trimmed.lines().take(3).collect::<Vec<_>>().join("\n");
    let char_count = preview.chars().count();
    if char_count > 150 {
        preview = preview.chars().take(150).collect();
        preview.push('…');
    } else if line_count > 3 {
        preview.push_str(" …");
    }
    preview
}

/// 光标所在显示器的工作区（物理像素）
fn work_area_at(pt: POINT) -> (i32, i32, i32, i32) {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom)
        } else {
            (0, 0, 1920, 1080)
        }
    }
}
