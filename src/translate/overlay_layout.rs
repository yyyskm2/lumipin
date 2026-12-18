//! 原位覆盖翻译排版与渲染引擎（边缘背景采样融合、WCAG 对比度配色、自适应字号与防重叠扩框）。

use crate::coords::RectPx;
use crate::ocr::{OcrBlock, OcrSelectableGlyph};
use crate::win::clipboard::BgraImage;
use crate::win::gpu::rgba;
use crate::win::to_wide_null;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_WRAP,
};

/// 文本块背景擦除样式。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackgroundStyle {
    /// 纯色或极浅渐变底图：采样边缘主色无缝融合擦除。
    SolidSeamless { r: u8, g: u8, b: u8 },
    /// 复杂纹理/游戏/摄影底图：柔和半透明高对比圆角卡片。
    SoftCard { r: u8, g: u8, b: u8, alpha: f32 },
}

/// 单个原位译文块的最终布局结果。
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayBlockLayout {
    pub block_id: usize,
    pub orig_rect_px: RectPx,
    pub render_rect_px: RectPx,
    pub original_text: String,
    pub translated_text: String,
    pub background: BackgroundStyle,
    pub text_rgb: (u8, u8, u8),
    pub font_size_px: f32,
}

/// 采样文字块四周外扩 2–3px 边缘环形像素的中位数主色与标准差，判定无缝擦除或半透明卡片。
pub fn sample_block_background(image: &BgraImage, rect: RectPx) -> BackgroundStyle {
    let w = image.width as i32;
    let h = image.height as i32;
    if w <= 0 || h <= 0 || rect.is_empty() {
        return BackgroundStyle::SolidSeamless {
            r: 250,
            g: 252,
            b: 255,
        };
    }

    let mut rs = Vec::with_capacity(256);
    let mut gs = Vec::with_capacity(256);
    let mut bs = Vec::with_capacity(256);

    let mut push_px = |x: i32, y: i32| {
        if x >= 0 && x < w && y >= 0 && y < h {
            if let Some((r, g, b, _)) = image.get_rgba(x as u32, y as u32) {
                rs.push(r);
                gs.push(g);
                bs.push(b);
            }
        }
    };

    let pad = 2;
    let x0 = (rect.left - pad).max(0);
    let x1 = (rect.right + pad).min(w - 1);
    let y0 = (rect.top - pad).max(0);
    let y1 = (rect.bottom + pad).min(h - 1);
    let step_x = ((x1 - x0) / 48).max(1);
    let step_y = ((y1 - y0) / 32).max(1);

    let mut x = x0;
    while x <= x1 {
        push_px(x, y0);
        push_px(x, y1);
        x += step_x;
    }
    let mut y = y0;
    while y <= y1 {
        push_px(x0, y);
        push_px(x1, y);
        y += step_y;
    }

    if rs.is_empty() {
        return BackgroundStyle::SolidSeamless {
            r: 250,
            g: 252,
            b: 255,
        };
    }

    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    let mid = rs.len() / 2;
    let med_r = rs[mid];
    let med_g = gs[mid];
    let med_b = bs[mid];

    let mean_var: f32 = rs
        .iter()
        .zip(gs.iter())
        .zip(bs.iter())
        .map(|((&r, &g), &b)| {
            let dr = r as f32 - med_r as f32;
            let dg = g as f32 - med_g as f32;
            let db = b as f32 - med_b as f32;
            (dr * dr + dg * dg + db * db) / 3.0
        })
        .sum::<f32>()
        / rs.len() as f32;
    let std_dev = mean_var.sqrt();

    if std_dev <= 28.0 {
        BackgroundStyle::SolidSeamless {
            r: med_r,
            g: med_g,
            b: med_b,
        }
    } else {
        // 复杂纹理背景：根据边缘平均明暗匹配高可读性柔雾底块。
        let lum = relative_luminance(med_r, med_g, med_b);
        if lum >= 0.45 {
            BackgroundStyle::SoftCard {
                r: 250,
                g: 252,
                b: 255,
                alpha: 0.90,
            }
        } else {
            BackgroundStyle::SoftCard {
                r: 18,
                g: 22,
                b: 30,
                alpha: 0.86,
            }
        }
    }
}

fn relative_luminance(r: u8, g: u8, b: u8) -> f32 {
    (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
}

/// 依据背景色 WCAG 相对亮度选择高对比文字颜色（亮底深墨 `#0F172A`，暗底雪白 `#F8FAFC`）。
pub fn contrast_text_color(bg_r: u8, bg_g: u8, bg_b: u8) -> (u8, u8, u8) {
    if relative_luminance(bg_r, bg_g, bg_b) >= 0.48 {
        (15, 23, 42)
    } else {
        (248, 250, 252)
    }
}

/// 为整张图的 OCR 段落块与译文列表计算原位覆盖布局（自适应字号 + 安全防重叠扩框）。
pub fn layout_translation_overlay(
    image: &BgraImage,
    blocks: &[OcrBlock],
    translations: &[String],
) -> Vec<OverlayBlockLayout> {
    let img_w = image.width as i32;
    let img_h = image.height as i32;
    let mut out = Vec::with_capacity(blocks.len());

    for (i, blk) in blocks.iter().enumerate() {
        let translated = translations
            .get(i)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(blk.text.as_str())
            .to_string();

        let bg = sample_block_background(image, blk.rect_px);
        let (br, bg_g, bb) = match bg {
            BackgroundStyle::SolidSeamless { r, g, b } => (r, g, b),
            BackgroundStyle::SoftCard { r, g, b, .. } => (r, g, b),
        };
        let text_rgb = contrast_text_color(br, bg_g, bb);

        let orig_h = blk.rect_px.height().max(12) as f32;
        let est_line_count = blk.line_indices.len().max(1) as f32;
        let orig_line_h = (orig_h / est_line_count).clamp(11.0, 44.0);
        let max_font = (orig_line_h * 0.88).clamp(11.0, 36.0);
        let min_font = 10.5_f32;

        // 计算下方紧邻不重叠的安全底界。
        let mut safe_bottom = img_h - 2;
        for (j, other) in blocks.iter().enumerate() {
            if j == i {
                continue;
            }
            let h_overlap =
                other.rect_px.right > blk.rect_px.left && other.rect_px.left < blk.rect_px.right;
            if h_overlap && other.rect_px.top >= blk.rect_px.bottom {
                safe_bottom = safe_bottom.min(other.rect_px.top - 2);
            }
        }
        safe_bottom = safe_bottom.max(blk.rect_px.bottom);

        let box_w = (blk.rect_px.width().max(24) as f32 - 4.0).max(16.0);
        let visual_units: f32 = translated
            .chars()
            .map(|c| if c.is_ascii() { 0.56 } else { 1.02 })
            .sum::<f32>()
            .max(1.0);

        // 在 [min_font, max_font] 间二分搜寻恰好能塞入原框高度的最大字号。
        let mut chosen_font = min_font;
        let mut lo = min_font;
        let mut hi = max_font;
        for _ in 0..8 {
            let mid = (lo + hi) * 0.5;
            let chars_per_line = (box_w / mid).max(1.0);
            let needed_lines = (visual_units / chars_per_line).ceil().max(1.0);
            let needed_h = needed_lines * mid * 1.28 + 4.0;
            if needed_h <= orig_h + 2.0 {
                chosen_font = mid;
                lo = mid;
            } else {
                hi = mid;
            }
        }

        // 若即使按最小字号仍高于原框，则在安全防重叠空间内适度扩展底部高度。
        let chars_per_line = (box_w / chosen_font).max(1.0);
        let needed_lines = (visual_units / chars_per_line).ceil().max(1.0);
        let needed_h = (needed_lines * chosen_font * 1.30 + 6.0).ceil() as i32;
        let expanded_bottom = (blk.rect_px.top + needed_h)
            .max(blk.rect_px.bottom)
            .min(safe_bottom);

        let render_rect_px = RectPx::new(
            (blk.rect_px.left - 2).max(0),
            (blk.rect_px.top - 1).max(0),
            (blk.rect_px.right + 2).min(img_w),
            expanded_bottom.min(img_h),
        );

        out.push(OverlayBlockLayout {
            block_id: blk.id,
            orig_rect_px: blk.rect_px,
            render_rect_px,
            original_text: blk.text.clone(),
            translated_text: translated,
            background: bg,
            text_rgb,
            font_size_px: chosen_font,
        });
    }

    out
}

fn trans_char_visual_width(ch: char, font_size: f32) -> f32 {
    if ch.is_ascii_whitespace() {
        font_size * 0.32
    } else if ch.is_ascii() {
        font_size * 0.56
    } else {
        font_size * 1.02
    }
}

/// 为原位覆盖翻译布局构建精确的逐字符可选单元（与 DirectWrite 折行与垂直居中对齐），
/// 使翻译后的译图与提取文字一样支持鼠标自由划选任意单字、词组、跨行或跨块译文。
pub fn build_translation_selectable_glyphs(layouts: &[OverlayBlockLayout]) -> Vec<OcrSelectableGlyph> {
    let mut order: Vec<usize> = (0..layouts.len()).collect();
    order.sort_by_key(|&i| {
        let r = layouts[i].render_rect_px;
        (((r.top + r.bottom) / 2) / 14, r.left)
    });

    let mut glyphs = Vec::new();
    let mut global_line_idx = 0usize;

    for idx in order {
        let item = &layouts[idx];
        let text = item.translated_text.trim();
        if text.is_empty() || item.render_rect_px.is_empty() {
            continue;
        }
        let r = item.render_rect_px;
        let pad_x = 2.0_f32;
        let avail_w = ((r.width() as f32) - pad_x * 2.0).max(8.0);
        let avail_h = ((r.height() as f32) - 2.0).max(8.0);
        let fs = item.font_size_px.max(9.5);
        let line_h = (fs * 1.28).max(11.0);

        // 按字符宽度模拟 DirectWrite 折行，生成若干视觉行
        let mut wrapped_lines: Vec<Vec<(char, f32)>> = Vec::new();
        for raw_para in text.split('\n') {
            let mut cur_line: Vec<(char, f32)> = Vec::new();
            let mut cur_w = 0.0_f32;
            for ch in raw_para.chars() {
                let cw = trans_char_visual_width(ch, fs);
                if !cur_line.is_empty() && cur_w + cw > avail_w + 1.0 {
                    wrapped_lines.push(cur_line);
                    cur_line = Vec::new();
                    cur_w = 0.0;
                }
                cur_line.push((ch, cw));
                cur_w += cw;
            }
            if !cur_line.is_empty() {
                wrapped_lines.push(cur_line);
            }
        }
        if wrapped_lines.is_empty() {
            continue;
        }

        let total_text_h = wrapped_lines.len() as f32 * line_h;
        // 与 DWRITE_PARAGRAPH_ALIGNMENT_CENTER 对齐的起始垂直坐标
        let start_y = (r.top as f32 + 1.0 + ((avail_h - total_text_h) * 0.5).max(0.0))
            .max(r.top as f32);

        for (li, line_chars) in wrapped_lines.into_iter().enumerate() {
            let y0 = (start_y + li as f32 * line_h).round() as i32;
            let y1 = ((y0 as f32 + line_h).round() as i32)
                .min(r.bottom)
                .max(y0 + 1);
            let mut x_acc = r.left as f32 + pad_x;
            for (ch, cw) in line_chars {
                let x0 = x_acc.floor() as i32;
                let x1 = ((x_acc + cw).ceil() as i32).min(r.right).max(x0 + 1);
                x_acc += cw;
                glyphs.push(OcrSelectableGlyph {
                    rect_px: RectPx::new(x0, y0, x1, y1),
                    ch,
                    line_idx: global_line_idx,
                    space_after: false,
                });
            }
            global_line_idx += 1;
        }
    }

    glyphs
}

/// 使用 Direct2D + DirectWrite 将原位覆盖翻译布局高质量矢量渲染到画布（截屏、贴图与导出共用）。
pub fn draw_translation_overlay_d2d(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    layouts: &[OverlayBlockLayout],
    selected_block_indices: &[usize],
) {
    let family = to_wide_null("Microsoft YaHei UI");
    let locale = to_wide_null("zh-CN");
    unsafe {
        for (idx, item) in layouts.iter().enumerate() {
            let r = item.render_rect_px;
            let d2d_rc = D2D_RECT_F {
                left: r.left as f32,
                top: r.top as f32,
                right: r.right as f32,
                bottom: r.bottom as f32,
            };
            let rr = D2D1_ROUNDED_RECT {
                rect: d2d_rc,
                radiusX: 4.0,
                radiusY: 4.0,
            };

            match item.background {
                BackgroundStyle::SolidSeamless { r, g, b } => {
                    let c = rgba(r, g, b, 0.98);
                    if let Ok(brush) = dc.CreateSolidColorBrush(&c, None) {
                        dc.FillRoundedRectangle(&rr, &brush);
                    }
                }
                BackgroundStyle::SoftCard { r, g, b, alpha } => {
                    let c = rgba(r, g, b, alpha);
                    let border = rgba(37, 99, 235, 0.22);
                    if let Ok(brush) = dc.CreateSolidColorBrush(&c, None) {
                        dc.FillRoundedRectangle(&rr, &brush);
                    }
                    if let Ok(bd) = dc.CreateSolidColorBrush(&border, None) {
                        dc.DrawRoundedRectangle(&rr, &bd, 0.8, None);
                    }
                }
            }

            if selected_block_indices.contains(&idx) {
                let hi = rgba(37, 99, 235, 0.22);
                let bd = rgba(37, 99, 235, 0.85);
                if let Ok(b) = dc.CreateSolidColorBrush(&hi, None) {
                    dc.FillRoundedRectangle(&rr, &b);
                }
                if let Ok(b) = dc.CreateSolidColorBrush(&bd, None) {
                    dc.DrawRoundedRectangle(&rr, &b, 1.2, None);
                }
            }

            let avail_w = (d2d_rc.right - d2d_rc.left - 4.0).max(8.0);
            let avail_h = (d2d_rc.bottom - d2d_rc.top - 2.0).max(8.0);
            let wide: Vec<u16> = item.translated_text.encode_utf16().collect();

            // 通过 DirectWrite 实测微调字号，确保真实汉字排版高度完全落入底块内。
            let mut font_sz = item.font_size_px;
            let mut chosen_layout = None;
            for _ in 0..4 {
                if let Ok(fmt) = dwrite.CreateTextFormat(
                    PCWSTR(family.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT_MEDIUM,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font_sz.max(9.5),
                    PCWSTR(locale.as_ptr()),
                ) {
                    let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                    let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                    let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    if let Ok(layout) = dwrite.CreateTextLayout(&wide, &fmt, avail_w, avail_h) {
                        let mut metrics = DWRITE_TEXT_METRICS::default();
                        let fits = layout
                            .GetMetrics(&mut metrics)
                            .is_ok_and(|()| metrics.height <= avail_h + 1.5);
                        chosen_layout = Some(layout);
                        if fits || font_sz <= 10.0 {
                            break;
                        }
                        font_sz = (font_sz * 0.86).max(9.5);
                    }
                }
            }

            if let Some(layout) = chosen_layout {
                let tc = rgba(item.text_rgb.0, item.text_rgb.1, item.text_rgb.2, 1.0);
                if let Ok(tb) = dc.CreateSolidColorBrush(&tc, None) {
                    dc.DrawTextLayout(
                        D2D_POINT_2F {
                            x: d2d_rc.left + 2.0,
                            y: d2d_rc.top + 1.0,
                        },
                        &layout,
                        &tb,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sample_background_distinguishes_solid_ui_vs_noisy_photo() {
        let solid = BgraImage::new_solid(200, 100, 248, 250, 252, 255);
        let bg = sample_block_background(&solid, RectPx::new(30, 30, 150, 60));
        assert_eq!(
            bg,
            BackgroundStyle::SolidSeamless {
                r: 248,
                g: 250,
                b: 252
            }
        );
        assert_eq!(contrast_text_color(248, 250, 252), (15, 23, 42));
        assert_eq!(contrast_text_color(18, 24, 38), (248, 250, 252));

        let mut noisy = BgraImage::new_solid(200, 100, 0, 0, 0, 255);
        for y in 0..100u32 {
            for x in 0..200u32 {
                let idx = ((y * 200 + x) * 4) as usize;
                let v = if (x + y) % 2 == 0 { 15 } else { 240 };
                noisy.pixels[idx] = v;
                noisy.pixels[idx + 1] = v;
                noisy.pixels[idx + 2] = v;
            }
        }
        let bg2 = sample_block_background(&noisy, RectPx::new(30, 30, 150, 60));
        assert!(matches!(bg2, BackgroundStyle::SoftCard { .. }));
    }

    #[test]
    fn test_layout_expands_safely_without_overlapping_lower_block() {
        let img = BgraImage::new_solid(400, 200, 255, 255, 255, 255);
        let blocks = vec![
            OcrBlock {
                id: 0,
                rect_px: RectPx::new(20, 20, 160, 42),
                text: "Short".to_string(),
                line_indices: vec![0],
            },
            OcrBlock {
                id: 1,
                rect_px: RectPx::new(20, 70, 160, 92),
                text: "Below".to_string(),
                line_indices: vec![1],
            },
        ];
        let trans = vec![
            "这是一段明显比英文原框长很多的详细中文翻译说明文本".to_string(),
            "下方块".to_string(),
        ];
        let layouts = layout_translation_overlay(&img, &blocks, &trans);
        assert_eq!(layouts.len(), 2);
        assert!(layouts[0].font_size_px >= 10.5);
        assert!(
            layouts[0].render_rect_px.bottom <= layouts[1].orig_rect_px.top - 2,
            "上方扩框绝不能遮挡下方紧邻语块: top={:?}, bottom={:?}",
            layouts[0].render_rect_px,
            layouts[1].orig_rect_px
        );
    }

    #[test]
    fn test_translation_glyph_drag_selection_partial_and_cross_block() {
        use crate::coords::PointPx;
        use crate::ocr::{extract_selected_text, hit_test_glyph, selected_line_rects};

        let img = BgraImage::new_solid(400, 160, 255, 255, 255, 255);
        let blocks = vec![
            OcrBlock {
                id: 0,
                rect_px: RectPx::new(20, 20, 220, 48),
                text: "Hello world".to_string(),
                line_indices: vec![0],
            },
            OcrBlock {
                id: 1,
                rect_px: RectPx::new(20, 72, 220, 100),
                text: "Settings".to_string(),
                line_indices: vec![1],
            },
        ];
        let trans = vec!["你好世界工具".to_string(), "系统设置面板".to_string()];
        let layouts = layout_translation_overlay(&img, &blocks, &trans);
        let glyphs = build_translation_selectable_glyphs(&layouts);
        assert_eq!(glyphs.len(), 12);

        // 块内精准划选中间两个字“世界”
        let p_shi = PointPx::new(
            (glyphs[2].rect_px.left + glyphs[2].rect_px.right) / 2,
            (glyphs[2].rect_px.top + glyphs[2].rect_px.bottom) / 2,
        );
        let p_jie = PointPx::new(
            (glyphs[3].rect_px.left + glyphs[3].rect_px.right) / 2,
            (glyphs[3].rect_px.top + glyphs[3].rect_px.bottom) / 2,
        );
        let i0 = hit_test_glyph(&glyphs, p_shi).unwrap();
        let i1 = hit_test_glyph(&glyphs, p_jie).unwrap();
        assert_eq!(extract_selected_text(&glyphs, i0, i1), "世界");

        // 跨块划选（从块 1“工具”拖到块 2“系统”）
        let cross = extract_selected_text(&glyphs, 4, 7);
        assert_eq!(cross, "工具\n系统");
        assert_eq!(selected_line_rects(&glyphs, 4, 7).len(), 2);
    }
}
