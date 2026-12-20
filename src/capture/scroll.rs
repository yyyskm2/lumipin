//! 滚动长截图纯 Rust 高速图像拼接引擎（行特征签名加速 + 高 DPI 边栏/滚动条自适应 + 延迟吸顶隔离 + 撤销/回滚识别 + 零拷贝实时预览 + 近似行分块 OCR 去重）。

use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;
use std::collections::VecDeque;

const ROW_SIG_LEN: usize = 64;
const MAX_UNDO_STEPS: usize = 8;

/// 滚动长截图拼接配置。
#[derive(Debug, Clone, Copy)]
pub struct ScrollStitchConfig {
    pub max_height_px: u32,
    /// 右侧预留忽略滚动条的物理像素宽度。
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

impl ScrollStitchConfig {
    /// 按显示器 DPI 缩放因子生成配置（避免 150%/200% 缩放下宽滚动条渗入匹配区）。
    pub fn for_dpi(max_height_px: u32, dpi_scale: f32) -> Self {
        let scale = dpi_scale.clamp(1.0, 4.0);
        Self {
            max_height_px: max_height_px.clamp(2_000, 30_000),
            ignore_right_scrollbar_px: (20.0 * scale).ceil() as u32,
        }
    }
}

/// 推入新帧后的拼接判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StitchFrameOutcome {
    Initialized,
    Appended { delta_y: u32, total_height: u32 },
    NoChange,
    ScrolledUp { delta_y: u32 },
    ScrolledTooFast,
    ReachedHeightLimit { total_height: u32 },
}

struct UndoEntry {
    prev_body_height: u32,
    seam_dst_byte: usize,
    overwritten_seam_bytes: Vec<u8>,
    prev_fixed_header_h: u32,
    prev_fixed_footer_h: u32,
    prev_sticky_header_h: u32,
    prev_latest_footer_pixels: Vec<u8>,
    prev_last_frame: BgraImage,
    prev_last_delta: Option<usize>,
    prev_frame_count: u32,
}

/// 纯 Rust 滚动长截图状态机（零 OpenCV 依赖，实时增量拼接并隔离固定/延迟吸顶头尾）。
pub struct ScrollStitcher {
    config: ScrollStitchConfig,
    width: u32,
    body_pixels: Vec<u8>,
    body_height: u32,
    last_frame: Option<BgraImage>,
    fixed_header_h: u32,
    fixed_footer_h: u32,
    sticky_header_h: u32,
    sticky_candidate: (usize, u32),
    latest_footer_pixels: Vec<u8>,
    last_delta: Option<usize>,
    undo_stack: VecDeque<UndoEntry>,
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
            sticky_header_h: 0,
            sticky_candidate: (0, 0),
            latest_footer_pixels: Vec::new(),
            last_delta: None,
            undo_stack: VecDeque::new(),
            frame_count: 0,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn total_height(&self) -> u32 {
        self.body_height + self.fixed_footer_h
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// 撤销最近一次成功追加的帧，无损恢复接缝覆写区域与上一帧锚点。
    pub fn undo_last(&mut self) -> bool {
        let Some(entry) = self.undo_stack.pop_back() else {
            return false;
        };
        let row_bytes = (self.width as usize) * 4;
        let prev_len = (entry.prev_body_height as usize) * row_bytes;
        self.body_pixels.truncate(prev_len);
        if !entry.overwritten_seam_bytes.is_empty()
            && entry.seam_dst_byte + entry.overwritten_seam_bytes.len() <= self.body_pixels.len()
        {
            self.body_pixels
                [entry.seam_dst_byte..entry.seam_dst_byte + entry.overwritten_seam_bytes.len()]
                .copy_from_slice(&entry.overwritten_seam_bytes);
        }
        self.body_height = entry.prev_body_height;
        self.fixed_header_h = entry.prev_fixed_header_h;
        self.fixed_footer_h = entry.prev_fixed_footer_h;
        self.sticky_header_h = entry.prev_sticky_header_h;
        self.sticky_candidate = (0, 0);
        self.latest_footer_pixels = entry.prev_latest_footer_pixels;
        self.last_frame = Some(entry.prev_last_frame);
        self.last_delta = entry.prev_last_delta;
        self.frame_count = entry.prev_frame_count;
        true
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
        let base_right = w
            .saturating_sub(self.config.ignore_right_scrollbar_px as usize)
            .max(w / 2)
            .max(1);

        // 1. 逐行差分，判断无变化或提取固定顶栏/底栏。
        let mut row_changed = vec![false; h];
        let mut changed_count = 0usize;
        for (y, changed) in row_changed.iter_mut().enumerate() {
            let sad = compare_row_sad(prev, y, &frame, y, 0, base_right, 2);
            if sad > 3.5 {
                *changed = true;
                changed_count += 1;
            }
        }
        if changed_count <= 2 {
            return StitchFrameOutcome::NoChange;
        }

        // 检测并排除左右固定窄边栏或超宽自定义滚动条（最多各裁 25%，保证有效宽 >= 50%）。
        let (active_left, active_right) =
            detect_active_horizontal_band(prev, &frame, &row_changed, w, base_right);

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

        // 识别滚动中途才出现的延迟吸顶导航栏（连续 2 帧在顶部稳定不变时提升动态区起点）。
        let mut next_sticky_h = self.sticky_header_h as usize;
        let mut next_sticky_cand = self.sticky_candidate;
        if self.frame_count >= 2 && detected_header > header_h + 12 {
            if next_sticky_cand.0.abs_diff(detected_header) <= 2 {
                next_sticky_cand.1 = next_sticky_cand.1.saturating_add(1);
                if next_sticky_cand.1 >= 2 {
                    next_sticky_h = detected_header.min(max_fixed);
                }
            } else {
                next_sticky_cand = (detected_header, 1);
            }
        } else if detected_header < next_sticky_h {
            next_sticky_h = 0;
            next_sticky_cand = (0, 0);
        }

        let dyn_top = header_h.max(next_sticky_h);
        let dyn_bottom = h.saturating_sub(footer_h);
        if dyn_bottom <= dyn_top + 24 {
            return StitchFrameOutcome::ScrolledTooFast;
        }

        // 2. 在有效动态带内搜索位移（行签名极速粗搜 + 精确 SAD/NCC + 周期速度先验 + 向上回滚识别）。
        let prev_search_bottom = if self.frame_count > 1 && footer_h < self.fixed_footer_h as usize
        {
            h.saturating_sub(self.fixed_footer_h as usize)
        } else {
            dyn_bottom
        };
        let match_bottom = prev_search_bottom.min(dyn_bottom);
        let delta_y = match find_vertical_scroll_delta(
            prev,
            &frame,
            dyn_top,
            match_bottom,
            active_left,
            active_right,
            self.last_delta,
        ) {
            ScrollMatch::Down(d) => d,
            ScrollMatch::Up(d) => return StitchFrameOutcome::ScrolledUp { delta_y: d as u32 },
            ScrollMatch::None => return StitchFrameOutcome::ScrolledTooFast,
        };

        let row_bytes = w * 4;
        // 计算新增前状态，用于构建轻量撤销记录。
        let prev_body_height = self.body_height;
        let prev_fixed_header_h = self.fixed_header_h;
        let prev_fixed_footer_h = self.fixed_footer_h;
        let prev_sticky_header_h = self.sticky_header_h;
        let prev_latest_footer_pixels = self.latest_footer_pixels.clone();
        let prev_last_delta = self.last_delta;
        let prev_frame_count = self.frame_count;

        let mut seam_dst_byte = self.body_pixels.len();
        let mut overwritten_seam_bytes = Vec::new();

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

        self.sticky_header_h = next_sticky_h as u32;
        self.sticky_candidate = next_sticky_cand;

        if self.fixed_footer_h > 0 {
            let fh = self.fixed_footer_h as usize;
            let f_start = (h - fh) * row_bytes;
            self.latest_footer_pixels = frame.pixels[f_start..h * row_bytes].to_vec();
        } else {
            self.latest_footer_pixels.clear();
        }

        // 3. 将新增动态滚动行追加至 body_pixels，并执行安全封顶保护。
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
            let overlap = match_bottom - dyn_top - delta_y;
            let seam = dyn_top + overlap / 6;
            let replace_bytes = (src_start_y - seam) * row_bytes;
            let dst = self.body_pixels.len() - replace_bytes;
            if dst < prev_body_height as usize * row_bytes {
                let save_end = (dst + replace_bytes).min(prev_body_height as usize * row_bytes);
                seam_dst_byte = dst;
                overwritten_seam_bytes = self.body_pixels[dst..save_end].to_vec();
            }
            self.body_pixels[dst..]
                .copy_from_slice(&frame.pixels[seam * row_bytes..src_byte_start]);
            self.body_pixels
                .extend_from_slice(&frame.pixels[src_byte_start..src_byte_end]);
            self.body_height += append_rows as u32;
        }

        if let Some(prev_owned) = self.last_frame.replace(frame) {
            if self.undo_stack.len() >= MAX_UNDO_STEPS {
                self.undo_stack.pop_front();
            }
            self.undo_stack.push_back(UndoEntry {
                prev_body_height,
                seam_dst_byte,
                overwritten_seam_bytes,
                prev_fixed_header_h,
                prev_fixed_footer_h,
                prev_sticky_header_h,
                prev_latest_footer_pixels,
                prev_last_frame: prev_owned,
                prev_last_delta,
                prev_frame_count,
            });
        }
        self.last_delta = Some(delta_y);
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

    /// 零拷贝访问虚拟长图中的指定行像素切片（自动拼接 body 与 footer）。
    fn row_slice(&self, y: u32) -> Option<&[u8]> {
        let row_bytes = (self.width as usize) * 4;
        if row_bytes == 0 {
            return None;
        }
        if y < self.body_height {
            let off = (y as usize) * row_bytes;
            self.body_pixels.get(off..off + row_bytes)
        } else {
            let fy = y - self.body_height;
            let off = (fy as usize) * row_bytes;
            self.latest_footer_pixels.get(off..off + row_bytes)
        }
    }

    /// 零整图拷贝渲染实时缩略图（展示最新底部区域，供采集中侧边预览条使用）。
    pub fn render_live_thumbnail(&self, thumb_w: u32, max_thumb_h: u32) -> Option<BgraImage> {
        let total_h = self.total_height();
        if self.width == 0 || total_h == 0 || thumb_w == 0 || max_thumb_h == 0 {
            return None;
        }
        let scale = thumb_w as f32 / self.width as f32;
        let scaled_total_h = ((total_h as f32) * scale).ceil().max(1.0) as u32;
        let out_h = scaled_total_h.min(max_thumb_h);
        let src_span_h = (out_h as f32 / scale).min(total_h as f32);
        let src_start_y = (total_h as f32 - src_span_h).max(0.0);
        self.render_preview_viewport(thumb_w, out_h, src_start_y, src_span_h)
    }

    /// 零整图拷贝渲染预览视口 BGRA 位图（直接从 `body_pixels` + `latest_footer_pixels` 采样，不复制整张长图）。
    pub fn render_preview_viewport(
        &self,
        out_w: u32,
        out_h: u32,
        src_start_y: f32,
        src_span_h: f32,
    ) -> Option<BgraImage> {
        let total_h = self.total_height();
        if self.width == 0 || total_h == 0 || out_w == 0 || out_h == 0 {
            return None;
        }
        let sw = self.width as usize;
        let ow = out_w as usize;
        let oh = out_h as usize;
        let mut pixels = vec![0u8; ow * oh * 4];
        let x_map: Vec<usize> = (0..ow)
            .map(|x| (((x as f32 + 0.5) * sw as f32 / ow as f32) as usize).min(sw - 1))
            .collect();
        for oy in 0..oh {
            let sy = (src_start_y + (oy as f32 + 0.5) * src_span_h / oh as f32)
                .clamp(0.0, (total_h - 1) as f32) as u32;
            let Some(src_row) = self.row_slice(sy) else {
                continue;
            };
            let dst_row = &mut pixels[oy * ow * 4..(oy + 1) * ow * 4];
            for (ox, &sx) in x_map.iter().enumerate() {
                let s = sx * 4;
                let d = ox * 4;
                dst_row[d..d + 4].copy_from_slice(&src_row[s..s + 4]);
            }
        }
        Some(BgraImage {
            width: out_w,
            height: out_h,
            pixels,
        })
    }

    /// 按上下裁剪范围导出完整无损长图（保留 stitcher 状态，支持继续采集或多次导出）。
    pub fn finalize_cropped(&self, crop_top_px: u32, crop_bottom_px: u32) -> Option<BgraImage> {
        let total = self.total_height();
        if self.width == 0 || total == 0 {
            return None;
        }
        let top = crop_top_px.min(total.saturating_sub(1));
        let bottom = crop_bottom_px.clamp(top + 1, total);
        let out_h = bottom - top;
        let row_bytes = (self.width as usize) * 4;
        let mut pixels = Vec::with_capacity((out_h as usize) * row_bytes);
        for y in top..bottom {
            if let Some(row) = self.row_slice(y) {
                pixels.extend_from_slice(row);
            }
        }
        Some(BgraImage {
            width: self.width,
            height: out_h,
            pixels,
        })
    }

    /// 结束滚屏并输出完整无损长图（精准保留首帧顶栏与末帧底栏），同时释放内部缓冲。
    pub fn take_final(&mut self) -> Option<BgraImage> {
        if self.width == 0 || self.total_height() == 0 {
            return None;
        }
        let height = self.total_height();
        self.last_frame = None;
        self.undo_stack.clear();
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
        self.finalize_cropped(0, self.total_height())
    }
}

/// 垂直裁剪长图（用于预览界面导出上下裁剪后的图像）。
pub fn crop_vertical(image: &BgraImage, top_px: u32, bottom_px: u32) -> Option<BgraImage> {
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let top = top_px.min(image.height.saturating_sub(1));
    let bottom = bottom_px.clamp(top + 1, image.height);
    image
        .crop(RectPx::new(0, top as i32, image.width as i32, bottom as i32))
        .ok()
}

/// 探测水平有效匹配区间 `[active_left..active_right)`，剔除左侧固定窄边栏与右侧超宽滚动条。
fn detect_active_horizontal_band(
    prev: &BgraImage,
    curr: &BgraImage,
    row_changed: &[bool],
    w: usize,
    base_right: usize,
) -> (usize, usize) {
    if base_right < 128 {
        return (0, base_right);
    }
    let strip_w = 8usize;
    let strips = base_right / strip_w;
    if strips < 8 {
        return (0, base_right);
    }
    // 选取变化行子集（最多 16 行）做列带差分。
    let changed_rows: Vec<usize> = row_changed
        .iter()
        .enumerate()
        .filter_map(|(y, &c)| c.then_some(y))
        .collect();
    if changed_rows.len() < 8 {
        return (0, base_right);
    }
    let row_step = (changed_rows.len() / 16).max(1);
    let mut strip_changed = vec![false; strips];
    for (s, sc) in strip_changed.iter_mut().enumerate() {
        let x0 = s * strip_w;
        let x1 = (x0 + strip_w).min(base_right);
        let mut sad_sum = 0.0_f32;
        let mut cnt = 0usize;
        let mut idx = 0usize;
        while idx < changed_rows.len() {
            let y = changed_rows[idx];
            sad_sum += compare_row_sad(prev, y, curr, y, x0, x1, 2);
            cnt += 1;
            idx += row_step;
        }
        if sad_sum / cnt.max(1) as f32 > 2.2 {
            *sc = true;
        }
    }

    let max_trim = strips / 4;
    let left_trim = strip_changed
        .iter()
        .take(max_trim)
        .take_while(|&&c| !c)
        .count();
    let right_trim = strip_changed
        .iter()
        .rev()
        .take(max_trim)
        .take_while(|&&c| !c)
        .count();

    let left = left_trim * strip_w;
    let right = base_right.saturating_sub(right_trim * strip_w);
    if right.saturating_sub(left) >= w / 2 {
        (left, right)
    } else {
        (0, base_right)
    }
}

/// 为图像每行在 `[active_left..active_right)` 内构建 64 维紧凑亮度签名（单行占 1 条 CPU cache line）。
fn build_row_signatures(
    img: &BgraImage,
    dyn_top: usize,
    dyn_bottom: usize,
    active_left: usize,
    active_right: usize,
) -> Vec<u8> {
    let dyn_h = dyn_bottom.saturating_sub(dyn_top);
    let span = active_right.saturating_sub(active_left).max(1);
    let w = img.width as usize;
    let mut sig = vec![0u8; dyn_h * ROW_SIG_LEN];
    let x_offsets: [usize; ROW_SIG_LEN] = std::array::from_fn(|k| {
        active_left + ((k * span + span / 2) / ROW_SIG_LEN).min(span - 1)
    });
    for r in 0..dyn_h {
        let row_base = (dyn_top + r) * w * 4;
        let dst = &mut sig[r * ROW_SIG_LEN..(r + 1) * ROW_SIG_LEN];
        for (k, &x) in x_offsets.iter().enumerate() {
            let i = row_base + x * 4;
            let luma = (img.pixels[i] as u32
                + (img.pixels[i + 1] as u32) * 2
                + img.pixels[i + 2] as u32)
                >> 2;
            dst[k] = luma as u8;
        }
    }
    sig
}

#[inline]
fn compare_sig_row(sig_a: &[u8], ra: usize, sig_b: &[u8], rb: usize) -> u32 {
    let a = &sig_a[ra * ROW_SIG_LEN..(ra + 1) * ROW_SIG_LEN];
    let b = &sig_b[rb * ROW_SIG_LEN..(rb + 1) * ROW_SIG_LEN];
    let mut sum = 0u32;
    for i in 0..ROW_SIG_LEN {
        sum += a[i].abs_diff(b[i]) as u32;
    }
    sum
}

/// 计算两帧指定行在 `[active_left..active_right)` 范围内的每像素 RGB 平均绝对差。
fn compare_row_sad(
    a: &BgraImage,
    ya: usize,
    b: &BgraImage,
    yb: usize,
    active_left: usize,
    active_right: usize,
    x_step: usize,
) -> f32 {
    let wa = a.width as usize;
    let wb = b.width as usize;
    let row_a = ya * wa * 4;
    let row_b = yb * wb * 4;
    let mut sum = 0u64;
    let mut cnt = 0u64;
    let mut x = active_left;
    while x < active_right {
        let ia = row_a + x * 4;
        let ib = row_b + x * 4;
        sum += a.pixels[ia].abs_diff(b.pixels[ib]) as u64;
        sum += a.pixels[ia + 1].abs_diff(b.pixels[ib + 1]) as u64;
        sum += a.pixels[ia + 2].abs_diff(b.pixels[ib + 2]) as u64;
        cnt += 3;
        x += x_step;
    }
    if cnt == 0 {
        0.0
    } else {
        sum as f32 / cnt as f32
    }
}

enum ScrollMatch {
    Down(usize),
    Up(usize),
    None,
}

/// 在动态滚动带 `[dyn_top..dyn_bottom)` 中精确匹配垂直位移（行签名高速粗搜 + Top-K 原像素 SAD/NCC + 周期先验 + 回滚识别）。
fn find_vertical_scroll_delta(
    prev: &BgraImage,
    curr: &BgraImage,
    dyn_top: usize,
    dyn_bottom: usize,
    active_left: usize,
    active_right: usize,
    last_delta: Option<usize>,
) -> ScrollMatch {
    let dyn_h = dyn_bottom - dyn_top;
    let min_overlap = (dyn_h / 5).clamp(24, 64);
    let max_delta = dyn_h.saturating_sub(min_overlap);
    if max_delta < 1 {
        return ScrollMatch::None;
    }

    let sig_prev = build_row_signatures(prev, dyn_top, dyn_bottom, active_left, active_right);
    let sig_curr = build_row_signatures(curr, dyn_top, dyn_bottom, active_left, active_right);

    // 1. 向下滚动粗搜：在行签名上均匀采样 20 行计算 L1 误差。
    let mut candidates: Vec<(usize, f32)> = Vec::with_capacity(max_delta);
    for delta in 1..=max_delta {
        let overlap_h = dyn_h - delta;
        let sample_lines = 20usize.min(overlap_h);
        let row_step = (overlap_h / sample_lines).max(1);
        let mut err_sum = 0u64;
        let mut rows = 0usize;
        let mut r = 0usize;
        while r < overlap_h {
            err_sum += compare_sig_row(&sig_prev, delta + r, &sig_curr, r) as u64;
            rows += 1;
            r += row_step;
        }
        candidates.push((delta, err_sum as f32 / (rows.max(1) * ROW_SIG_LEN) as f32));
    }
    candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    // 挑选非邻域 Top-8 候选（保证周期性多峰都被检查），并补充上一帧步长邻域候选。
    let mut shortlist: Vec<usize> = Vec::with_capacity(12);
    for &(delta, _) in &candidates {
        if shortlist.len() >= 8 {
            break;
        }
        if shortlist.iter().all(|&d| d.abs_diff(delta) > 3) {
            shortlist.push(delta);
        }
    }
    // 同时补充绝对 Top-3（避免精细峰恰好落在邻域内）。
    for &(delta, _) in candidates.iter().take(3) {
        if !shortlist.contains(&delta) {
            shortlist.push(delta);
        }
    }
    if let Some(ld) = last_delta {
        if ld >= 1 && ld <= max_delta && !shortlist.contains(&ld) {
            shortlist.push(ld);
        }
    }

    // 2. 在原像素上做精确 SAD + NCC 验证。
    let mut verified: Vec<(usize, f32)> = Vec::new();
    for delta in shortlist {
        let overlap_h = dyn_h - delta;
        let (mean_sad, ncc) = verify_candidate(
            prev,
            curr,
            dyn_top + delta,
            dyn_top,
            overlap_h,
            active_left,
            active_right,
        );
        if mean_sad <= 14.0 && ncc >= 0.78 {
            verified.push((delta, mean_sad));
        }
    }

    if !verified.is_empty() {
        verified.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let best_sad = verified[0].1;
        // 周期性纹理（等高表格/聊天记录/代码缩进）消歧：若有多个低误差峰接近最优，优先匹配历史滚动步长先验。
        if let Some(ld) = last_delta {
            if let Some(&(chosen, _)) = verified
                .iter()
                .filter(|&&(_, sad)| sad <= best_sad + 1.8)
                .min_by_key(|&&(d, _)| d.abs_diff(ld))
            {
                return ScrollMatch::Down(chosen);
            }
        }
        return ScrollMatch::Down(verified[0].0);
    }

    // 3. 向下未命中时检查是否为向上回滚（避免用户往回滚时误报“滚动过快”）。
    let mut up_best: Option<(usize, f32)> = None;
    for up_delta in 1..=max_delta {
        let overlap_h = dyn_h - up_delta;
        let sample_lines = 16usize.min(overlap_h);
        let row_step = (overlap_h / sample_lines).max(1);
        let mut err_sum = 0u64;
        let mut rows = 0usize;
        let mut r = 0usize;
        while r < overlap_h {
            err_sum += compare_sig_row(&sig_prev, r, &sig_curr, up_delta + r) as u64;
            rows += 1;
            r += row_step;
        }
        let score = err_sum as f32 / (rows.max(1) * ROW_SIG_LEN) as f32;
        if up_best.is_none_or(|(_, s)| score < s) {
            up_best = Some((up_delta, score));
        }
    }
    if let Some((up_delta, _)) = up_best {
        let overlap_h = dyn_h - up_delta;
        let (mean_sad, ncc) = verify_candidate(
            prev,
            curr,
            dyn_top,
            dyn_top + up_delta,
            overlap_h,
            active_left,
            active_right,
        );
        if mean_sad <= 12.0 && ncc >= 0.82 {
            return ScrollMatch::Up(up_delta);
        }
    }

    ScrollMatch::None
}

fn verify_candidate(
    prev: &BgraImage,
    curr: &BgraImage,
    start_a: usize,
    start_b: usize,
    overlap_h: usize,
    active_left: usize,
    active_right: usize,
) -> (f32, f32) {
    let row_step = (overlap_h / 36).max(1);
    let mut full_sad = 0.0_f32;
    let mut cnt = 0usize;
    let mut r = 0usize;
    while r < overlap_h {
        full_sad += compare_row_sad(
            prev,
            start_a + r,
            curr,
            start_b + r,
            active_left,
            active_right,
            2,
        );
        cnt += 1;
        r += row_step;
    }
    let mean_sad = full_sad / cnt.max(1) as f32;
    let ncc = compute_overlap_ncc(
        prev,
        curr,
        start_a,
        start_b,
        overlap_h,
        active_left,
        active_right,
    );
    (mean_sad, ncc)
}

fn compute_overlap_ncc(
    prev: &BgraImage,
    curr: &BgraImage,
    start_a: usize,
    start_b: usize,
    overlap_h: usize,
    active_left: usize,
    active_right: usize,
) -> f32 {
    let wa = prev.width as usize;
    let wb = curr.width as usize;
    let active_w = active_right.saturating_sub(active_left).max(1);
    let row_step = (overlap_h / 24).max(1);
    let x_step = (active_w / 64).max(2);

    let mut sa = 0.0_f64;
    let mut sb = 0.0_f64;
    let mut n = 0usize;
    let mut r = 0usize;
    while r < overlap_h {
        let ya = start_a + r;
        let yb = start_b + r;
        let mut x = active_left;
        while x < active_right {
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
    let mut max_row_var = 0.0_f64;
    let mut r2 = 0usize;
    while r2 < overlap_h {
        let ya = start_a + r2;
        let yb = start_b + r2;
        let mut row_da2 = 0.0_f64;
        let mut row_n = 0usize;
        let mut x = active_left;
        while x < active_right {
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
            row_da2 += va * va;
            row_n += 1;
            x += x_step;
        }
        if row_n > 0 {
            let rv = (row_da2 / row_n as f64).sqrt();
            if rv > max_row_var {
                max_row_var = rv;
            }
        }
        r2 += row_step;
    }
    let std_a = (da2 / n as f64).sqrt();
    let std_b = (db2 / n as f64).sqrt();
    // 纯平无纹理空白区拒绝匹配防误判 delta=1；但对含清晰局部文字/分割线的大留白文档适度放行。
    let has_local_texture = std_a >= 1.1 && std_b >= 1.1 && max_row_var >= 6.5;
    if (std_a < 2.5 || std_b < 2.5) && !has_local_texture {
        return 0.0;
    }
    let denom = (da2 * db2).sqrt();
    if denom <= 1e-6 {
        return 0.0;
    }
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

fn normalize_ocr_line(line: &str) -> String {
    line.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '，' => ',',
            '。' => '.',
            '：' => ':',
            '；' => ';',
            '（' => '(',
            '）' => ')',
            '！' => '!',
            '？' => '?',
            '“' | '”' => '"',
            '‘' | '’' => '\'',
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

/// 计算两行归一化字符串的相似度（Levenshtein 编辑距离比），容忍分块边界的单字/标点微差。
fn ocr_lines_similar(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let na = normalize_ocr_line(a);
    let nb = normalize_ocr_line(b);
    if na == nb {
        return true;
    }
    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    let max_len = ca.len().max(cb.len());
    if max_len < 4 {
        return false;
    }
    if ca.len().abs_diff(cb.len()) * 5 > max_len {
        return false;
    }
    let mut prev: Vec<usize> = (0..=cb.len()).collect();
    let mut curr = vec![0usize; cb.len() + 1];
    for (i, &ch_a) in ca.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &ch_b) in cb.iter().enumerate() {
            let cost = usize::from(ch_a != ch_b);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[cb.len()];
    (max_len - dist) as f32 / max_len as f32 >= 0.85
}

/// 将分块 OCR 提取的文本按重叠边界行（精确匹配优先 + 近似行容错去重）拼接为干净全文。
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
        // 查找前一块尾部与当前块头部的最长连续重叠行（最多比对 10 行，先精确再近似）。
        let max_k = merged.len().min(lines.len()).min(10);
        let mut overlap_k = 0usize;
        for k in (1..=max_k).rev() {
            if merged[merged.len() - k..] == lines[..k] {
                overlap_k = k;
                break;
            }
        }
        if overlap_k == 0 {
            for k in (1..=max_k).rev() {
                if merged[merged.len() - k..]
                    .iter()
                    .zip(&lines[..k])
                    .all(|(a, b)| ocr_lines_similar(a, b))
                {
                    overlap_k = k;
                    break;
                }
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
    fn test_stitch_detects_scroll_up_and_supports_undo() {
        let page = make_synthetic_long_page(260, 900);
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        let f0 = slice_frame_with_fixed_bars(&page, 0, 260, 0, 0);
        let f1 = slice_frame_with_fixed_bars(&page, 80, 260, 0, 0);
        let f2 = slice_frame_with_fixed_bars(&page, 160, 260, 0, 0);
        let f_back = slice_frame_with_fixed_bars(&page, 100, 260, 0, 0);

        stitcher.push_frame(f0);
        stitcher.push_frame(f1);
        stitcher.push_frame(f2);
        assert_eq!(stitcher.total_height(), 420);
        assert_eq!(
            stitcher.push_frame(f_back),
            StitchFrameOutcome::ScrolledUp { delta_y: 60 }
        );
        assert!(stitcher.can_undo());
        assert!(stitcher.undo_last());
        assert_eq!(stitcher.total_height(), 340);
        assert_eq!(stitcher.frame_count, 2);
    }

    #[test]
    fn test_stitch_handles_delayed_sticky_header_and_dpi_scrollbar() {
        let cfg = ScrollStitchConfig::for_dpi(30_000, 2.0);
        assert_eq!(cfg.ignore_right_scrollbar_px, 40);

        let page = make_synthetic_long_page(320, 900);
        let mut stitcher = ScrollStitcher::new(cfg);
        let f0 = slice_frame_with_fixed_bars(&page, 0, 280, 0, 0);
        let f1 = slice_frame_with_fixed_bars(&page, 70, 280, 0, 0);
        // 第 3~5 帧出现 32px 延迟吸顶栏
        let f2 = slice_frame_with_fixed_bars(&page, 140, 280, 32, 0);
        let f3 = slice_frame_with_fixed_bars(&page, 210, 280, 32, 0);
        let f4 = slice_frame_with_fixed_bars(&page, 280, 280, 32, 0);

        assert_eq!(stitcher.push_frame(f0), StitchFrameOutcome::Initialized);
        assert!(matches!(
            stitcher.push_frame(f1),
            StitchFrameOutcome::Appended { delta_y: 70, .. }
        ));
        assert!(matches!(
            stitcher.push_frame(f2),
            StitchFrameOutcome::Appended { .. }
        ));
        assert!(matches!(
            stitcher.push_frame(f3),
            StitchFrameOutcome::Appended { delta_y: 70, .. }
        ));
        assert!(matches!(
            stitcher.push_frame(f4),
            StitchFrameOutcome::Appended { delta_y: 70, .. }
        ));
        assert!(stitcher.sticky_header_h >= 30);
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

        // 近似行去重：分块边缘标点全半角或单字空格抖动也能准确合并
        let fuzzy = merge_chunked_ocr_text(&[
            "第一段内容\nLumiPin 滚动长截图支持自动拼接，测试一下！".to_string(),
            "LumiPin滚动长截图支持自动拼接,测试一下!\n第二段内容".to_string(),
        ]);
        assert_eq!(
            fuzzy,
            "第一段内容\nLumiPin 滚动长截图支持自动拼接，测试一下！\n第二段内容"
        );
    }

    #[test]
    fn test_stitch_footer_shrink_does_not_duplicate_rows() {
        let page = make_synthetic_long_page(200, 700);
        let view_h = 260;
        let header_h = 20;
        let footer_h = 24;

        let mut f0 = slice_frame_with_fixed_bars(&page, 0, view_h, header_h, footer_h);
        let mut f1 = slice_frame_with_fixed_bars(&page, 60, view_h, header_h, footer_h);
        let row_bytes = (200 * 4) as usize;
        for y in (view_h - 60)..(view_h - footer_h) {
            let off = (y as usize) * row_bytes;
            f0.pixels[off..off + row_bytes].fill(250);
            f1.pixels[off..off + row_bytes].fill(250);
        }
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

    #[test]
    fn test_live_thumbnail_and_vertical_crop() {
        let page = make_synthetic_long_page(320, 600);
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        stitcher.push_frame(slice_frame_with_fixed_bars(&page, 0, 240, 0, 0));
        stitcher.push_frame(slice_frame_with_fixed_bars(&page, 100, 240, 0, 0));
        assert_eq!(stitcher.total_height(), 340);

        let thumb = stitcher.render_live_thumbnail(120, 200).unwrap();
        assert_eq!(thumb.width, 120);
        assert!(thumb.height > 0 && thumb.height <= 200);

        let cropped = stitcher.finalize_cropped(40, 280).unwrap();
        assert_eq!(cropped.width, 320);
        assert_eq!(cropped.height, 240);
    }
}
