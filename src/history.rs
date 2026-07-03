use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub enum ClipData {
    Text(String),
    Image {
        png: Vec<u8>,
        w: u32,
        h: u32,
        thumb_rgba: Vec<u8>,
        thumb_w: u32,
        thumb_h: u32,
    },
}

pub struct ClipEntry {
    pub id: u64,
    pub data: ClipData,
    pub pinned: bool,
    pub at: u64, // unix 秒
}

#[derive(Default)]
pub struct History {
    /// 新条目在前
    pub entries: Vec<ClipEntry>,
    next_id: u64,
}

/// 持久化格式：仅保存文本条目（图片体积大且价值随时间衰减）
#[derive(Serialize, Deserialize)]
struct PersistEntry {
    text: String,
    pinned: bool,
    at: u64,
}

static HISTORY: OnceLock<Mutex<History>> = OnceLock::new();

pub fn init() {
    let mut h = History::default();
    let path = crate::config::data_dir().join("history.json");
    if let Some(list) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<PersistEntry>>(&s).ok())
    {
        for p in list {
            h.next_id += 1;
            h.entries.push(ClipEntry {
                id: h.next_id,
                data: ClipData::Text(p.text),
                pinned: p.pinned,
                at: p.at,
            });
        }
    }
    let _ = HISTORY.set(Mutex::new(h));
}

pub fn lock() -> std::sync::MutexGuard<'static, History> {
    HISTORY.get().expect("history not initialized").lock().unwrap()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl History {
    pub fn add_text(&mut self, text: String, max_text: usize) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        // 去重：已有相同文本则移到最前
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| matches!(&e.data, ClipData::Text(t) if *t == text))
        {
            let mut e = self.entries.remove(pos);
            e.at = now_secs();
            self.entries.insert(0, e);
            return true;
        }
        self.next_id += 1;
        self.entries.insert(
            0,
            ClipEntry {
                id: self.next_id,
                data: ClipData::Text(text),
                pinned: false,
                at: now_secs(),
            },
        );
        self.trim(max_text, usize::MAX);
        true
    }

    pub fn add_image(&mut self, rgba: &[u8], w: u32, h: u32, max_image: usize) -> bool {
        if max_image == 0 || rgba.len() < (w * h * 4) as usize {
            return false;
        }
        let png = match encode_png(rgba, w, h) {
            Some(p) => p,
            None => return false,
        };
        // 去重：与最近一张图片完全一致则跳过
        if let Some(e) = self.entries.iter().find(|e| matches!(e.data, ClipData::Image { .. })) {
            if let ClipData::Image { png: prev, .. } = &e.data {
                if *prev == png {
                    return false;
                }
            }
        }
        let (thumb_rgba, thumb_w, thumb_h) = make_thumbnail(rgba, w, h, 220, 152);
        self.next_id += 1;
        self.entries.insert(
            0,
            ClipEntry {
                id: self.next_id,
                data: ClipData::Image { png, w, h, thumb_rgba, thumb_w, thumb_h },
                pinned: false,
                at: now_secs(),
            },
        );
        self.trim(usize::MAX, max_image);
        true
    }

    /// 淘汰最旧的未固定条目，使文本/图片数量不超上限
    fn trim(&mut self, max_text: usize, max_image: usize) {
        let count = |entries: &[ClipEntry], img: bool| {
            entries
                .iter()
                .filter(|e| matches!(e.data, ClipData::Image { .. }) == img)
                .count()
        };
        while count(&self.entries, false) > max_text {
            if !self.remove_oldest_unpinned(false) {
                break;
            }
        }
        while count(&self.entries, true) > max_image {
            if !self.remove_oldest_unpinned(true) {
                break;
            }
        }
    }

    fn remove_oldest_unpinned(&mut self, image: bool) -> bool {
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|e| !e.pinned && matches!(e.data, ClipData::Image { .. }) == image)
        {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.entries.retain(|e| e.id != id);
    }

    pub fn toggle_pin(&mut self, id: u64) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.pinned = !e.pinned;
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn get(&self, id: u64) -> Option<&ClipEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn save(&self) {
        let list: Vec<PersistEntry> = self
            .entries
            .iter()
            .filter_map(|e| match &e.data {
                ClipData::Text(t) => Some(PersistEntry { text: t.clone(), pinned: e.pinned, at: e.at }),
                _ => None,
            })
            .collect();
        let _ = std::fs::create_dir_all(crate::config::data_dir());
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = std::fs::write(crate::config::data_dir().join("history.json"), json);
        }
    }
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&rgba[..(w * h * 4) as usize]).ok()?;
    }
    Some(out)
}

pub fn decode_png(data: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(data);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

/// 均值降采样生成缩略图
fn make_thumbnail(rgba: &[u8], w: u32, h: u32, max_w: u32, max_h: u32) -> (Vec<u8>, u32, u32) {
    if w <= max_w && h <= max_h {
        return (rgba.to_vec(), w, h);
    }
    let factor = ((w + max_w - 1) / max_w).max((h + max_h - 1) / max_h).max(1);
    let tw = (w / factor).max(1);
    let th = (h / factor).max(1);
    let mut out = Vec::with_capacity((tw * th * 4) as usize);
    for ty in 0..th {
        for tx in 0..tw {
            let (mut r, mut g, mut b, mut a, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
            for dy in 0..factor {
                for dx in 0..factor {
                    let sx = tx * factor + dx;
                    let sy = ty * factor + dy;
                    if sx < w && sy < h {
                        let i = ((sy * w + sx) * 4) as usize;
                        r += rgba[i] as u32;
                        g += rgba[i + 1] as u32;
                        b += rgba[i + 2] as u32;
                        a += rgba[i + 3] as u32;
                        n += 1;
                    }
                }
            }
            let n = n.max(1);
            out.extend_from_slice(&[(r / n) as u8, (g / n) as u8, (b / n) as u8, (a / n) as u8]);
        }
    }
    (out, tw, th)
}

/// "刚刚 / 5 分钟前 / 2 小时前 / 3 天前"
pub fn relative_time(at: u64) -> String {
    let now = now_secs();
    let diff = now.saturating_sub(at);
    match diff {
        0..=59 => "刚刚".into(),
        60..=3599 => format!("{} 分钟前", diff / 60),
        3600..=86399 => format!("{} 小时前", diff / 3600),
        _ => format!("{} 天前", diff / 86400),
    }
}
