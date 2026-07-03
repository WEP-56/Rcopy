use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

/// 列出系统已安装的 OCR 语言（供设置界面展示）
pub fn available_languages() -> String {
    (|| -> windows::core::Result<String> {
        let langs = OcrEngine::AvailableRecognizerLanguages()?;
        let mut names = Vec::new();
        for lang in langs {
            names.push(lang.DisplayName()?.to_string());
        }
        Ok(names.join("、"))
    })()
    .unwrap_or_default()
}

/// 对 BGRA 位图执行 OCR（阻塞，应在后台线程调用）
pub fn recognize_bgra(bgra: Vec<u8>, w: i32, h: i32) -> Result<String, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        recognize_bgra_inner(bgra, w, h)
    }))
    .unwrap_or_else(|_| Err("OCR 内部异常".into()))
}

fn recognize_bgra_inner(mut bgra: Vec<u8>, mut w: i32, mut h: i32) -> Result<String, String> {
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

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|_| "无法创建 OCR 引擎，请检查是否已安装语言包".to_string())?;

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
        Ok(joined)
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
