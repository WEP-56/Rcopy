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
mod config;
mod history;
mod input;
mod ocr;
mod worker;

slint::include_modules!();

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Mutex;

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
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
    OcrDone(Result<String, String>),
    OpenSettings,
    AwakeChanged(bool),
    HotkeyWarning(String),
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
    ocr_result: RefCell<Option<OcrResultWindow>>,
    /// 当前冻结帧（OCR 选区 / 吸色器共用）
    shot: RefCell<Option<Shot>>,
    /// 弹出剪贴板前的前台窗口，自动粘贴目标
    prev_fg: Cell<isize>,
    /// 弹窗当前搜索词
    filter: RefCell<String>,
    /// 弹窗列表索引 → 历史条目 id
    visible: RefCell<Vec<u64>>,
    popup_watch_active: Cell<bool>,
    /// 吸色器当前颜色与上次采样点
    picked_color: Cell<(u8, u8, u8)>,
    last_sample: Cell<(i32, i32)>,
    /// 设置窗口未打开时暂存的状态
    hotkey_warning: RefCell<String>,
    awake: Cell<bool>,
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

    let app = Rc::new(App {
        settings: RefCell::new(None),
        popup: RefCell::new(None),
        ocr_overlay: RefCell::new(None),
        picker: RefCell::new(None),
        ocr_result: RefCell::new(None),
        shot: RefCell::new(None),
        prev_fg: Cell::new(0),
        filter: RefCell::new(String::new()),
        visible: RefCell::new(Vec::new()),
        popup_watch_active: Cell::new(false),
        picked_color: Cell::new((0, 0, 0)),
        last_sample: Cell::new((-1, -1)),
        hotkey_warning: RefCell::new(String::new()),
        awake: Cell::new(false),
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
                AppEvent::OcrDone(res) => self.show_ocr_result(res),
                AppEvent::OpenSettings => self.show_settings(),
                AppEvent::AwakeChanged(on) => {
                    self.awake.set(on);
                    if let Some(s) = self.settings.borrow().as_ref() {
                        s.set_awake_active(on);
                    }
                }
                AppEvent::HotkeyWarning(text) => {
                    if let Some(s) = self.settings.borrow().as_ref() {
                        s.set_hotkey_warning(text.clone().into());
                    }
                    *self.hotkey_warning.borrow_mut() = text;
                }
                AppEvent::Quit => {
                    let _ = slint::quit_event_loop();
                }
            }
        }
    }

    // ---------- 设置窗口 ----------

    fn ensure_settings(self: &Rc<Self>) -> SettingsWindow {
        if let Some(s) = self.settings.borrow().as_ref() {
            return s.clone_strong();
        }
        let s = SettingsWindow::new().expect("create settings window");
        let cfg = config::get();
        s.set_clip_enabled(cfg.clip_enabled);
        s.set_clip_auto_paste(cfg.clip_auto_paste);
        s.set_clip_max_text(cfg.clip_max_text as i32);
        s.set_clip_max_image(cfg.clip_max_image as i32);
        s.set_ocr_enabled(cfg.ocr_enabled);
        s.set_picker_enabled(cfg.picker_enabled);
        s.set_picker_format(cfg.picker_format as i32);
        s.set_topmost_enabled(cfg.topmost_enabled);
        s.set_autostart(cfg.autostart);
        s.set_ocr_langs(ocr::available_languages().into());
        s.set_awake_active(self.awake.get());
        s.set_hotkey_warning(self.hotkey_warning.borrow().clone().into());

        let app = self.clone();
        s.on_config_changed(move || {
            let slot = app.settings.borrow();
            let Some(s) = slot.as_ref() else { return };
            let autostart = s.get_autostart();
            config::update(|c| {
                c.clip_enabled = s.get_clip_enabled();
                c.clip_auto_paste = s.get_clip_auto_paste();
                c.clip_max_text = s.get_clip_max_text().max(1) as usize;
                c.clip_max_image = s.get_clip_max_image().max(0) as usize;
                c.ocr_enabled = s.get_ocr_enabled();
                c.picker_enabled = s.get_picker_enabled();
                c.picker_format = s.get_picker_format() as u8;
                c.topmost_enabled = s.get_topmost_enabled();
                c.autostart = autostart;
            });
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
            worker::post_to_worker(worker::WM_APP_AWAKE, on as usize);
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
        s
    }

    fn show_settings(self: &Rc<Self>) {
        let s = self.ensure_settings();
        let _ = s.show();
        if let Some(hwnd) = input::find_window_by_title("RCopy 设置") {
            input::force_foreground(hwnd);
        }
    }

    // ---------- 剪贴板弹窗 ----------

    fn ensure_popup(self: &Rc<Self>) -> ClipboardPopup {
        if let Some(p) = self.popup.borrow().as_ref() {
            return p.clone_strong();
        }
        let p = ClipboardPopup::new().expect("create clipboard popup");

        let app = self.clone();
        p.on_choose(move |idx| app.choose_clip(idx as usize));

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

    fn choose_clip(self: &Rc<Self>, idx: usize) {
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

        worker::SUPPRESS_CLIPBOARD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ok = match payload {
            Payload::Text(t) => arboard::Clipboard::new()
                .and_then(|mut cb| cb.set_text(t))
                .is_ok(),
            Payload::Image(png) => match history::decode_png(&png) {
                Some((rgba, w, h)) => clipboard::set_image_rgba(&rgba, w, h, &png).is_ok(),
                None => false,
            },
        };

        let prev = self.prev_fg.get();
        if ok && config::get().clip_auto_paste && prev != 0 {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(120));
                input::force_foreground(HWND(prev as *mut _));
                std::thread::sleep(std::time::Duration::from_millis(80));
                input::send_ctrl_v();
            });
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

    fn show_ocr_result(self: &Rc<Self>, res: Result<String, String>) {
        let r = self.ensure_ocr_result();
        match res {
            Ok(text) => {
                // OCR 结果直接进剪贴板（不抑制监听，顺便留在历史里）
                let chars = text.chars().count();
                let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
                r.set_result_text(text.into());
                r.set_status_text(format!("已复制到剪贴板 · {} 字", chars).into());
            }
            Err(e) => {
                r.set_result_text("".into());
                r.set_status_text(format!("识别失败：{}", e).into());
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

        let app = self.clone();
        p.on_moved(move |x, y| app.picker_sample(x, y));

        let app = self.clone();
        p.on_picked(move || {
            let (r, g, b) = app.picked_color.get();
            let text = if config::get().picker_format == 0 {
                format!("#{:02X}{:02X}{:02X}", r, g, b)
            } else {
                format!("rgb({}, {}, {})", r, g, b)
            };
            app.close_picker();
            app.shot.borrow_mut().take();
            let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.clone()));
            worker::balloon(&format!("已复制颜色 {}", text));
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
        let p = self.ensure_picker();
        let rgba = shot.to_rgba();
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, shot.w as u32, shot.h as u32);
        p.set_shot(Image::from_rgba8(buf));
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
        picker.set_hex_text(format!("#{:02X}{:02X}{:02X}", r, g, b).into());
        picker.set_rgb_text(format!("rgb({}, {}, {})", r, g, b).into());
        picker.set_current(slint::Color::from_rgb_u8(r, g, b));

        // 15×11 像素放大镜
        const LW: i32 = 15;
        const LH: i32 = 11;
        let mut loupe = Vec::with_capacity((LW * LH * 4) as usize);
        for dy in -(LH / 2)..=(LH / 2) {
            for dx in -(LW / 2)..=(LW / 2) {
                let (sr, sg, sb) = shot.pixel(px + dx, py + dy).unwrap_or((30, 30, 30));
                loupe.extend_from_slice(&[sr, sg, sb, 255]);
            }
        }
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&loupe, LW as u32, LH as u32);
        picker.set_loupe(Image::from_rgba8(buf));
    }

    // ---------- 公共 ----------

    fn overlay_busy(&self) -> bool {
        let ocr_visible = self
            .ocr_overlay
            .borrow()
            .as_ref()
            .map(|o| o.window().is_visible())
            .unwrap_or(false);
        let picker_visible = self
            .picker
            .borrow()
            .as_ref()
            .map(|p| p.window().is_visible())
            .unwrap_or(false);
        ocr_visible || picker_visible
    }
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
