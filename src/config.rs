use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// 全局配置。每个功能模块占用独立字段组，新增模块时在此扩展并保持
/// `#[serde(default)]`，旧配置文件可无缝升级。
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    // 剪贴板历史
    pub clip_enabled: bool,
    pub clip_auto_paste: bool,
    pub clip_max_text: usize,
    pub clip_max_image: usize,
    /// 弹窗回车的默认动作：0 = 直接粘贴，1 = 粘贴为纯文本，2 = 粘贴为临时文件
    pub clip_default_action: u8,
    // 截图 OCR
    pub ocr_enabled: bool,
    /// 首选识别语言 BCP-47 标签，空 = 跟随系统用户语言
    pub ocr_language: String,
    // 吸色器
    pub picker_enabled: bool,
    pub picker_format: u8, // 0 HEX, 1 RGB, 2 HSL, 3 HSV, 4 CMYK
    /// 最近取色历史（HEX，最新在前，小容量）
    pub picker_history: Vec<String>,
    // 窗口置顶
    pub topmost_enabled: bool,
    pub topmost_border: bool,
    pub topmost_border_color: String, // "#RRGGBB"
    pub topmost_border_thickness: u32, // 物理像素
    pub topmost_border_opacity: u32,   // 0-100
    /// 排除列表：进程名或窗口类名，逗号/换行分隔
    pub topmost_exclude: String,
    pub topmost_fullscreen_protect: bool,
    // 保持唤醒
    pub awake_keep_display: bool,
    // 扩展工具
    pub ruler_enabled: bool,
    pub shortcut_guide_enabled: bool,
    pub mouse_find_enabled: bool,
    pub mouse_click_highlight: bool,
    pub mouse_highlight_color: String, // "#RRGGBB"
    pub mouse_highlight_radius: u32,   // 逻辑像素
    pub mouse_highlight_duration: u32, // 毫秒
    pub crop_lock_enabled: bool,
    // Grab And Move
    pub grab_move_enabled: bool,
    /// 0 = Alt, 1 = Ctrl+Alt, 2 = Shift+Alt
    pub grab_move_modifier: u8,
    pub grab_move_exclude: String,
    // Light Switch
    pub light_switch_enabled: bool,
    /// 0 = 仅手动, 1 = 固定时间, 2 = 日出日落
    pub light_switch_mode: u8,
    pub light_time_light: String, // "07:00" 切亮
    pub light_time_dark: String,  // "19:00" 切暗
    pub light_lat: f64,
    pub light_lon: f64,
    // 显示器亮度
    pub display_ctrl_enabled: bool,
    // 命令面板
    pub palette_enabled: bool,
    // 常规
    /// RCopy 界面配色：0 = 跟随系统，1 = 亮色，2 = 暗色
    pub ui_theme: u8,
    pub autostart: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            clip_enabled: true,
            clip_auto_paste: true,
            clip_max_text: 100,
            clip_max_image: 10,
            clip_default_action: 0,
            ocr_enabled: true,
            ocr_language: String::new(),
            picker_enabled: true,
            picker_format: 0,
            picker_history: Vec::new(),
            topmost_enabled: true,
            topmost_border: true,
            topmost_border_color: "#0078D4".into(),
            topmost_border_thickness: 3,
            topmost_border_opacity: 85,
            topmost_exclude: String::new(),
            topmost_fullscreen_protect: true,
            awake_keep_display: true,
            ruler_enabled: true,
            shortcut_guide_enabled: true,
            mouse_find_enabled: true,
            mouse_click_highlight: false,
            mouse_highlight_color: "#0078D4".into(),
            mouse_highlight_radius: 26,
            mouse_highlight_duration: 650,
            crop_lock_enabled: true,
            grab_move_enabled: false,
            grab_move_modifier: 0,
            grab_move_exclude: String::new(),
            light_switch_enabled: false,
            light_switch_mode: 0,
            light_time_light: "07:00".into(),
            light_time_dark: "19:00".into(),
            light_lat: 39.9,
            light_lon: 116.4,
            display_ctrl_enabled: false,
            palette_enabled: true,
            ui_theme: 0,
            autostart: false,
        }
    }
}

static CONFIG: OnceLock<Mutex<Config>> = OnceLock::new();

pub fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("rcopy")
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn init() {
    let cfg = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let _ = CONFIG.set(Mutex::new(cfg));
}

pub fn get() -> Config {
    CONFIG.get().expect("config not initialized").lock().unwrap().clone()
}

pub fn update(f: impl FnOnce(&mut Config)) {
    let snapshot = {
        let mut guard = CONFIG.get().expect("config not initialized").lock().unwrap();
        f(&mut guard);
        guard.clone()
    };
    let _ = std::fs::create_dir_all(data_dir());
    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
        let _ = std::fs::write(config_path(), json);
    }
}

/// 解析 "#RRGGBB" 为 (r, g, b)，失败时返回默认蓝
pub fn parse_hex_color(s: &str) -> (u8, u8, u8) {
    let t = s.trim().trim_start_matches('#');
    if t.len() == 6 {
        if let Ok(v) = u32::from_str_radix(t, 16) {
            return (((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8);
        }
    }
    (0x00, 0x78, 0xD4)
}

/// 解析 "HH:MM"，返回当天分钟数
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}
