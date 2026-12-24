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
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_LINE_METRICS,
    DWRITE_LINE_SPACING_METHOD_UNIFORM, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_WRAP,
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
    use windows::Win32::Graphics::DirectWrite::{DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED};
    let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }.ok();

    // 先估算字号，再用相近单行的中位数消除 OCR 上下边界抖动。标题与正文分组处理。
    let sizes: Vec<_> = blocks
        .iter()
        .map(|blk| {
            let lines = blk.line_indices.len().max(1) as f32;
            let height = blk.rect_px.height() as f32;
            let descent = if lines == 1.
                && blk.text.is_ascii()
                && blk.text.contains(['g', 'j', 'p', 'q', 'y'])
            {
                0.81
            } else {
                1.
            };
            (height * descent / (1.36 * lines - 0.43)).clamp(10.5, 64.)
        })
        .collect();
    let mut peers = Vec::with_capacity(blocks.len());
    for (i, blk) in blocks.iter().enumerate() {
        let translated = translations
            .get(i)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(blk.text.as_str())
            .to_string();

        let r = blk.rect_px.intersect(RectPx::new(0, 0, img_w, img_h));
        if r.is_empty() {
            continue;
        }
        let bg = sample_block_background(image, r);
        let (br, bg_g, bb) = match bg {
            BackgroundStyle::SolidSeamless { r, g, b } => (r, g, b),
            BackgroundStyle::SoftCard { r, g, b, .. } => (r, g, b),
        };
        let text_rgb = contrast_text_color(br, bg_g, bb);

        // OCR 框包围字形，首尾没有完整行距。以行数还原行高，避免单行正文被二次缩小。
        let lines = blk.line_indices.len().max(1) as f32;
        let mut em = sizes[i];
        {
            peers.clear();
            for (other, &size) in blocks.iter().zip(&sizes) {
                if (other.line_indices.len() <= 1) == (lines == 1.)
                    && size.max(em) <= size.min(em) * 1.12
                {
                    peers.push(size);
                }
            }
            let mid = peers.len() / 2;
            let even = peers.len() % 2 == 0;
            let (lower, upper, _) = peers.select_nth_unstable_by(mid, f32::total_cmp);
            em = if even {
                (*upper + lower.iter().copied().fold(0., f32::max)) * 0.5
            } else {
                *upper
            };
        }
        let pad = (em * 0.24).ceil() as i32;
        let mut top = (r.top - pad).max(0);
        let mut bottom = (r.bottom + pad).min(img_h);
        let mut limit_bottom = (bottom + (em * 1.35) as i32).min(img_h);
        let mut left = (r.left - 2).max(0);
        let mut right = (r.right + 4).min(img_w);
        // 短标题可借用右侧同色留白，遇到图标、栏线或异色立即停止。
        if translated != blk.text
            && translated.chars().count() as f32 * em > r.width() as f32
            && matches!(bg, BackgroundStyle::SolidSeamless { .. })
        {
            let limit = (right + (em * if lines > 1. { 1.0 } else { 3.0 }) as i32).min(img_w);
            while right < limit
                && (top..bottom).all(|y| {
                    image
                        .get_rgba(right as u32, y as u32)
                        .is_some_and(|(a, b, c, _)| {
                            a.abs_diff(br).max(b.abs_diff(bg_g)).max(c.abs_diff(bb)) <= 12
                        })
                })
            {
                right += 1;
            }
        }
        for (j, other) in blocks.iter().enumerate() {
            if i == j {
                continue;
            }
            let o = other.rect_px;
            if o.bottom <= r.top && o.left < right && o.right > left {
                top = top.max(o.bottom + (r.top - o.bottom + 1) / 2);
            } else if o.top >= r.bottom && o.left < right && o.right > left {
                bottom = bottom.min(r.bottom + (o.top - r.bottom) / 2);
                // 上下段共享同一条安全边界，避免大标题的上边距遮盖正文。
                limit_bottom = limit_bottom.min(o.top - ((o.top - r.bottom + 1) / 2).min(16));
            } else if o.left >= r.right {
                right = right.min(o.left - ((o.left - r.right + 1) / 2).min((em * 0.9) as i32));
            } else if o.right <= r.left {
                left = left.max(o.right + (r.left - o.right) / 2);
            }
        }
        // 已排好的段落可能借用了空白。只允许新段落使用剩余空间。
        for prev in &out {
            let prev: &OverlayBlockLayout = prev;
            let p = prev.render_rect_px;
            if p.right <= r.left {
                left = left.max(p.right);
            } else if p.left >= r.right {
                right = right.min(p.left);
            } else if p.bottom <= r.top {
                top = top.max(p.bottom);
            } else if p.top >= r.bottom {
                bottom = bottom.min(p.top);
                limit_bottom = limit_bottom.min(p.top);
            }
        }
        let render_rect_px = RectPx::new(left, top, right, bottom);

        let mut item = OverlayBlockLayout {
            block_id: blk.id,
            orig_rect_px: r,
            render_rect_px,
            original_text: blk.text.clone(),
            translated_text: translated,
            background: bg,
            text_rgb,
            font_size_px: em,
        };
        if let Some(ref factory) = factory {
            if item.original_text != item.translated_text && !fits_box(factory, &item) {
                // 只有实际放不下时才借用下方纯色空行，不能覆盖分隔线或下一段。
                if matches!(bg, BackgroundStyle::SolidSeamless { .. }) {
                    while bottom < limit_bottom
                        && (left..right).all(|x| {
                            image
                                .get_rgba(x as u32, bottom as u32)
                                .is_some_and(|(a, b, c, _)| {
                                    a.abs_diff(br).max(b.abs_diff(bg_g)).max(c.abs_diff(bb)) <= 12
                                })
                        })
                    {
                        bottom += 1;
                    }
                    // 只占用刚好够排版的高度，避免较短译文在大色块中向下漂移。
                    let mut lo = item.render_rect_px.bottom;
                    while lo < bottom {
                        let mid = (lo + bottom) / 2;
                        item.render_rect_px.bottom = mid;
                        if fits_box(factory, &item) {
                            bottom = mid;
                        } else {
                            lo = mid + 1;
                        }
                    }
                    item.render_rect_px.bottom = bottom;
                }
                fit_font(factory, &mut item);
            }
        }
        out.push(item);
    }

    out
}

fn fits_box(factory: &IDWriteFactory, item: &OverlayBlockLayout) -> bool {
    let Some(layout) = fitted_layout(factory, item) else {
        return false;
    };
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut m) }.is_ok()
        && m.height <= m.layoutHeight + 0.1
        && m.width <= m.layoutWidth + 0.1
}

// 后台测量，绘制、导出和命中测试复用相同的最终字号。
fn fit_font(factory: &IDWriteFactory, item: &mut OverlayBlockLayout) {
    if fits_box(factory, item) {
        return;
    }
    let mut high = item.font_size_px;
    let mut low = 10.5;
    item.font_size_px = low;
    if !fits_box(factory, item) {
        high = low;
        low = 3.0;
    }
    for _ in 0..9 {
        item.font_size_px = (low + high) * 0.5;
        if fits_box(factory, item) {
            low = item.font_size_px;
        } else {
            high = item.font_size_px;
        }
    }
    item.font_size_px = low;
}

fn fitted_layout(
    dwrite: &IDWriteFactory,
    item: &OverlayBlockLayout,
) -> Option<windows::Win32::Graphics::DirectWrite::IDWriteTextLayout> {
    let family = to_wide_null("Microsoft YaHei UI");
    let locale = to_wide_null("zh-CN");

    unsafe {
        let r = item.render_rect_px;
        let avail_w = (r.width() as f32 - 4.0).max(8.0);
        let avail_h = (r.height() as f32 - 2.0).max(8.0);
        let wide: Vec<u16> = item.translated_text.encode_utf16().collect();

        let size = item.font_size_px;
        let weight = if size >= 26.0 && item.orig_rect_px.height() as f32 <= size * 1.5 {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        } else {
            DWRITE_FONT_WEIGHT_NORMAL
        };
        let fmt = dwrite
            .CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                PCWSTR(locale.as_ptr()),
            )
            .ok()?;
        fmt.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, size * 1.27, size * 0.99)
            .ok()?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).ok()?;
        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING).ok()?;
        // 多行原文缩成一行时靠上对齐，保持并列卡片的正文起点一致。
        fmt.SetParagraphAlignment(if item.orig_rect_px.height() as f32 > 1.75 * size {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        })
        .ok()?;
        let layout = dwrite
            .CreateTextLayout(&wide, &fmt, avail_w, avail_h)
            .ok()?;
        // 若自动换行只留下几个字，收窄行宽重新断行。严格保留行数和手动换行。
        if wide.len() >= 8 && !item.translated_text.contains(['\r', '\n']) {
            let mut lines = [DWRITE_LINE_METRICS::default(); 2];
            let mut count = 0;
            if layout.GetLineMetrics(Some(&mut lines), &mut count).is_ok()
                && count == 2
                && lines[1].length * 2 < lines[0].length
            {
                for factor in [0.78, 0.88] {
                    layout.SetMaxWidth(avail_w * factor).ok()?;
                    if layout.GetLineMetrics(Some(&mut lines), &mut count).is_ok() && count == 2 {
                        return Some(layout);
                    }
                }
                layout.SetMaxWidth(avail_w).ok()?;
            }
        }
        Some(layout)
    }
}

/// 与绘制共享最终字号、换行及对齐方式，按 UTF-16 位置查询实际字形区域。
pub fn build_translation_selectable_glyphs(
    layouts: &[OverlayBlockLayout],
) -> Vec<OcrSelectableGlyph> {
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_HIT_TEST_METRICS,
    };
    let Ok(factory) =
        (unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) })
    else {
        return Vec::new();
    };
    let mut order: Vec<_> = layouts.iter().collect();
    order.sort_by_key(|l| {
        let r = l.render_rect_px;
        ((r.top + r.bottom) / 28, r.left)
    });
    let mut glyphs = Vec::new();
    let mut line_idx = 0;
    for item in order {
        let Some(layout) = fitted_layout(&factory, item) else {
            continue;
        };
        let r = item.render_rect_px;
        let mut pos = 0;
        let mut prev_y = None;
        for ch in item.translated_text.chars() {
            let at = pos;
            pos += ch.len_utf16() as u32;
            if ch == '\r' || ch == '\n' {
                continue;
            }
            let (mut x, mut y, mut hit) = (0., 0., DWRITE_HIT_TEST_METRICS::default());
            if unsafe { layout.HitTestTextPosition(at, false, &mut x, &mut y, &mut hit) }.is_err() {
                continue;
            }
            let top = r.top + 1 + hit.top.floor() as i32;
            let left = r.left + 2 + hit.left.floor() as i32;
            let rect_px = RectPx::new(
                left,
                top,
                left + hit.width.ceil().max(1.) as i32,
                top + hit.height.ceil().max(1.) as i32,
            )
            .intersect(r);
            if rect_px.is_empty() {
                continue;
            }
            if prev_y.is_some_and(|y| y != top) {
                line_idx += 1;
            }
            prev_y = Some(top);
            glyphs.push(OcrSelectableGlyph {
                rect_px,
                ch,
                line_idx,
                space_after: false,
            });
        }
        line_idx += 1;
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
    unsafe {
        for (idx, item) in layouts.iter().enumerate() {
            if item.translated_text.trim() == item.original_text.trim() {
                continue;
            }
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
                    let c = rgba(r, g, b, 1.0);
                    if let Ok(brush) = dc.CreateSolidColorBrush(&c, None) {
                        dc.FillRectangle(&d2d_rc, &brush);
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

            let chosen_layout = fitted_layout(dwrite, item);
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
    fn github_article_preserves_hierarchy_and_wraps_at_readable_sizes() {
        let img = BgraImage::new_solid(1200, 360, 255, 255, 255, 255);
        let blocks = [
            (18, 68, 1061, 2),
            (98, 178, 1115, 3),
            (218, 247, 136, 1),
            (294, 319, 646, 1),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (top, bottom, right, count))| OcrBlock {
            id,
            rect_px: RectPx::new(68, top, right, bottom),
            text: "Source".into(),
            line_indices: (0..count).collect(),
        })
        .collect::<Vec<_>>();
        let trans = [
            "正文".repeat(38),
            "正文".repeat(60),
            "试试看".into(),
            "这是小标题".into(),
        ];
        let items = layout_translation_overlay(&img, &blocks, &trans);
        assert!((items[0].font_size_px - items[1].font_size_px).abs() < 1.0);
        assert!(items[0].font_size_px >= 20.0);
        assert!(items[2].font_size_px > items[3].font_size_px && items[3].font_size_px > 24.0);
        let glyphs = build_translation_selectable_glyphs(&items);
        assert_eq!(
            glyphs.len(),
            trans.iter().map(|t| t.chars().count()).sum::<usize>()
        );
    }

    #[test]
    fn two_line_paragraph_avoids_orphan_punctuation() {
        let img = BgraImage::new_solid(300, 100, 255, 255, 255, 255);
        let block = OcrBlock {
            id: 0,
            rect_px: RectPx::new(0, 10, 300, 54),
            text: "Source".into(),
            line_indices: vec![0, 1],
        };
        let items = layout_translation_overlay(
            &img,
            &[block],
            &["靠近主体，并在画面周围留点空间。".into()],
        );
        let glyphs = build_translation_selectable_glyphs(&items);
        assert_eq!(glyphs.len(), 16);
        let last = glyphs.last().unwrap();
        assert!(
            glyphs
                .iter()
                .filter(|g| g.rect_px.top == last.rect_px.top)
                .count()
                >= 4
        );
    }

    #[test]
    fn matching_commands_keep_consistent_sizes() {
        let image = BgraImage::new_solid(400, 80, 255, 255, 255, 255);
        let blocks = [("Cancel", 18), ("Apply", 23)]
            .into_iter()
            .enumerate()
            .map(|(id, (txt, h))| OcrBlock {
                id,
                text: txt.into(),
                line_indices: vec![id],
                rect_px: RectPx::new(id as i32 * 200, 10, id as i32 * 200 + 110, 10 + h),
            })
            .collect::<Vec<_>>();
        let items = layout_translation_overlay(&image, &blocks, &["取消".into(), "应用".into()]);
        assert!((items[0].font_size_px - items[1].font_size_px).abs() < 0.1);
    }

    #[test]
    fn adjacent_columns_and_dense_translation() {
        let img = BgraImage::new_solid(260, 60, 255, 255, 255, 255);
        let blocks = [(0, 100), (101, 190), (192, 270)]
            .into_iter()
            .enumerate()
            .map(|(id, (x, y))| OcrBlock {
                id,
                rect_px: RectPx::new(x, 5, y, 23),
                text: "Source".into(),
                line_indices: vec![id],
            })
            .collect::<Vec<_>>();
        let items = layout_translation_overlay(
            &img,
            &blocks,
            &[
                "这是一段很长的译文".repeat(3),
                "第二栏".into(),
                "第三栏".into(),
            ],
        );
        assert!(items
            .windows(2)
            .all(|w| w[0].render_rect_px.right <= w[1].render_rect_px.left));
        assert!(items[2].render_rect_px.right <= 260);
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED,
        };
        let factory =
            unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }.unwrap();
        assert!(items.iter().all(|i| fits_box(&factory, i)));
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
