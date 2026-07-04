//! 剪贴板"粘贴为临时文件"的落盘与生命周期管理。
//! 目录：%APPDATA%\rcopy\temp，启动时清理 3 天前的旧文件并限制总大小 256 MB。

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

pub fn temp_dir() -> PathBuf {
    crate::config::data_dir().join("temp")
}

fn timestamp_name(ext: &str) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("rcopy_{}.{}", now, ext)
}

pub fn write_text(text: &str) -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let path = dir.join(timestamp_name("txt"));
    std::fs::write(&path, text.as_bytes()).map_err(|e| format!("写入临时文件失败: {e}"))?;
    Ok(path)
}

pub fn write_png(png: &[u8]) -> Result<PathBuf, String> {
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let path = dir.join(timestamp_name("png"));
    std::fs::write(&path, png).map_err(|e| format!("写入临时文件失败: {e}"))?;
    Ok(path)
}

/// 启动时调用：删除 3 天前的文件；若目录仍超 256 MB，从最旧开始删
pub fn cleanup() {
    let dir = temp_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let now = SystemTime::now();
    let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(now);
        if now.duration_since(modified).unwrap_or(Duration::ZERO) > Duration::from_secs(3 * 86400)
        {
            let _ = std::fs::remove_file(entry.path());
        } else {
            files.push((entry.path(), modified, meta.len()));
        }
    }
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    const LIMIT: u64 = 256 * 1024 * 1024;
    if total > LIMIT {
        files.sort_by_key(|f| f.1);
        for (path, _, len) in files {
            if total <= LIMIT {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}
