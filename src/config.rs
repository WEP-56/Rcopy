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
    // 截图 OCR
    pub ocr_enabled: bool,
    // 吸色器
    pub picker_enabled: bool,
    pub picker_format: u8, // 0 = HEX, 1 = RGB
    // 窗口置顶
    pub topmost_enabled: bool,
    // 扩展工具
    pub ruler_enabled: bool,
    pub shortcut_guide_enabled: bool,
    pub mouse_find_enabled: bool,
    pub mouse_click_highlight: bool,
    pub crop_lock_enabled: bool,
    // 常规
    pub autostart: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            clip_enabled: true,
            clip_auto_paste: true,
            clip_max_text: 100,
            clip_max_image: 10,
            ocr_enabled: true,
            picker_enabled: true,
            picker_format: 0,
            topmost_enabled: true,
            ruler_enabled: true,
            shortcut_guide_enabled: true,
            mouse_find_enabled: true,
            mouse_click_highlight: false,
            crop_lock_enabled: true,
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
