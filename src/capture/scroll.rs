//! 滚动长截图纯 Rust 高速图像拼接引擎（固定顶栏/底栏剔除 + 特征行 SAD/NCC 匹配 + 超长图分块 OCR 去重）。

use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;
/// 滚动长截图拼接配置。
#[derive(Debug, Clone, Copy)]
pub struct ScrollStitchConfig {
    pub max_height_px: u32,
    /// 右侧预留忽略滚动条的像素宽度。
    pub ignore_right_scrollbar_px: u32,
}

impl Default for ScrollStitchConfig {
    fn default() -> Self {
        Self {
            max_height_px: 30_000,
            ignore_right_scrollbar_px: 20,
        }
    }
}

/// 推入新帧后的拼接判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StitchFrameOutcome {
    Initialized,
    Appended { delta_y: u32, total_height: u32 },
    NoChange,
    ScrolledTooFast,
    ReachedHeightLimit { total_height: u32 },
}

/// 纯 Rust 滚动长截图状态机（零 OpenCV 依赖，实时增量拼接并隔离固定头尾）。
pub struct ScrollStitcher {
    config: ScrollStitchConfig,
    width: u32,
    body_pixels: Vec<u8>,
    body_height: u32,
    last_frame: Option<BgraImage>,
    fixed_header_h: u32,
    fixed_footer_h: u32,
    latest_footer_pixels: Vec<u8>,
    pub frame_count: u32,
}

impl ScrollStitcher {
    pub fn new(config: ScrollStitchConfig) -> Self {
        Self {
            config,
            width: 0,
            body_pixels: Vec::new(),
            body_height: 0,
            last_frame: None,
            fixed_header_h: 0,
            fixed_footer_h: 0,
            latest_footer_pixels: Vec::new(),
            frame_count: 0,
        }
    }

    pub fn total_height(&self) -> u32 {
        self.body_height + self.fixed_footer_h
    }

    /// 推入新抓取的选区画面帧并尝试精确拼接。
    pub fn push_frame(&mut self, frame: BgraImage) -> StitchFrameOutcome {
        if frame.width == 0 || frame.height == 0 {
            return StitchFrameOutcome::NoChange;
        }
        if self.last_frame.is_some() && self.total_height() >= self.config.max_height_px {
            return StitchFrameOutcome::ReachedHeightLimit {
                total_height: self.total_height(),
            };
        }
        let Some(ref prev) = self.last_frame else {
            self.width = frame.width;
            self.config.max_height_px = self
                .config
                .max_height_px
                .min(512 * 1024 * 1024 / frame.width.max(1) / 4);
            self.body_height = frame.height.min(self.config.max_height_px);
            let row_bytes = (frame.width as usize) * 4;
            self.body_pixels = frame.pixels[..row_bytes * (self.body_height as usize)].to_vec();
            self.last_frame = Some(frame);
            self.frame_count = 1;
            return StitchFrameOutcome::Initialized;
        };

        if frame.width != prev.width || frame.height != prev.height {
            return StitchFrameOutcome::ScrolledTooFast;
        }

        let w = frame.width as usize;
        let h = frame.height as usize;
        let active_w = w
            .saturating_sub(self.config.ignore_right_scrollbar_px as usize)
            .max(w / 2)
            .max(1);

        // 1. 逐行差分，判断无变化或提取固定顶栏/底栏。
        let mut row_changed = vec![false; h];
        let mut changed_count = 0usize;
        for (y, changed) in row_changed.iter_mut().enumerate() {
            let sad = compare_row_sad(prev, y, &frame, y, active_w, 2);
            if sad > 3.5 {
                *changed = true;
                changed_count += 1;
            }
        }
        if changed_count <= 2 {
            return StitchFrameOutcome::NoChange;
        }

        let max_fixed = h / 3;
        let detected_header = row_changed
            .iter()
            .take(max_fixed)
            .take_while(|&&chg| !chg)
            .count();
        let detected_footer = row_changed
            .iter()
            .rev()
            .take(max_fixed)
            .take_while(|&&chg| !chg)
            .count();

        let header_h = if self.frame_count == 1 {
            detected_header
        } else {
            self.fixed_header_h.min(detected_header as u32) as usize
        };
        let footer_h = if self.frame_count == 1 {
            detected_footer
        } else {
            self.fixed_footer_h.min(detected_footer as u32) as usize
        };

        let dyn_top = header_h;
        let dyn_bottom = h.saturating_sub(footer_h);
        if dyn_bottom <= dyn_top + 24 {
            return StitchFrameOutcome::ScrolledTooFast;
        }

        // 2. 在有效动态带内搜索位移（若上一帧底栏刚收缩，prev 的旧静止底带仍与新帧顶部匹配）。
        let prev_search_bottom = if self.frame_count > 1 && footer_h < self.fixed_footer_h as usize
        {
            h.saturating_sub(self.fixed_footer_h as usize)
        } else {
            dyn_bottom
        };
        let match_bottom = prev_search_bottom.min(dyn_bottom);
        let Some(delta_y) =
            find_vertical_scroll_delta(prev, &frame, dyn_top, match_bottom, active_w)
        else {
            return StitchFrameOutcome::ScrolledTooFast;
        };

        let row_bytes = w * 4;
        if self.frame_count == 1 {
            self.fixed_header_h = header_h as u32;
            self.fixed_footer_h = footer_h as u32;
            if footer_h > 0 && (self.body_height as usize) > footer_h {
                self.body_height -= footer_h as u32;
                self.body_pixels
                    .truncate(row_bytes * (self.body_height as usize));
            }
        } else {
            // 若后续帧探测到的固定底栏缩小（例如首帧底部偶发静态留白），将原先多裁的 [h-old..h-new) 行补回 body，
            // 严格维护 dyn_bottom == h - self.fixed_footer_h 不变式，杜绝重复粘连。
            self.fixed_header_h = header_h as u32;
            let old_footer = self.fixed_footer_h as usize;
            if footer_h < old_footer {
                let restore_start = h - old_footer;
                let restore_end = h - footer_h;
                let restore_rows = restore_end - restore_start;
                self.body_pixels.extend_from_slice(
                    &prev.pixels[restore_start * row_bytes..restore_end * row_bytes],
                );
                self.body_height += restore_rows as u32;
                self.fixed_footer_h = footer_h as u32;
            }
        }

        if self.fixed_footer_h > 0 {
            let fh = self.fixed_footer_h as usize;
            let f_start = (h - fh) * row_bytes;
            self.latest_footer_pixels = frame.pixels[f_start..h * row_bytes].to_vec();
        } else {
            self.latest_footer_pixels.clear();
        }

        // 3. 将新增动态滚动行追加至 body_pixels，并执行 30,000 px 安全封顶保护。
        let max_body = self
            .config
            .max_height_px
            .saturating_sub(self.fixed_footer_h);
        let remaining = max_body.saturating_sub(self.body_height) as usize;
        let append_rows = delta_y.min(remaining);
        if append_rows > 0 {
            let src_start_y = dyn_bottom - delta_y;
            let src_byte_start = src_start_y * row_bytes;
            let src_byte_end = (src_start_y + append_rows) * row_bytes;
            let growth = (src_byte_end - src_byte_start)
                .max(self.body_pixels.len() / 4)
                .min(remaining * row_bytes);
            if self.body_pixels.len() + src_byte_end - src_byte_start > self.body_pixels.capacity()
                && self.body_pixels.try_reserve_exact(growth).is_err()
            {
                return StitchFrameOutcome::ReachedHeightLimit {
                    total_height: self.total_height(),
                };
            }
            // 接缝留出顶部缓冲，用后续帧露出的正文覆盖旧帧中下部的悬浮控件。
            // 预留新增行成功后再原地改写重叠区，无需额外图像缓冲。
            let overlap = match_bottom - dyn_top - delta_y;
            let seam = dyn_top + overlap / 6;
            let replace_bytes = (src_start_y - seam) * row_bytes;
            let dst = self.body_pixels.len() - replace_bytes;
            self.body_pixels[dst..]
                .copy_from_slice(&frame.pixels[seam * row_bytes..src_byte_start]);
            self.body_pixels
                .extend_from_slice(&frame.pixels[src_byte_start..src_byte_end]);
            self.body_height += append_rows as u32;
        }

        self.last_frame = Some(frame);
        self.frame_count += 1;

        let total = self.total_height();
        if total >= self.config.max_height_px {
            StitchFrameOutcome::ReachedHeightLimit {
                total_height: total,
            }
        } else {
            StitchFrameOutcome::Appended {
                delta_y: delta_y as u32,
                total_height: total,
            }
        }
    }

    /// 结束滚屏并输出完整无损长图（精准保留首帧顶栏与末帧底栏）。
    pub fn take_final(&mut self) -> Option<BgraImage> {
        if self.width == 0 || self.total_height() == 0 {
            return None;
        }
        let height = self.total_height();
        self.last_frame = None;
        let mut pixels = std::mem::take(&mut self.body_pixels);
        pixels.append(&mut self.latest_footer_pixels);
        let width = self.width;
        *self = Self::new(self.config);
        Some(BgraImage {
            width,
            height,
            pixels,
        })
    }
    pub fn finalize(&self) -> Option<BgraImage> {
        if self.width == 0 || self.total_height() == 0 {
            return None;
        }
        let mut pixels =
            Vec::with_capacity(self.body_pixels.len() + self.latest_footer_pixels.len());
        pixels.extend_from_slice(&self.body_pixels);
        pixels.extend_from_slice(&self.latest_footer_pixels);
        Some(BgraImage {
            width: self.width,
            height: self.total_height(),
            pixels,
        })
    }
}

/// 计算两帧指定行在 `[0..active_w)` 范围内的每像素 RGB 平均绝对差。
fn compare_row_sad(
    a: &BgraImage,
    ya: usize,
    b: &BgraImage,
    yb: usize,
    active_w: usize,
    x_step: usize,
) -> f32 {
    let wa = a.width as usize;
    let wb = b.width as usize;
    let row_a = ya * wa * 4;
    let row_b = yb * wb * 4;
    let mut sum = 0u64;
    let mut cnt = 0u64;
    let mut x = 0usize;
    while x < active_w {
        let ia = row_a + x * 4;
        let ib = row_b + x * 4;
        sum += (a.pixels[ia] as i32 - b.pixels[ib] as i32).unsigned_abs() as u64;
        sum += (a.pixels[ia + 1] as i32 - b.pixels[ib + 1] as i32).unsigned_abs() as u64;
        sum += (a.pixels[ia + 2] as i32 - b.pixels[ib + 2] as i32).unsigned_abs() as u64;
        cnt += 3;
        x += x_step;
    }
    if cnt == 0 {
        0.0
    } else {
        sum as f32 / cnt as f32
    }
}

/// 在动态滚动带 `[dyn_top..dyn_bottom)` 中精确匹配垂直向下偏移量 `delta_y`（全重叠多行粗搜 + Top-5 精细 SAD/NCC 校验）。
fn find_vertical_scroll_delta(
    prev: &BgraImage,
    curr: &BgraImage,
    dyn_top: usize,
    dyn_bottom: usize,
    active_w: usize,
) -> Option<usize> {
    let dyn_h = dyn_bottom - dyn_top;
    let min_overlap = (dyn_h / 5).clamp(24, 64);
    let max_delta = dyn_h.saturating_sub(min_overlap);
    if max_delta < 1 {
        return None;
    }

    // 粗搜所有合法向下位移 delta：在完整重叠区 [0..dyn_h - delta) 上均匀抽取 16 条扫描线计算平均 SAD，
    // 彻底避免单锚点滚出视野或落入大空白块导致的漏检。
    let mut candidates: Vec<(usize, f32)> = Vec::with_capacity(max_delta);
    let coarse_x_step = (active_w / 48).max(4);
    for delta in 1..=max_delta {
        let overlap_h = dyn_h - delta;
        let sample_lines = 16usize.min(overlap_h);
        let row_step = (overlap_h / sample_lines).max(1);
        let mut sad_sum = 0.0_f32;
        let mut rows = 0usize;
        let mut r = 0usize;
        while r < overlap_h {
            sad_sum += compare_row_sad(
                prev,
                dyn_top + delta + r,
                curr,
                dyn_top + r,
                active_w,
                coarse_x_step,
            );
            rows += 1;
            r += row_step;
        }
        candidates.push((delta, sad_sum / rows.max(1) as f32));
    }
    candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    // 对 Top-5 候选在全重叠区域做精确 SAD + 归一化互相关（NCC）验证，杜绝周期纹理误匹配。
    let mut best_verified: Option<(usize, f32)> = None;
    for &(delta, _) in candidates.iter().take(5) {
        let overlap_h = dyn_h - delta;
        let row_step = (overlap_h / 36).max(1);
        let mut full_sad = 0.0_f32;
        let mut cnt = 0usize;
        let mut r = 0usize;
        while r < overlap_h {
            full_sad += compare_row_sad(prev, dyn_top + delta + r, curr, dyn_top + r, active_w, 2);
            cnt += 1;
            r += row_step;
        }
        let mean_sad = full_sad / cnt.max(1) as f32;
        let ncc = compute_overlap_ncc(prev, curr, dyn_top, delta, overlap_h, active_w);
        if mean_sad <= 14.0
            && ncc >= 0.78
            && best_verified.is_none_or(|(_, prev_sad)| mean_sad < prev_sad)
        {
            best_verified = Some((delta, mean_sad));
        }
    }

    best_verified.map(|(d, _)| d)
}

fn compute_overlap_ncc(
    prev: &BgraImage,
    curr: &BgraImage,
    dyn_top: usize,
    delta: usize,
    overlap_h: usize,
    active_w: usize,
) -> f32 {
    let wa = prev.width as usize;
    let wb = curr.width as usize;
    let row_step = (overlap_h / 24).max(1);
    let x_step = (active_w / 64).max(2);

    let mut sa = 0.0_f64;
    let mut sb = 0.0_f64;
    let mut n = 0usize;
    let mut r = 0usize;
    while r < overlap_h {
        let ya = dyn_top + delta + r;
        let yb = dyn_top + r;
        let mut x = 0usize;
        while x < active_w {
            let ia = (ya * wa + x) * 4;
            let ib = (yb * wb + x) * 4;
            sa +=
                (prev.pixels[ia] as f64 + prev.pixels[ia + 1] as f64 + prev.pixels[ia + 2] as f64)
                    / 3.0;
            sb +=
                (curr.pixels[ib] as f64 + curr.pixels[ib + 1] as f64 + curr.pixels[ib + 2] as f64)
                    / 3.0;
            n += 1;
            x += x_step;
        }
        r += row_step;
    }
    if n == 0 {
        return 0.0;
    }
    let ma = sa / n as f64;
    let mb = sb / n as f64;

    let mut num = 0.0_f64;
    let mut da2 = 0.0_f64;
    let mut db2 = 0.0_f64;
    let mut r2 = 0usize;
    while r2 < overlap_h {
        let ya = dyn_top + delta + r2;
        let yb = dyn_top + r2;
        let mut x = 0usize;
        while x < active_w {
            let ia = (ya * wa + x) * 4;
            let ib = (yb * wb + x) * 4;
            let va =
                (prev.pixels[ia] as f64 + prev.pixels[ia + 1] as f64 + prev.pixels[ia + 2] as f64)
                    / 3.0
                    - ma;
            let vb =
                (curr.pixels[ib] as f64 + curr.pixels[ib + 1] as f64 + curr.pixels[ib + 2] as f64)
                    / 3.0
                    - mb;
            num += va * vb;
            da2 += va * va;
            db2 += vb * vb;
            x += x_step;
        }
        r2 += row_step;
    }
    let std_a = (da2 / n as f64).sqrt();
    let std_b = (db2 / n as f64).sqrt();
    // 纯平无纹理空白区无法确定真实垂直偏移，拒绝匹配防误判 delta=1。
    if std_a < 2.5 || std_b < 2.5 {
        return 0.0;
    }
    let denom = (da2 * db2).sqrt();
    (num / denom) as f32
}

/// 将超长图按安全最大高度与重叠带切分为多个条带图像，用于超长图分块 OCR。
pub fn split_long_image_chunks(
    image: &BgraImage,
    chunk_max_h: u32,
    overlap_px: u32,
) -> Vec<BgraImage> {
    long_image_chunks(image, chunk_max_h, overlap_px)
        .filter_map(Result::ok)
        .map(|i| i.into_owned())
        .collect()
}

/// 逐块裁剪，当前块识别完成后立即释放，单块直接借用底图。
pub fn long_image_chunks(
    image: &BgraImage,
    max_h: u32,
    overlap: u32,
) -> impl Iterator<Item = Result<std::borrow::Cow<'_, BgraImage>, String>> {
    let mut y = 0;
    let max_h = max_h.max(1);
    let step = max_h.saturating_sub(overlap).max(1);
    std::iter::from_fn(move || {
        if y >= image.height {
            return None;
        }
        let start = y;
        let end = y.saturating_add(max_h).min(image.height);
        y = if end == image.height { end } else { y + step };
        Some(if end - start == image.height {
            Ok(std::borrow::Cow::Borrowed(image))
        } else {
            image
                .crop(RectPx::new(0, start as i32, image.width as i32, end as i32))
                .map(std::borrow::Cow::Owned)
        })
    })
}

/// 将分块 OCR 提取的文本按重叠边界行去重并拼接为干净全文。
pub fn merge_chunked_ocr_text(chunk_texts: &[String]) -> String {
    let mut merged: Vec<String> = Vec::new();
    for chunk in chunk_texts {
        let lines: Vec<String> = chunk
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        if merged.is_empty() {
            merged.extend(lines);
            continue;
        }
        // 查找前一块尾部与当前块头部的最长连续重叠行（最多比对 8 行）。
        let max_k = merged.len().min(lines.len()).min(8);
        let mut overlap_k = 0usize;
        for k in (1..=max_k).rev() {
            if merged[merged.len() - k..] == lines[..k] {
                overlap_k = k;
                break;
            }
        }
        merged.extend_from_slice(&lines[overlap_k..]);
    }
    merged.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_synthetic_long_page(w: u32, total_h: u32) -> BgraImage {
        let mut img = BgraImage::new_solid(w, total_h, 255, 255, 255, 255);
        for y in 0..total_h {
            let hash = (y.wrapping_mul(2654435761)) ^ (y.wrapping_mul(40503) >> 7);
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let pat = ((x.wrapping_mul(17) ^ hash) & 0xFF) as u8;
                let c = if (y % 13) < 4 {
                    pat / 2 + 20
                } else {
                    200u8.wrapping_sub(pat / 4)
                };
                img.pixels[idx] = c;
                img.pixels[idx + 1] = c.wrapping_add((y % 53) as u8);
                img.pixels[idx + 2] = c.wrapping_sub((x % 37) as u8);
                img.pixels[idx + 3] = 255;
            }
        }
        img
    }

    fn slice_frame_with_fixed_bars(
        page: &BgraImage,
        scroll_y: u32,
        view_h: u32,
        header_h: u32,
        footer_h: u32,
    ) -> BgraImage {
        let w = page.width;
        let mut frame = BgraImage::new_solid(w, view_h, 240, 240, 240, 255);
        let row_bytes = (w as usize) * 4;
        for y in 0..header_h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                frame.pixels[idx] = 200;
                frame.pixels[idx + 1] = 80;
                frame.pixels[idx + 2] = 30;
            }
        }
        let dyn_h = view_h - header_h - footer_h;
        for row in 0..dyn_h {
            let src = ((scroll_y + row) as usize) * row_bytes;
            let dst = ((header_h + row) as usize) * row_bytes;
            frame.pixels[dst..dst + row_bytes].copy_from_slice(&page.pixels[src..src + row_bytes]);
        }
        for y in (view_h - footer_h)..view_h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                frame.pixels[idx] = 180;
                frame.pixels[idx + 1] = 180;
                frame.pixels[idx + 2] = 180;
            }
        }
        frame
    }

    fn draw_arrow(img: &mut BgraImage, x: usize, y: usize) {
        for dy in 0..12 {
            for dx in 0..=dy {
                let i = ((y + dy) * img.width as usize + x + dx) * 4;
                img.pixels[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
    }

    #[test]
    fn fixed_arrows_only_remain_in_last_view_and_content_arrow_survives() {
        let mut page = make_synthetic_long_page(320, 600);
        draw_arrow(&mut page, 150, 220);
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        for offset in [0, 54, 115, 164, 220] {
            let mut frame = slice_frame_with_fixed_bars(&page, offset, 300, 20, 16);
            draw_arrow(&mut frame, 150, 150);
            draw_arrow(&mut frame, 280, 260);
            stitcher.push_frame(frame);
        }
        let mut expected = slice_frame_with_fixed_bars(&page, 0, 520, 20, 16);
        draw_arrow(&mut expected, 150, 370);
        draw_arrow(&mut expected, 280, 480);
        let actual = stitcher.take_final().unwrap();
        assert_eq!(actual.height, expected.height);
        assert_eq!(
            actual
                .pixels
                .iter()
                .zip(&expected.pixels)
                .position(|(a, b)| a != b),
            None
        );
    }

    #[test]
    fn test_stitch_handles_fixed_header_footer_and_exact_delta() {
        let page = make_synthetic_long_page(240, 800);
        let view_h = 260;
        let header_h = 30;
        let footer_h = 24;

        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        let f0 = slice_frame_with_fixed_bars(&page, 0, view_h, header_h, footer_h);
        let f1 = slice_frame_with_fixed_bars(&page, 90, view_h, header_h, footer_h);
        let f2 = slice_frame_with_fixed_bars(&page, 180, view_h, header_h, footer_h);

        assert_eq!(stitcher.push_frame(f0), StitchFrameOutcome::Initialized);
        assert_eq!(
            stitcher.push_frame(f1.clone()),
            StitchFrameOutcome::Appended {
                delta_y: 90,
                total_height: view_h + 90
            }
        );
        assert_eq!(stitcher.push_frame(f1), StitchFrameOutcome::NoChange);
        assert_eq!(
            stitcher.push_frame(f2),
            StitchFrameOutcome::Appended {
                delta_y: 90,
                total_height: view_h + 180
            }
        );

        let final_img = stitcher.finalize().unwrap();
        assert_eq!(final_img.height, view_h + 180);
        assert_eq!(final_img.get_rgba(10, 5), Some((30, 80, 200, 255)));
        assert_eq!(
            final_img.get_rgba(10, final_img.height - 5),
            Some((180, 180, 180, 255))
        );
        assert_ne!(
            final_img.get_rgba(10, header_h + 90),
            Some((30, 80, 200, 255))
        );
    }

    #[test]
    fn test_stitch_detects_scroll_too_fast_and_caps_max_height() {
        let page = make_synthetic_long_page(200, 900);
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig {
            max_height_px: 300,
            ignore_right_scrollbar_px: 16,
        });
        let f0 = slice_frame_with_fixed_bars(&page, 0, 200, 0, 0);
        let f_jump = slice_frame_with_fixed_bars(&page, 500, 200, 0, 0);
        let f_ok = slice_frame_with_fixed_bars(&page, 120, 200, 0, 0);

        stitcher.push_frame(f0);
        assert_eq!(
            stitcher.push_frame(f_jump),
            StitchFrameOutcome::ScrolledTooFast
        );
        assert_eq!(stitcher.total_height(), 200);

        let res = stitcher.push_frame(f_ok);
        assert_eq!(
            res,
            StitchFrameOutcome::ReachedHeightLimit { total_height: 300 }
        );
        assert_eq!(stitcher.finalize().unwrap().height, 300);
    }

    #[test]
    fn test_chunked_long_image_split_and_ocr_dedup_merge() {
        let img = BgraImage::new_solid(100, 5000, 255, 255, 255, 255);
        let chunks = split_long_image_chunks(&img, 2000, 120);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|c| c.height <= 2000));

        let merged = merge_chunked_ocr_text(&[
            "第1行\n第2行\n重叠行A\n重叠行B".to_string(),
            "重叠行A\n重叠行B\n第5行\n第6行".to_string(),
        ]);
        assert_eq!(merged, "第1行\n第2行\n重叠行A\n重叠行B\n第5行\n第6行");
    }

    #[test]
    fn test_stitch_footer_shrink_does_not_duplicate_rows() {
        let page = make_synthetic_long_page(200, 700);
        let view_h = 260;
        let header_h = 20;
        let footer_h = 24;

        let mut f0 = slice_frame_with_fixed_bars(&page, 0, view_h, header_h, footer_h);
        let mut f1 = slice_frame_with_fixed_bars(&page, 60, view_h, header_h, footer_h);
        // 模拟 f0 与 f1 在底栏上方额外还有 36px 暂时静止的留白，导致第 1 次探测到 footer=60px
        let row_bytes = (200 * 4) as usize;
        for y in (view_h - 60)..(view_h - footer_h) {
            let off = (y as usize) * row_bytes;
            f0.pixels[off..off + row_bytes].fill(250);
            f1.pixels[off..off + row_bytes].fill(250);
        }
        // 第 3 帧滚动后真实内容滚入原留白区，footer 收缩回真实 24px
        let f2 = slice_frame_with_fixed_bars(&page, 120, view_h, header_h, footer_h);

        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        assert_eq!(stitcher.push_frame(f0), StitchFrameOutcome::Initialized);
        assert!(matches!(
            stitcher.push_frame(f1),
            StitchFrameOutcome::Appended { delta_y: 60, .. }
        ));
        let res2 = stitcher.push_frame(f2);
        assert_eq!(
            res2,
            StitchFrameOutcome::Appended {
                delta_y: 60,
                total_height: view_h + 120
            },
            "底栏收缩后总高度必须严格等于 view_h + 120，不能重复粘连底栏上方内容"
        );
        assert_eq!(stitcher.finalize().unwrap().height, view_h + 120);
    }

    #[test]
    fn test_stitch_rejects_flat_blank_overlap_as_too_fast() {
        // 首帧仅顶部有少量纹理，下半全白；次帧全白（无真实重叠特征）
        let mut f0 = BgraImage::new_solid(200, 200, 255, 255, 255, 255);
        for y in 0..20 {
            for x in 0..200 {
                let idx = ((y * 200 + x) * 4) as usize;
                f0.pixels[idx] = ((x * 13 + y * 7) & 0xFF) as u8;
            }
        }
        let mut f1 = BgraImage::new_solid(200, 200, 255, 255, 255, 255);
        for y in 180..200 {
            for x in 0..200 {
                let idx = ((y * 200 + x) * 4) as usize;
                f1.pixels[idx] = ((x * 29 + y * 11) & 0xFF) as u8;
            }
        }
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        stitcher.push_frame(f0);
        assert_eq!(
            stitcher.push_frame(f1),
            StitchFrameOutcome::ScrolledTooFast,
            "纯平大空白重叠绝不能误判为 delta=1"
        );
    }
}
