//! 双轨可插拔 OCR 抽象、结果模型与逻辑段落聚类算法（Block Clustering）。

pub mod custom_vision;
pub mod qrcode;
pub mod rapid_ocr;
pub mod winrt_ocr;

use crate::config::{AppConfig, CustomApiConfig, OcrEngineKind, TranslateEngineKind};
use crate::coords::{PointPx, RectPx};
use crate::translate::http::HttpTransport;
use crate::win::clipboard::BgraImage;
use std::sync::Arc;

/// 单个识别词/字符包围盒（基于当前识别图像左上角物理像素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrWord {
    pub rect_px: RectPx,
    pub text: String,
}

/// 单行 OCR 识别结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLine {
    pub rect_px: RectPx,
    pub text: String,
    pub words: Vec<OcrWord>,
}

/// 聚类后的自然语义段落块（用于原位翻译保持语序连贯）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrBlock {
    pub id: usize,
    pub rect_px: RectPx,
    pub text: String,
    pub line_indices: Vec<usize>,
}

/// 单张图像的完整 OCR 文档。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OcrDocument {
    pub blocks: Vec<OcrBlock>,
    pub lines: Vec<OcrLine>,
    pub detected_language: Option<String>,
}

impl OcrDocument {
    pub fn full_text(&self) -> String {
        self.blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.lines.is_empty()
    }
}

/// 供自由划词（逐字/逐词拖选）使用的精细字符定位单元。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrSelectableGlyph {
    pub rect_px: RectPx,
    pub ch: char,
    pub line_idx: usize,
    pub space_after: bool,
}

fn glyph_visual_weight(ch: char) -> f32 {
    if is_cjk_char(ch) {
        1.0
    } else if ch.is_ascii_whitespace() {
        0.35
    } else if ch.is_ascii() {
        0.58
    } else {
        0.9
    }
}

/// 将 `OcrDocument` 的每一行及每个词拆分为精确阅读顺序的逐字符可选单元，支撑类似浏览器的任意范围自由划选。
pub fn build_selectable_glyphs(doc: &OcrDocument) -> Vec<OcrSelectableGlyph> {
    let mut line_order: Vec<usize> = (0..doc.lines.len()).collect();
    line_order.sort_by_key(|&i| {
        let r = doc.lines[i].rect_px;
        // 按行垂直中线量化分行，再从左到右排列
        let row_bucket = ((r.top + r.bottom) / 2) / 10;
        (row_bucket, r.left)
    });

    let mut glyphs = Vec::new();
    for (visual_line_idx, raw_idx) in line_order.into_iter().enumerate() {
        let line = &doc.lines[raw_idx];
        let mut words: Vec<&OcrWord> = if line.words.is_empty() {
            Vec::new()
        } else {
            line.words.iter().collect()
        };
        words.sort_by_key(|w| w.rect_px.left);

        if words.is_empty() {
            let trimmed = line.text.trim();
            if !trimmed.is_empty() {
                push_word_glyphs(&mut glyphs, trimmed, line.rect_px, visual_line_idx, false);
            }
            continue;
        }

        for (wi, word) in words.iter().enumerate() {
            let text = word.text.trim();
            if text.is_empty() {
                continue;
            }
            let next_word = words.get(wi + 1).map(|w| w.text.trim()).unwrap_or("");
            let need_space = if next_word.is_empty() {
                false
            } else {
                let last_c = text.chars().last().unwrap_or(' ');
                let next_c = next_word.chars().next().unwrap_or(' ');
                !(is_cjk_char(last_c) && is_cjk_char(next_c))
            };
            push_word_glyphs(&mut glyphs, text, word.rect_px, visual_line_idx, need_space);
        }
    }
    glyphs
}

fn push_word_glyphs(
    out: &mut Vec<OcrSelectableGlyph>,
    text: &str,
    rect: RectPx,
    line_idx: usize,
    space_after_word: bool,
) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || rect.is_empty() {
        return;
    }
    let total_w: f32 = chars
        .iter()
        .map(|&c| glyph_visual_weight(c))
        .sum::<f32>()
        .max(0.01);
    let span_x = rect.width() as f32;
    let mut acc = 0.0_f32;
    for (i, &ch) in chars.iter().enumerate() {
        let w = glyph_visual_weight(ch);
        let x0 = rect.left + ((acc / total_w) * span_x).floor() as i32;
        acc += w;
        let x1 = if i + 1 == chars.len() {
            rect.right
        } else {
            (rect.left + ((acc / total_w) * span_x).ceil() as i32).max(x0 + 1)
        };
        out.push(OcrSelectableGlyph {
            rect_px: RectPx::new(x0, rect.top, x1.max(x0 + 1), rect.bottom),
            ch,
            line_idx,
            space_after: space_after_word && i + 1 == chars.len(),
        });
    }
}

/// 仅在字符包围盒轻柔容差（±`pad_px`）内或同行相邻字符词缝内直接命中，供贴图悬停光标与“不抢空白处拖窗”的起手判定。
pub fn hit_test_glyph_direct(
    glyphs: &[OcrSelectableGlyph],
    pt: PointPx,
    pad_px: i32,
) -> Option<usize> {
    if glyphs.is_empty() {
        return None;
    }
    let pad = pad_px.max(0);
    for (i, g) in glyphs.iter().enumerate() {
        if pt.x >= g.rect_px.left - pad
            && pt.x <= g.rect_px.right + pad
            && pt.y >= g.rect_px.top - pad
            && pt.y <= g.rect_px.bottom + pad
        {
            return Some(i);
        }
    }
    // 兼容英文词间小空隙（同一视觉行相邻两字之间 ±pad 垂直范围内）
    for pair in glyphs.windows(2).enumerate() {
        let (i, win) = pair;
        let (a, b) = (&win[0], &win[1]);
        if a.line_idx == b.line_idx && b.rect_px.left > a.rect_px.right {
            let gap = b.rect_px.left - a.rect_px.right;
            let top = a.rect_px.top.min(b.rect_px.top) - pad;
            let bot = a.rect_px.bottom.max(b.rect_px.bottom) + pad;
            if gap <= 24
                && pt.y >= top
                && pt.y <= bot
                && pt.x >= a.rect_px.right
                && pt.x <= b.rect_px.left
            {
                let dist_a = pt.x - a.rect_px.right;
                let dist_b = b.rect_px.left - pt.x;
                return Some(if dist_a <= dist_b { i } else { i + 1 });
            }
        }
    }
    None
}

/// 命中光标下最贴合的字符索引（优先精确命中，其次同行就近吸附，再其次 ±18px 垂直容差就近吸附）。
pub fn hit_test_glyph(glyphs: &[OcrSelectableGlyph], pt: PointPx) -> Option<usize> {
    if glyphs.is_empty() {
        return None;
    }
    // 1. 精确命中（带 3px 轻柔扩展）
    for (i, g) in glyphs.iter().enumerate() {
        if pt.x >= g.rect_px.left - 3
            && pt.x <= g.rect_px.right + 3
            && pt.y >= g.rect_px.top - 3
            && pt.y <= g.rect_px.bottom + 3
        {
            return Some(i);
        }
    }
    // 2. 同行水平就近吸附（方便跨词缝、行首行尾丝滑拖选）
    let mut best_same_row: Option<(usize, i32)> = None;
    for (i, g) in glyphs.iter().enumerate() {
        if pt.y >= g.rect_px.top - 6 && pt.y <= g.rect_px.bottom + 6 {
            let cx = (g.rect_px.left + g.rect_px.right) / 2;
            let dx = (pt.x - cx).abs();
            if best_same_row.is_none_or(|(_, d)| dx < d) {
                best_same_row = Some((i, dx));
            }
        }
    }
    if let Some((idx, dx)) = best_same_row {
        if dx <= 160 {
            return Some(idx);
        }
    }
    // 3. 垂直行间空隙 ±22px 内最近字符吸附
    let mut best_near: Option<(usize, i64)> = None;
    for (i, g) in glyphs.iter().enumerate() {
        let cy = (g.rect_px.top + g.rect_px.bottom) / 2;
        let dy = (pt.y - cy).abs();
        if dy <= 24 {
            let cx = (g.rect_px.left + g.rect_px.right) / 2;
            let dx = (pt.x - cx).abs();
            let score = (dy as i64) * 6 + (dx as i64);
            if best_near.is_none_or(|(_, s)| score < s) {
                best_near = Some((i, score));
            }
        }
    }
    best_near.map(|(i, _)| i)
}

/// 按起止索引提取自由划选文本（自动处理反向拖选、英文词间空格与跨行换行）。
pub fn extract_selected_text(
    glyphs: &[OcrSelectableGlyph],
    start_idx: usize,
    end_idx: usize,
) -> String {
    if glyphs.is_empty() {
        return String::new();
    }
    let lo = start_idx.min(end_idx).min(glyphs.len() - 1);
    let hi = start_idx.max(end_idx).min(glyphs.len() - 1);
    let mut out = String::new();
    let mut prev_line: Option<usize> = None;
    for (offset, g) in glyphs[lo..=hi].iter().enumerate() {
        if let Some(pl) = prev_line {
            if pl != g.line_idx {
                if out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
            }
        }
        out.push(g.ch);
        if g.space_after && lo + offset < hi && glyphs[lo + offset + 1].line_idx == g.line_idx {
            out.push(' ');
        }
        prev_line = Some(g.line_idx);
    }
    out.trim_end().to_string()
}

/// 将选中字符范围按视觉行合并为连贯高亮矩形列表（渲染美观且减少 DrawCall）。
pub fn selected_line_rects(
    glyphs: &[OcrSelectableGlyph],
    start_idx: usize,
    end_idx: usize,
) -> Vec<RectPx> {
    if glyphs.is_empty() {
        return Vec::new();
    }
    let lo = start_idx.min(end_idx).min(glyphs.len() - 1);
    let hi = start_idx.max(end_idx).min(glyphs.len() - 1);
    let mut rects: Vec<RectPx> = Vec::new();
    let mut cur_line: Option<usize> = None;
    for g in &glyphs[lo..=hi] {
        if cur_line == Some(g.line_idx) {
            if let Some(last) = rects.last_mut() {
                last.left = last.left.min(g.rect_px.left);
                last.top = last.top.min(g.rect_px.top);
                last.right = last.right.max(g.rect_px.right);
                last.bottom = last.bottom.max(g.rect_px.bottom);
            }
        } else {
            rects.push(g.rect_px);
            cur_line = Some(g.line_idx);
        }
    }
    rects
}

/// 返回包含指定字符的整行 `(first_idx, last_idx)`（用于双击快捷选中整行）。
pub fn line_span_for_glyph(glyphs: &[OcrSelectableGlyph], idx: usize) -> Option<(usize, usize)> {
    let target_line = glyphs.get(idx)?.line_idx;
    let mut first = idx;
    while first > 0 && glyphs[first - 1].line_idx == target_line {
        first -= 1;
    }
    let mut last = idx;
    while last + 1 < glyphs.len() && glyphs[last + 1].line_idx == target_line {
        last += 1;
    }
    Some((first, last))
}

/// 可插拔 OCR 引擎统一抽象。
pub trait OcrBackend: Send + Sync {
    /// 标识是否为纯本地离线引擎（贴图后台自动预 OCR 强制仅允许离线引擎以防隐私与费用泄漏）。
    fn is_local_offline(&self) -> bool;

    /// 引擎名称。
    fn name(&self) -> &'static str;

    /// 识别内存中的 BGRA32 图像。
    fn recognize(&self, image: &BgraImage, source_lang: &str) -> Result<OcrDocument, String>;
}

/// 纯本地离线 OCR 统一入口（供贴图后台自动预 OCR 使用，绝不触碰云端 API）。
/// 当用户启用了 RapidOCR 且模型已就绪时优先使用 PP-OCRv5；否则自动回退 Windows.Media.Ocr。
pub fn recognize_local_offline(image: &BgraImage, cfg: &AppConfig) -> Result<OcrDocument, String> {
    if cfg.ocr_engine == OcrEngineKind::RapidOcr {
        let rapid =
            rapid_ocr::RapidOcrBackend::from_config(cfg.rapid_ocr_tier, cfg.rapid_ocr_accelerator);
        if rapid.is_local_offline() && rapid.is_ready() {
            if let Ok(doc) = rapid.recognize(image, &cfg.source_lang) {
                return Ok(doc);
            }
        }
    }
    let winrt = winrt_ocr::WinRtOcrBackend;
    winrt.recognize(image, &cfg.source_lang)
}

/// 解析可用于 RapidOCR 盲区自动视觉补识的 OpenAI 兼容端点：
/// 优先使用已填完整的 `vision_ocr_api`，否则在启用 OpenAI 兼容翻译时自动复用 `translate_api`。
fn resolve_vision_fallback_api(cfg: &AppConfig) -> Option<CustomApiConfig> {
    let is_complete = |api: &CustomApiConfig| {
        !api.base_url.trim().is_empty()
            && !api.model.trim().is_empty()
            && !api.api_key.trim().is_empty()
    };
    if is_complete(&cfg.vision_ocr_api) {
        return Some(cfg.vision_ocr_api.clone());
    }
    if cfg.translate_engine == TranslateEngineKind::OpenAiCompat && is_complete(&cfg.translate_api) {
        return Some(cfg.translate_api.clone());
    }
    None
}

fn apply_vision_fallback_texts(
    image: &BgraImage,
    mut lines: Vec<OcrLine>,
    weak_boxes: &[(Option<usize>, RectPx)],
    texts: &[String],
) -> Vec<OcrLine> {
    for (&(opt_idx, rect), raw) in weak_boxes.iter().zip(texts.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut line = OcrLine {
            rect_px: rect,
            text: trimmed.to_string(),
            words: vec![OcrWord {
                rect_px: rect,
                text: trimmed.to_string(),
            }],
        };
        rapid_ocr::trim_line_padding(image, &mut line);
        if let Some(idx) = opt_idx {
            if let Some(slot) = lines.get_mut(idx) {
                *slot = line;
                continue;
            }
        }
        lines.push(line);
    }
    lines.sort_by(|a, b| {
        let min_h = a.rect_px.height().min(b.rect_px.height()).max(8);
        if (a.rect_px.top - b.rect_px.top).abs() <= min_h / 2 {
            a.rect_px.left.cmp(&b.rect_px.left)
        } else {
            a.rect_px.top.cmp(&b.rect_px.top)
        }
    });
    lines
}

/// 按用户配置执行 OCR（截屏 OCR、贴图手动 OCR/翻译、长截图分段 OCR 共用）。
/// 若选择 RapidOCR 但模型尚未下载或推理异常，自动平滑回退到 Windows.Media.Ocr；
/// 若 DBNet 检出大量本地字典不认识的文字（如阿拉伯语/韩语/俄语/泰语等）且已配置 AI API，
/// 则自动仅对未识别/低置信度框走视觉大模型补识，兼顾像素级原位坐标与全球全语种覆盖。
pub fn recognize_with_config<T: HttpTransport>(
    image: &BgraImage,
    source_lang: &str,
    cfg: &AppConfig,
    transport: Arc<T>,
) -> Result<OcrDocument, String> {
    match cfg.ocr_engine {
        OcrEngineKind::WinRt => winrt_ocr::WinRtOcrBackend.recognize(image, source_lang),
        OcrEngineKind::RapidOcr => {
            let rapid = rapid_ocr::RapidOcrBackend::from_config(
                cfg.rapid_ocr_tier,
                cfg.rapid_ocr_accelerator,
            );
            if rapid.is_ready() {
                match rapid.recognize_detailed(image) {
                    Ok(scan) => {
                        let mut lines = scan.lines;
                        if !scan.weak_boxes.is_empty() && !transport.is_cancelled() {
                            if let Some(api) = resolve_vision_fallback_api(cfg) {
                                let rects: Vec<RectPx> =
                                    scan.weak_boxes.iter().map(|(_, r)| *r).collect();
                                if let Ok(texts) = custom_vision::recognize_boxes_with_vision(
                                    image,
                                    &rects,
                                    &api,
                                    Arc::clone(&transport),
                                ) {
                                    lines = apply_vision_fallback_texts(
                                        image,
                                        lines,
                                        &scan.weak_boxes,
                                        &texts,
                                    );
                                }
                            }
                        }
                        let blocks = cluster_lines_to_blocks(&lines);
                        Ok(OcrDocument {
                            blocks,
                            lines,
                            detected_language: None,
                        })
                    }
                    Err(_) => winrt_ocr::WinRtOcrBackend.recognize(image, source_lang),
                }
            } else {
                winrt_ocr::WinRtOcrBackend.recognize(image, source_lang)
            }
        }
        kind => {
            custom_vision::CustomVisionOcrBackend::new(kind, cfg.vision_ocr_api.clone(), transport)
                .recognize(image, source_lang)
        }
    }
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xAC00..=0xD7AF
    )
}

fn join_two_lines(prev: &mut String, next: &str) {
    let next_trimmed = next.trim();
    if next_trimmed.is_empty() {
        return;
    }
    if prev.is_empty() {
        prev.push_str(next_trimmed);
        return;
    }
    let last_c = prev.chars().last().unwrap_or(' ');
    let first_c = next_trimmed.chars().next().unwrap_or(' ');
    if is_cjk_char(last_c) && is_cjk_char(first_c) {
        prev.push_str(next_trimmed);
    } else if last_c == '-' && first_c.is_ascii_alphabetic() {
        // 处理英文断行连字符
        prev.pop();
        prev.push_str(next_trimmed);
    } else {
        prev.push(' ');
        prev.push_str(next_trimmed);
    }
}

/// 将零散 OCR 单行按行距、水平重叠度与字高相似度聚类为自然段落块（严防左右分栏误合并）。
pub fn cluster_lines_to_blocks(lines: &[OcrLine]) -> Vec<OcrBlock> {
    if lines.is_empty() {
        return Vec::new();
    }
    // 按 (top, left) 排序建立稳定的阅读顺序。
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|&i| (lines[i].rect_px.top, lines[i].rect_px.left));

    let mut blocks: Vec<OcrBlock> = Vec::new();
    let mut block_last_line_rect: Vec<RectPx> = Vec::new();
    let mut block_avg_h: Vec<f32> = Vec::new();

    for idx in order {
        let line = &lines[idx];
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lr = line.rect_px;
        let lh = lr.height().max(8) as f32;

        // 寻找最适合挂载的已有段落块（匹配底部紧邻且水平同栏）。
        let mut best_block: Option<usize> = None;
        let mut best_gap = f32::MAX;

        for (bi, blk) in blocks.iter().enumerate() {
            let last_r = block_last_line_rect[bi];
            let avg_h = block_avg_h[bi];
            let height_ratio = lh / avg_h.max(1.0);
            if !(0.74..=1.35).contains(&height_ratio) {
                continue;
            }
            // 垂直行距必须在紧邻范围内（不可同行并排跨栏，也不可隔太远）。
            let v_gap = (lr.top - last_r.bottom) as f32;
            let same_row = (lr.top - last_r.top).abs() as f32 <= avg_h * 0.45;
            if same_row || v_gap < -avg_h * 0.35 || v_gap > avg_h * 0.85 {
                continue;
            }
            // 水平投影必须存在实质重叠或左对齐在容差内（严格防止两栏表格被合并）。
            let overlap = (lr.right.min(blk.rect_px.right) - lr.left.max(blk.rect_px.left)) as f32;
            let min_w = (lr.width().min(blk.rect_px.width())).max(1) as f32;
            let left_aligned = (lr.left - blk.rect_px.left).abs() as f32 <= avg_h * 1.8;
            if overlap <= 0.0 || (!left_aligned && overlap / min_w < 0.35) {
                continue;
            }
            // 列表、独立按钮、标题与正文应分别排版。避免跨列宽标题吞掉下方两栏。
            let ratio = min_w / lr.width().max(blk.rect_px.width()).max(1) as f32;
            if (!left_aligned && ratio < 0.66)
                || (ratio < 0.58 && last_r.width() < lr.width())
                || trimmed.starts_with(['•', '●', '▪', '◆'])
                || trimmed.starts_with("- ")
                || ((last_r.width() as f32) < avg_h * 6.0
                    && (lr.width() as f32) < avg_h * 6.0
                    && v_gap > avg_h * 0.32)
            {
                continue;
            }
            if v_gap < best_gap {
                best_gap = v_gap;
                best_block = Some(bi);
            }
        }

        if let Some(bi) = best_block {
            let blk = &mut blocks[bi];
            join_two_lines(&mut blk.text, trimmed);
            blk.rect_px = RectPx::new(
                blk.rect_px.left.min(lr.left),
                blk.rect_px.top.min(lr.top),
                blk.rect_px.right.max(lr.right),
                blk.rect_px.bottom.max(lr.bottom),
            );
            blk.line_indices.push(idx);
            let n = blk.line_indices.len() as f32;
            block_avg_h[bi] = (block_avg_h[bi] * (n - 1.0) + lh) / n;
            block_last_line_rect[bi] = lr;
        } else {
            let id = blocks.len();
            blocks.push(OcrBlock {
                id,
                rect_px: lr,
                text: trimmed.to_string(),
                line_indices: vec![idx],
            });
            block_last_line_rect.push(lr);
            block_avg_h.push(lh);
        }
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_line(l: i32, t: i32, r: i32, b: i32, text: &str) -> OcrLine {
        OcrLine {
            rect_px: RectPx::new(l, t, r, b),
            text: text.to_string(),
            words: vec![OcrWord {
                rect_px: RectPx::new(l, t, r, b),
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn headings_and_list_items_stay_separate() {
        let lines = [
            mk_line(0, 0, 240, 30, "Title"),
            mk_line(0, 32, 240, 50, "Text"),
            mk_line(0, 53, 240, 71, "• A"),
            mk_line(0, 74, 240, 92, "• B"),
        ];
        assert_eq!(cluster_lines_to_blocks(&lines).len(), 4);
    }
    #[test]
    fn test_cluster_merges_multiline_paragraph_but_keeps_two_columns_separate() {
        let lines = vec![
            mk_line(20, 20, 260, 42, "Hello world from"),
            mk_line(20, 48, 220, 70, "LumiPin native OCR."),
            mk_line(400, 20, 620, 42, "Settings panel"),
            mk_line(20, 140, 260, 162, "Second paragraph"),
        ];
        let blocks = cluster_lines_to_blocks(&lines);
        assert_eq!(
            blocks.len(),
            3,
            "应聚为左栏、右栏、下方段落共 3 块: {blocks:?}"
        );
        assert_eq!(blocks[0].text, "Hello world from LumiPin native OCR.");
        assert_eq!(blocks[0].rect_px, RectPx::new(20, 20, 260, 70));
        assert_eq!(blocks[1].text, "Settings panel");
        assert_eq!(blocks[2].text, "Second paragraph");
    }

    #[test]
    fn test_cluster_cjk_lines_join_without_spurious_spaces() {
        let lines = vec![
            mk_line(10, 10, 200, 32, "这是一段被折行的"),
            mk_line(10, 38, 180, 60, "中文测试文字。"),
        ];
        let blocks = cluster_lines_to_blocks(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "这是一段被折行的中文测试文字。");
    }

    #[test]
    fn test_ocr_glyph_drag_selection_partial_and_multiline() {
        let doc = OcrDocument {
            lines: vec![
                OcrLine {
                    rect_px: RectPx::new(10, 10, 210, 34),
                    text: "你好世界 Hello".to_string(),
                    words: vec![
                        OcrWord {
                            rect_px: RectPx::new(10, 10, 90, 34),
                            text: "你好世界".to_string(),
                        },
                        OcrWord {
                            rect_px: RectPx::new(100, 10, 175, 34),
                            text: "Hello".to_string(),
                        },
                    ],
                },
                OcrLine {
                    rect_px: RectPx::new(10, 44, 130, 68),
                    text: "测试文本".to_string(),
                    words: vec![OcrWord {
                        rect_px: RectPx::new(10, 44, 130, 68),
                        text: "测试文本".to_string(),
                    }],
                },
            ],
            blocks: Vec::new(),
            detected_language: None,
        };
        let glyphs = build_selectable_glyphs(&doc);
        // 第 1 行内仅选中间两个字“世界”
        let i_shi = hit_test_glyph(&glyphs, crate::coords::PointPx::new(58, 22)).unwrap();
        let i_jie = hit_test_glyph(&glyphs, crate::coords::PointPx::new(78, 22)).unwrap();
        assert_eq!(extract_selected_text(&glyphs, i_shi, i_jie), "世界");
        // 跨行拖选：从“Hello”的 'H' 到第二行“测试”的 '试'
        let i_h = hit_test_glyph(&glyphs, crate::coords::PointPx::new(105, 22)).unwrap();
        let i_test2 = hit_test_glyph(&glyphs, crate::coords::PointPx::new(50, 56)).unwrap();
        assert_eq!(extract_selected_text(&glyphs, i_h, i_test2), "Hello\n测试");
        // 反向拖选也应一致，且高亮矩形按行合并为 2 条
        assert_eq!(extract_selected_text(&glyphs, i_test2, i_h), "Hello\n测试");
        let rects = selected_line_rects(&glyphs, i_h, i_test2);
        assert_eq!(rects.len(), 2);
    }

    #[test]
    fn resolve_vision_fallback_reuses_openai_translate_api_only_when_enabled() {
        let mut cfg = AppConfig::default();
        cfg.vision_ocr_api.api_key.clear();
        cfg.translate_engine = TranslateEngineKind::FreeMulti;
        cfg.translate_api.base_url = "http://127.0.0.1:3065/v1".into();
        cfg.translate_api.model = "hy4.1-flash".into();
        cfg.translate_api.api_key = "sk-test".into();
        assert!(resolve_vision_fallback_api(&cfg).is_none());

        cfg.translate_engine = TranslateEngineKind::OpenAiCompat;
        let resolved = resolve_vision_fallback_api(&cfg).unwrap();
        assert_eq!(resolved.model, "hy4.1-flash");

        cfg.vision_ocr_api.base_url = "https://vision.example.com/v1".into();
        cfg.vision_ocr_api.model = "vision-pro".into();
        cfg.vision_ocr_api.api_key = "sk-vision".into();
        let preferred = resolve_vision_fallback_api(&cfg).unwrap();
        assert_eq!(preferred.model, "vision-pro");
    }

    #[test]
    fn apply_vision_fallback_replaces_weak_and_inserts_missed_lines() {
        let img = BgraImage {
            width: 300,
            height: 120,
            pixels: vec![255u8; 300 * 120 * 4],
        };
        let initial = vec![
            OcrLine {
                rect_px: RectPx::new(10, 10, 120, 32),
                text: "Account Settings".into(),
                words: vec![],
            },
            OcrLine {
                rect_px: RectPx::new(150, 50, 280, 72),
                text: "???".into(),
                words: vec![],
            },
        ];
        let weak = vec![
            (Some(1), RectPx::new(150, 50, 280, 72)),
            (None, RectPx::new(180, 10, 290, 32)),
            (None, RectPx::new(10, 90, 60, 108)),
        ];
        let texts = vec![
            "الاسم الكامل".to_string(),
            "إعدادات الحساب".to_string(),
            String::new(),
        ];
        let merged = apply_vision_fallback_texts(&img, initial, &weak, &texts);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].text, "Account Settings");
        assert_eq!(merged[1].text, "إعدادات الحساب");
        assert_eq!(merged[2].text, "الاسم الكامل");
    }
}
