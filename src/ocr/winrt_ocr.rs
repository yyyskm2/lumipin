//! Win11 原生离线 OCR 引擎（Windows.Media.Ocr，零模型体积、内存零落盘、毫秒级识别）。

use crate::coords::RectPx;
use crate::ocr::{cluster_lines_to_blocks, OcrBackend, OcrDocument, OcrLine, OcrWord};
use crate::win::clipboard::BgraImage;
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{
    RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED,
};

/// 语言枚举和识别均会激活 WinRT 对象，必须在同一线程成对初始化与释放。
struct OcrRuntime(std::marker::PhantomData<*mut ()>);

impl OcrRuntime {
    fn enter() -> Result<Self, String> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)
                .or_else(|err| {
                    if err.code() == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
                        RoInitialize(RO_INIT_SINGLETHREADED)
                    } else {
                        Err(err)
                    }
                })
                .map_err(|e| format!("初始化 WinRT OCR 失败: {e}"))?;
        }
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for OcrRuntime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

/// 默认本地离线 WinRT OCR 引擎。
#[derive(Debug, Default, Clone)]
pub struct WinRtOcrBackend;

/// 查询当前 Windows 11 系统已安装的 OCR 语言包 `(language_tag, display_name)`。
pub fn list_installed_ocr_languages() -> Vec<(String, String)> {
    let Ok(_com) = OcrRuntime::enter() else {
        return Vec::new();
    };
    // 独立枚举后线程可能立刻退出 WinRT，避免跨初始化周期缓存这次查询的工厂指针。
    use windows::core::{factory, Interface};
    use windows::Foundation::Collections::IVectorView;
    use windows::Media::Ocr::IOcrEngineStatics;
    let Ok(api) = factory::<OcrEngine, IOcrEngineStatics>() else {
        return Vec::new();
    };
    let mut raw = std::ptr::null_mut();
    // 成功时 WinRT 返回一个由调用方释放的 IVectorView<Language> 引用。
    let result = unsafe { (api.vtable().AvailableRecognizerLanguages)(api.as_raw(), &mut raw) };
    if result.is_err() || raw.is_null() {
        return Vec::new();
    }
    let langs = unsafe { IVectorView::<Language>::from_raw(raw) };
    let Ok(count) = langs.Size() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(count as usize);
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
        let _com = OcrRuntime::enter()?;
        // WinRT OcrEngine 要求单边不超过 MaxImageDimension（通常约 8192–10000 px）。
        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096).min(8192);
        let (work_img, scale_back) = if image.width > max_dim || image.height > max_dim {
            let resized = image.downscale_to_max_dim(max_dim);
            let ratio = image.width as f32 / resized.width.max(1) as f32;
            (std::borrow::Cow::Owned(resized), ratio)
        } else {
            (std::borrow::Cow::Borrowed(image), 1.0_f32)
        };

        let automatic =
            source_lang.trim().is_empty() || source_lang.trim().eq_ignore_ascii_case("auto");
        let (mut engine, mut detected_tag) = create_engine_for_lang(source_lang)?;
        // 英文引擎在中文段落上可能只产出乱码，先用能识别两种文字的中文包判断字种。
        // 其他系统语言仍遵循 Windows 首选项，手选语言始终只用指定引擎。
        if automatic && detected_tag.as_deref().is_some_and(|s| s.starts_with("en")) {
            if let Ok(chinese) = create_engine_for_lang("zh-CN") {
                (engine, detected_tag) = chinese;
            }
        }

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

        // 位图已复制像素，复核期间无需保留缩放图和输入缓冲。
        drop(ibuf);
        drop(writer);
        drop(work_img);
        let chinese = detected_tag.as_deref().is_some_and(|s| s.starts_with("zh"));
        let mut lines = read_lines(&engine, &bitmap, scale_back, chinese)?;
        drop(engine);
        if automatic && chinese && (lines.is_empty() || lines.iter().any(english_candidate)) {
            // 两次识别复用同一张位图。英语包缺失或复核失败时，首轮结果仍然可用。
            if let Ok((english, tag)) = create_engine_for_lang("en") {
                if let Ok(mut second) = read_lines(&english, &bitmap, scale_back, false) {
                    preserve_heading_icons(&lines, &mut second);
                    if prefer_english(&lines, &second) {
                        lines = second;
                        detected_tag = tag;
                    } else {
                        refine_english_lines(&mut lines, &second);
                    }
                }
            }
        }
        Ok(OcrDocument {
            blocks: cluster_lines_to_blocks(&lines),
            lines,
            detected_language: detected_tag,
        })
    }
}

fn latin_count(line: &OcrLine) -> usize {
    line.text.bytes().filter(u8::is_ascii_alphabetic).count()
}

fn is_han(c: char) -> bool {
    matches!(c, '㐀'..='䶿' | '一'..='鿿' | '豈'..='﫿')
}

fn english_candidate(line: &OcrLine) -> bool {
    let letters = latin_count(line);
    letters >= 2 && letters * 2 >= line.text.chars().count()
}

/// 英文引擎有时把标题前的小图标读成短字母数字串。只有剩余标题与首轮文字和位置
/// 均一致时才采用首轮框，避免把图标盖进译文背景。
fn preserve_heading_icons(first: &[OcrLine], second: &mut [OcrLine]) {
    for line in second {
        let [prefix, start, ..] = line.words.as_slice() else {
            continue;
        };
        let r = prefix.rect_px;
        let h = line.rect_px.height();
        if prefix.text.len() > 3
            || !prefix.text.bytes().any(|c| c.is_ascii_digit())
            || !prefix.text.bytes().any(|c| c.is_ascii_alphabetic())
            || r.height() * 4 > h * 3
            || r.width() > h
            || start.rect_px.left - r.right < h / 4
        {
            continue;
        }
        let Some(tail) = line.text.strip_prefix(&prefix.text) else {
            continue;
        };
        if let Some(original) = first.iter().find(|l| {
            l.text == tail.trim_start()
                && (l.rect_px.left - start.rect_px.left).abs() <= 2
                && (l.rect_px.top - line.rect_px.top).abs() <= 2
                && (l.rect_px.right - line.rect_px.right).abs() <= 2
        }) {
            line.clone_from(original);
        }
    }
}

fn prefer_english(first: &[OcrLine], second: &[OcrLine]) -> bool {
    // 中文包常把横线和加号当成“一”和“十”。仅在长英文行中容忍这些符号。
    if first.iter().any(|line| {
        let allow_symbols = english_candidate(line);
        line.text
            .chars()
            .any(|c| is_han(c) && !(allow_symbols && matches!(c, '一' | '十')))
    }) {
        return false;
    }
    let letters = second.iter().map(latin_count).sum::<usize>();
    letters >= 2 && letters * 10 >= first.iter().map(latin_count).sum::<usize>() * 9
}

fn refine_english_lines(first: &mut [OcrLine], second: &[OcrLine]) {
    // 混排仅允许一对一替换，整行连同词框一起更新，避免划词坐标与文字错位。
    for line in first {
        if line.text.chars().any(is_han) || !english_candidate(line) {
            continue;
        }
        let a = line.rect_px;
        let mut candidates = second.iter().filter(|other| {
            let b = other.rect_px;
            let overlap = a.intersect(b);
            overlap.height() * 3 >= a.height().max(b.height()) * 2
                && overlap.width() * 4 >= a.width().max(b.width()) * 3
        });
        if let Some(other) = candidates.next() {
            if candidates.next().is_none() && latin_count(other) * 10 >= latin_count(line) * 9 {
                line.clone_from(other);
            }
        }
    }
}

fn read_lines(
    engine: &OcrEngine,
    bitmap: &SoftwareBitmap,
    scale_back: f32,
    chinese: bool,
) -> Result<Vec<OcrLine>, String> {
    let async_op = engine
        .RecognizeAsync(bitmap)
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
                    text: if chinese {
                        clean_line(&text, &words, line_b - line_t)
                    } else {
                        text
                    },
                    words,
                });
            }
        }
    }

    Ok(lines)
}

/// 中文识别包会拆开拉丁单词。仅在拉丁文占主导、词框与原文一致时按实际字距修正。
fn clean_line(text: &str, words: &[OcrWord], height: i32) -> String {
    let letters = text.chars().filter(|c| c.is_ascii_alphabetic()).count();
    if letters < 8
        || letters * 2 < text.chars().count()
        || !text
            .split_whitespace()
            .eq(words.iter().map(|w| w.text.as_str()))
    {
        return clean_cjk_winrt_spaces(text);
    }
    let mut out = String::with_capacity(text.len());
    for (i, word) in words.iter().enumerate() {
        let token = word.text.as_str();
        if i > 0 {
            let prev = &words[i - 1];
            let gap = word.rect_px.left - prev.rect_px.right;
            let close = gap >= 0 && gap <= (height / 6).clamp(1, 4);
            let join = close
                && prev.text.ends_with(|c: char| c.is_ascii_alphanumeric())
                && token.starts_with(|c: char| c.is_ascii_alphanumeric());
            let decimal = matches!(prev.text.as_str(), "．" | ".")
                && i > 1
                && words[i - 2].text.ends_with(|c: char| c.is_ascii_digit())
                && token.starts_with(|c: char| c.is_ascii_digit());
            if !join && !decimal && !matches!(token, "．" | "，" | "." | ",") {
                out.push(' ');
            }
        }
        out.push_str(match token {
            "．" => ".",
            "，" => ",",
            _ => token,
        });
    }
    out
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
    fn repair_split_latin_words_without_losing_spaces_or_version_dots() {
        let words = [
            ("try", 1, 25),
            ("i", 32, 34),
            ("nstead", 37, 93),
            ("v6", 100, 119),
            ("．", 121, 124),
            ("1", 128, 135),
        ]
        .into_iter()
        .map(|(s, x, right)| OcrWord {
            text: s.into(),
            rect_px: RectPx::new(x, 0, right, 20),
        })
        .collect::<Vec<_>>();
        assert_eq!(
            clean_line("try i nstead v6 ． 1", &words, 20),
            "try instead v6.1"
        );
    }

    #[test]
    fn test_clean_cjk_winrt_spaces_preserves_english_words() {
        assert_eq!(
            clean_cjk_winrt_spaces("你 好 世 界 Hello World 测 试"),
            "你好世界 Hello World 测试"
        );
    }

    fn line(s: &str, y: i32) -> OcrLine {
        let rect_px = RectPx::new(10, y, 280, y + 20);
        OcrLine {
            text: s.into(),
            rect_px,
            words: vec![OcrWord {
                text: s.into(),
                rect_px,
            }],
        }
    }

    #[test]
    fn auto_english_requires_coverage_and_protects_chinese() {
        let english = [line("With Node.js 22.6+ and Rust", 0)];
        assert!(prefer_english(
            &[line("With Node.js 22.6 十 and Rust", 0)],
            &english
        ));
        assert!(prefer_english(&[], &english));
        assert!(!prefer_english(&english, &[line("With", 0)]));
        assert!(!prefer_english(&english, &[]));
        assert!(!prefer_english(
            &[line("使用 Node.js 和 Rust", 0)],
            &english
        ));
        assert!(!english_candidate(&line("这是中文标题", 0)));
        assert!(!english_candidate(&line("123.45", 0)));
        assert!(english_candidate(&line("OK", 0)));
    }

    #[test]
    fn icon_requires_small_prefix_and_matching_title_at_same_position() {
        let title = line("Try it", 40);
        let mut extra = title.clone();
        extra.text = "c9 Try it".into();
        extra.rect_px.left = -10;
        extra.words.insert(
            0,
            OcrWord {
                text: "c9".into(),
                rect_px: RectPx::new(-10, 40, 2, 51),
            },
        );
        let mut second = [extra.clone()];
        preserve_heading_icons(&[line("Try it", 90)], &mut second);
        assert_eq!(second[0], extra);
        preserve_heading_icons(std::slice::from_ref(&title), &mut second);
        assert_eq!(second[0], title);
    }

    #[test]
    fn mixed_page_replaces_only_aligned_english_lines_and_their_words() {
        let mut first = [
            line("中文标题", 0),
            line("Try lt", 40),
            line("Run test", 80),
        ];
        let second = [
            line("Noise", 0),
            line("Try it", 41),
            line("Unexpected", 110),
        ];
        assert!(!prefer_english(&first, &second));
        refine_english_lines(&mut first, &second);
        assert_eq!(first[0].text, "中文标题");
        assert_eq!(first[1], second[1]);
        assert_eq!(first[2].text, "Run test");
    }

    #[test]
    #[ignore = "需要本机 Windows OCR 语言包及 WIC"]
    fn enumerate_decode_then_repeat_local_ocr() {
        let installed = list_installed_ocr_languages();
        assert!(!installed.is_empty());
        let img = BgraImage::new_solid(300, 120, 255, 255, 255, 255);
        let png = crate::win::clipboard::encode_png_wic(&img).unwrap();
        for _ in 0..2 {
            let decoded = crate::win::clipboard::decode_image_wic(&png).unwrap();
            let doc = WinRtOcrBackend.recognize(&decoded, "auto").unwrap();
            assert!(doc.is_empty());
        }
    }

    #[test]
    fn test_list_installed_ocr_languages_runs_safely() {
        // 本机 Win11 应可安全查询系统 OCR 语言包列表而不崩溃。
        let langs = list_installed_ocr_languages();
        let _ = langs;
    }
}
