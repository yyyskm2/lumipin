//! Win11 原生离线 OCR 引擎（Windows.Media.Ocr，零模型体积、内存零落盘、毫秒级识别）。

use crate::coords::RectPx;
use crate::ocr::{cluster_lines_to_blocks, OcrBackend, OcrDocument, OcrLine, OcrWord};
use crate::win::clipboard::BgraImage;
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::Com::COINIT_MULTITHREADED;

/// 默认本地离线 WinRT OCR 引擎。
#[derive(Debug, Default, Clone)]
pub struct WinRtOcrBackend;

/// 查询当前 Windows 11 系统已安装的 OCR 语言包 `(language_tag, display_name)`。
pub fn list_installed_ocr_languages() -> Vec<(String, String)> {
    let Ok(_com) = crate::win::ComGuard::enter(COINIT_MULTITHREADED) else {
        return Vec::new();
    };
    let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let count = langs.Size().unwrap_or(0);
    for i in 0..count {
        if let Ok(lang) = langs.GetAt(i) {
            let tag = lang
                .LanguageTag()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let name = lang
                .DisplayName()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| tag.clone());
            if !tag.is_empty() {
                out.push((tag, name));
            }
        }
    }
    out
}

fn create_engine_for_lang(source_lang: &str) -> Result<(OcrEngine, Option<String>), String> {
    let trimmed = source_lang.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| {
            "未检测到可用的 Windows 系统 OCR 语言包，请在 Windows 设置 -> 时间和语言 -> 语言和区域 中添加语言，或切换为自定义视觉 OCR".to_string()
        })?;
        let tag = engine
            .RecognizerLanguage()
            .ok()
            .and_then(|l| l.LanguageTag().ok())
            .map(|s| s.to_string());
        return Ok((engine, tag));
    }

    // 优先在已安装语言包中做大小写不敏感前缀匹配（例如 "ja" -> "ja-JP", "zh-CN" -> "zh-Hans-CN"）。
    let installed = list_installed_ocr_languages();
    let norm = normalize_lang_prefix(trimmed);
    let matched_tag = installed
        .iter()
        .find(|(tag, _)| {
            tag.eq_ignore_ascii_case(trimmed) || tag.to_ascii_lowercase().starts_with(&norm)
        })
        .map(|(tag, _)| tag.clone());

    let Some(target_tag) = matched_tag else {
        return Err(format!(
            "本机未安装 {trimmed} 的 Windows 离线 OCR 语言包（已装：{}）。可在 Windows 语言设置安装，或在 LumiPin 设置中切换为自定义视觉 OCR 接口",
            if installed.is_empty() {
                "无".to_string()
            } else {
                installed
                    .iter()
                    .map(|(t, _)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    };

    let lang = Language::CreateLanguage(&HSTRING::from(target_tag.as_str()))
        .map_err(|e| format!("构造 OCR 语言对象失败: {e}"))?;
    let engine = OcrEngine::TryCreateFromLanguage(&lang)
        .map_err(|e| format!("初始化 {target_tag} OCR 引擎失败: {e}"))?;
    Ok((engine, Some(target_tag)))
}

fn normalize_lang_prefix(lang: &str) -> String {
    match lang.to_ascii_lowercase().as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" => "zh-hans".to_string(),
        "zh-tw" | "zh-hk" | "zh-hant" => "zh-hant".to_string(),
        "en" | "en-us" | "en-gb" => "en".to_string(),
        "ja" | "jp" | "ja-jp" => "ja".to_string(),
        "ko" | "kr" | "ko-kr" => "ko".to_string(),
        other => other.to_string(),
    }
}

impl OcrBackend for WinRtOcrBackend {
    fn is_local_offline(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "Windows.Media.Ocr"
    }

    fn recognize(&self, image: &BgraImage, source_lang: &str) -> Result<OcrDocument, String> {
        if image.width == 0 || image.height == 0 {
            return Ok(OcrDocument::default());
        }
        let _com = crate::win::ComGuard::enter(COINIT_MULTITHREADED)?;
        // WinRT OcrEngine 要求单边不超过 MaxImageDimension（通常约 8192–10000 px）。
        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096).min(8192);
        let (work_img, scale_back) = if image.width > max_dim || image.height > max_dim {
            let resized = image.downscale_to_max_dim(max_dim);
            let ratio = image.width as f32 / resized.width.max(1) as f32;
            (std::borrow::Cow::Owned(resized), ratio)
        } else {
            (std::borrow::Cow::Borrowed(image), 1.0_f32)
        };

        let (engine, detected_tag) = create_engine_for_lang(source_lang)?;

        let writer = DataWriter::new().map_err(|e| format!("DataWriter 创建失败: {e}"))?;
        writer
            .WriteBytes(&work_img.pixels)
            .map_err(|e| format!("写入 OCR 像素缓冲失败: {e}"))?;
        let ibuf = writer
            .DetachBuffer()
            .map_err(|e| format!("DetachBuffer 失败: {e}"))?;

        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &ibuf,
            BitmapPixelFormat::Bgra8,
            work_img.width as i32,
            work_img.height as i32,
        )
        .map_err(|e| format!("创建 SoftwareBitmap 失败: {e}"))?;

        let async_op = engine
            .RecognizeAsync(&bitmap)
            .map_err(|e| format!("启动 WinRT OCR 识别失败: {e}"))?;
        let ocr_res = async_op
            .get()
            .map_err(|e| format!("等待 WinRT OCR 识别结果失败: {e}"))?;

        let mut lines = Vec::new();
        if let Ok(rt_lines) = ocr_res.Lines() {
            let l_count = rt_lines.Size().unwrap_or(0);
            for li in 0..l_count {
                let Ok(rt_line) = rt_lines.GetAt(li) else {
                    continue;
                };
                let mut words = Vec::new();
                let mut line_l = i32::MAX;
                let mut line_t = i32::MAX;
                let mut line_r = i32::MIN;
                let mut line_b = i32::MIN;

                if let Ok(rt_words) = rt_line.Words() {
                    let w_count = rt_words.Size().unwrap_or(0);
                    for wi in 0..w_count {
                        let Ok(w) = rt_words.GetAt(wi) else {
                            continue;
                        };
                        let Ok(br) = w.BoundingRect() else {
                            continue;
                        };
                        let wtext = w.Text().map(|s| s.to_string()).unwrap_or_default();
                        let l = (br.X * scale_back).floor() as i32;
                        let t = (br.Y * scale_back).floor() as i32;
                        let r = ((br.X + br.Width) * scale_back).ceil() as i32;
                        let b = ((br.Y + br.Height) * scale_back).ceil() as i32;
                        line_l = line_l.min(l);
                        line_t = line_t.min(t);
                        line_r = line_r.max(r);
                        line_b = line_b.max(b);
                        words.push(OcrWord {
                            rect_px: RectPx::new(l, t, r, b),
                            text: wtext,
                        });
                    }
                }
                let text = rt_line.Text().map(|s| s.to_string()).unwrap_or_default();
                if line_r > line_l && line_b > line_t && !text.trim().is_empty() {
                    lines.push(OcrLine {
                        rect_px: RectPx::new(line_l, line_t, line_r, line_b),
                        text: clean_cjk_winrt_spaces(&text),
                        words,
                    });
                }
            }
        }

        let blocks = cluster_lines_to_blocks(&lines);
        Ok(OcrDocument {
            blocks,
            lines,
            detected_language: detected_tag,
        })
    }
}

/// Windows.Media.Ocr 识别中文时常在汉字间插入多余空格，智能移除 CJK 相邻字符间的伪空格同时保留英文词间距。
pub fn clean_cjk_winrt_spaces(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for i in 0..chars.len() {
        let c = chars[i];
        if c == ' ' && i > 0 && i + 1 < chars.len() {
            let prev = chars[i - 1];
            let next = chars[i + 1];
            if is_cjk_or_fullwidth(prev) && is_cjk_or_fullwidth(next) {
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn is_cjk_or_fullwidth(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF | 0xAC00..=0xD7AF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_cjk_winrt_spaces_preserves_english_words() {
        assert_eq!(
            clean_cjk_winrt_spaces("你 好 世 界 Hello World 测 试"),
            "你好世界 Hello World 测试"
        );
    }

    #[test]
    fn test_list_installed_ocr_languages_runs_safely() {
        // 本机 Win11 应可安全查询系统 OCR 语言包列表而不崩溃。
        let langs = list_installed_ocr_languages();
        let _ = langs;
    }
}
