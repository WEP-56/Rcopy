use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

/// 列出系统已安装的 OCR 语言（供设置界面展示）
pub fn available_languages() -> String {
    language_list()
        .into_iter()
        .map(|(_, name)| name)
        .collect::<Vec<_>>()
        .join("、")
}

/// (BCP-47 标签, 显示名) 列表，枚举失败返回空
pub fn language_list() -> Vec<(String, String)> {
    (|| -> windows::core::Result<Vec<(String, String)>> {
        let langs = OcrEngine::AvailableRecognizerLanguages()?;
        let mut out = Vec::new();
        for lang in langs {
            out.push((lang.LanguageTag()?.to_string(), lang.DisplayName()?.to_string()));
        }
        Ok(out)
    })()
    .unwrap_or_default()
}

/// 按配置创建 OCR 引擎：优先使用首选语言，不可用时回退系统用户语言。
/// 返回 (引擎, 实际语言描述或回退说明)
fn create_engine() -> Result<(OcrEngine, Option<String>), String> {
    let preferred = crate::config::get().ocr_language;
    if !preferred.is_empty() {
        if let Ok(lang) = Language::CreateLanguage(&windows::core::HSTRING::from(&preferred)) {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok((engine, None));
            }
        }
        // 首选语言不可用：回退并提示排障
        if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
            return Ok((
                engine,
                Some(format!(
                    "首选语言 {preferred} 未安装，已回退系统语言。\
                     可在 Windows 设置 → 时间和语言 → 语言和区域 中添加该语言并安装\"文本识别\"可选功能。"
                )),
            ));
        }
        return Err(format!(
            "首选语言 {preferred} 与系统语言均无可用 OCR 语言包。\
             请在 Windows 设置 → 时间和语言 → 语言和区域 中添加语言，\
             并在语言选项里安装\"文本识别\"功能后重试。"
        ));
    }
    OcrEngine::TryCreateFromUserProfileLanguages().map(|e| (e, None)).map_err(|_| {
        "无法创建 OCR 引擎：未检测到任何 OCR 语言包。\
         请在 Windows 设置 → 时间和语言 → 语言和区域 中添加语言并安装\"文本识别\"功能。"
            .to_string()
    })
}

/// 对 BGRA 位图执行 OCR（阻塞，应在后台线程调用）。
/// 成功返回 (识别文本, 备注)，备注非空时表示发生了语言回退等需要提示的情况。
pub fn recognize_bgra(bgra: Vec<u8>, w: i32, h: i32) -> Result<(String, String), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        recognize_bgra_inner(bgra, w, h)
    }))
    .unwrap_or_else(|_| Err("OCR 内部异常".into()))
}

fn recognize_bgra_inner(mut bgra: Vec<u8>, mut w: i32, mut h: i32) -> Result<(String, String), String> {
    if w <= 0 || h <= 0 {
        return Err("选区无效".into());
    }

    const RPC_E_CHANGED_MODE: i32 = 0x80010106u32 as i32;
    let ro_initialized = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        Ok(()) => true,
        Err(e) if e.code().0 == RPC_E_CHANGED_MODE => false,
        Err(e) => return Err(format!("初始化 OCR 线程失败: {e}")),
    };
    let _ro = RoGuard(ro_initialized);

    let (engine, note) = create_engine()?;

    // 引擎有最大尺寸限制，超出则降采样
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600) as i32;
    if w > max_dim || h > max_dim {
        let factor = ((w.max(h) + max_dim - 1) / max_dim).max(1);
        let (nw, nh) = ((w / factor).max(1), (h / factor).max(1));
        let mut small = Vec::with_capacity((nw * nh * 4) as usize);
        for y in 0..nh {
            for x in 0..nw {
                let i = (((y * factor) * w + x * factor) * 4) as usize;
                small.extend_from_slice(&bgra[i..i + 4]);
            }
        }
        bgra = small;
        w = nw;
        h = nh;
    }

    let buffer = CryptographicBuffer::CreateFromByteArray(&bgra)
        .map_err(|e| format!("创建缓冲失败: {e}"))?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w, h)
        .map_err(|e| format!("创建位图失败: {e}"))?;

    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("识别失败: {e}"))?
        .get()
        .map_err(|e| format!("识别失败: {e}"))?;

    let lines_view = result.Lines().map_err(|e| format!("读取结果失败: {e}"))?;
    let mut lines = Vec::new();
    for line in lines_view {
        let mut text = String::new();
        if let Ok(words) = line.Words() {
            for word in words {
                if let Ok(t) = word.Text() {
                    let t = t.to_string();
                    // Windows OCR 会在 CJK 字符间插入空格，按邻接字符类型决定是否保留
                    if !text.is_empty() {
                        let prev_cjk = text.chars().last().map(is_cjk).unwrap_or(false);
                        let next_cjk = t.chars().next().map(is_cjk).unwrap_or(false);
                        if !(prev_cjk && next_cjk) {
                            text.push(' ');
                        }
                    }
                    text.push_str(&t);
                }
            }
        }
        if text.is_empty() {
            if let Ok(t) = line.Text() {
                text = t.to_string();
            }
        }
        lines.push(text);
    }

    let joined = lines.join("\n");
    if joined.trim().is_empty() {
        Err("未识别到文字".into())
    } else {
        Ok((joined, note.unwrap_or_default()))
    }
}

struct RoGuard(bool);

impl Drop for RoGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF01..=0xFF60 | 0x20000..=0x2FA1F)
}
