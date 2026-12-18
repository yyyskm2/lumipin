//! 双轨可插拔 OCR 抽象、结果模型与逻辑段落聚类算法（Block Clustering）。

pub mod custom_vision;
pub mod qrcode;
pub mod winrt_ocr;

use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;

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

/// 可插拔 OCR 引擎统一抽象。
pub trait OcrBackend: Send + Sync {
    /// 标识是否为纯本地离线引擎（贴图后台自动预 OCR 强制仅允许离线引擎以防隐私与费用泄漏）。
    fn is_local_offline(&self) -> bool;

    /// 引擎名称。
    fn name(&self) -> &'static str;

    /// 识别内存中的 BGRA32 图像。
    fn recognize(&self, image: &BgraImage, source_lang: &str) -> Result<OcrDocument, String>;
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
            if !(0.60..=1.65).contains(&height_ratio) {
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
    fn test_cluster_merges_multiline_paragraph_but_keeps_two_columns_separate() {
        let lines = vec![
            mk_line(20, 20, 260, 42, "Hello world from"),
            mk_line(20, 48, 220, 70, "LumiPin native OCR."),
            mk_line(400, 20, 620, 42, "Settings panel"),
            mk_line(20, 140, 260, 162, "Second paragraph"),
        ];
        let blocks = cluster_lines_to_blocks(&lines);
        assert_eq!(blocks.len(), 3, "应聚为左栏、右栏、下方段落共 3 块: {blocks:?}");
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
}
