//! 滚动长截图纯 Rust 双向高速图像拼接引擎：
//! - 虚拟画布视口追踪（原生支持向下 Append、向上 Prepend 双向无限拼接，以及已拼区内无缝来回滚动）
//! - 倒序顶部缓冲 + 正序底部缓冲，向上/向下扩展均 O(Δy) 零整图搬移
//! - 64 维行特征签名双向对称加速 + 高 DPI 滚动条/左右边栏自适应 + 延迟吸顶隔离 + 双向撤销 + 零拷贝实时预览 + 近似行分块 OCR 去重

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
    /// 向下滚动并向长图底部追加了新内容。
    Appended { delta_y: u32, total_height: u32 },
    /// 向上滚动并向长图顶部前置了新内容。
    Prepended { delta_y: u32, total_height: u32 },
    /// 在已拼接画布范围内回滚或来回浏览（已同步更新锚点，继续越界即可无缝续拼）。
    MovedInCanvas { total_height: u32 },
    NoChange,
    ScrolledTooFast,
    ReachedHeightLimit { total_height: u32 },
}

struct UndoEntry {
    was_first_split: bool,
    prev_top_height: u32,
    prev_bottom_height: u32,
    prev_viewport_dyn_y: u32,
    /// 操作前坐标系中被接缝覆写的动态行备份 `(old_dyn_start, bytes)`。
    overwritten_start_dyn: u32,
    overwritten_bytes: Vec<u8>,
    prev_fixed_header_h: u32,
    prev_fixed_footer_h: u32,
    prev_sticky_header_h: u32,
    prev_header_pixels: Vec<u8>,
    prev_latest_footer_pixels: Vec<u8>,
    prev_last_frame: BgraImage,
    prev_last_signed_delta: Option<i32>,
    prev_frame_count: u32,
}

/// 纯 Rust 双向滚动长截图状态机（零 OpenCV 依赖，实时增量双向拼接并隔离固定/延迟吸顶头尾）。
pub struct ScrollStitcher {
    config: ScrollStitchConfig,
    width: u32,
    /// 固定顶栏像素（行 `0 .. fixed_header_h`）。
    header_pixels: Vec<u8>,
    /// 向上扩展的动态正文行（按行倒序存储：越靠长图顶部越在 Vec 末尾，前置扩展 O(Δy) 零搬移）。
    top_rows_rev: Vec<u8>,
    top_height: u32,
    /// 从首帧动态区开始向下扩展的动态正文行（正序存储）。
    bottom_pixels: Vec<u8>,
    bottom_height: u32,
    /// `last_frame` 动态区起点在虚拟动态正文 `[0 .. top_height + bottom_height)` 中的位置。
    viewport_dyn_y: u32,
    last_frame: Option<BgraImage>,
    fixed_header_h: u32,
    fixed_footer_h: u32,
    sticky_header_h: u32,
    sticky_candidate: (usize, u32),
    latest_footer_pixels: Vec<u8>,
    /// 上一次有效位移（向下为正，向上为负），用于周期纹理消歧先验。
    last_signed_delta: Option<i32>,
    undo_stack: VecDeque<UndoEntry>,
    pub frame_count: u32,
}

impl ScrollStitcher {
    pub fn new(config: ScrollStitchConfig) -> Self {
        Self {
            config,
            width: 0,
            header_pixels: Vec::new(),
            top_rows_rev: Vec::new(),
            top_height: 0,
            bottom_pixels: Vec::new(),
            bottom_height: 0,
            viewport_dyn_y: 0,
            last_frame: None,
            fixed_header_h: 0,
            fixed_footer_h: 0,
            sticky_header_h: 0,
            sticky_candidate: (0, 0),
            latest_footer_pixels: Vec::new(),
            last_signed_delta: None,
            undo_stack: VecDeque::new(),
            frame_count: 0,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    fn dyn_total_height(&self) -> u32 {
        self.top_height + self.bottom_height
    }

    pub fn total_height(&self) -> u32 {
        self.fixed_header_h + self.top_height + self.bottom_height + self.fixed_footer_h
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// 撤销最近一次成功追加或前置的帧，无损恢复接缝覆写区域与上一帧锚点。
    pub fn undo_last(&mut self) -> bool {
        let Some(entry) = self.undo_stack.pop_back() else {
            return false;
        };
        let row_bytes = (self.width as usize) * 4;
        if entry.was_first_split {
            self.header_pixels.clear();
            self.top_rows_rev.clear();
            self.top_height = 0;
            self.latest_footer_pixels.clear();
            self.fixed_header_h = 0;
            self.fixed_footer_h = 0;
            self.sticky_header_h = 0;
            self.sticky_candidate = (0, 0);
            self.bottom_height = entry.prev_bottom_height;
            self.bottom_pixels =
                entry.prev_last_frame.pixels[..row_bytes * (self.bottom_height as usize)].to_vec();
            self.viewport_dyn_y = 0;
            self.last_frame = Some(entry.prev_last_frame);
            self.last_signed_delta = entry.prev_last_signed_delta;
            self.frame_count = entry.prev_frame_count;
            return true;
        }

        self.top_height = entry.prev_top_height;
        self.top_rows_rev
            .truncate((self.top_height as usize) * row_bytes);
        self.bottom_height = entry.prev_bottom_height;
        self.bottom_pixels
            .truncate((self.bottom_height as usize) * row_bytes);
        self.viewport_dyn_y = entry.prev_viewport_dyn_y;

        if !entry.overwritten_bytes.is_empty() && row_bytes > 0 {
            let rows = entry.overwritten_bytes.len() / row_bytes;
            for i in 0..rows {
                let dyn_y = entry.overwritten_start_dyn + i as u32;
                let src = &entry.overwritten_bytes[i * row_bytes..(i + 1) * row_bytes];
                self.write_dyn_row(dyn_y, src);
            }
        }

        self.fixed_header_h = entry.prev_fixed_header_h;
        self.fixed_footer_h = entry.prev_fixed_footer_h;
        self.sticky_header_h = entry.prev_sticky_header_h;
        self.sticky_candidate = (0, 0);
        self.header_pixels = entry.prev_header_pixels;
        self.latest_footer_pixels = entry.prev_latest_footer_pixels;
        self.last_frame = Some(entry.prev_last_frame);
        self.last_signed_delta = entry.prev_last_signed_delta;
        self.frame_count = entry.prev_frame_count;
        true
    }

    fn read_dyn_row(&self, dyn_y: u32) -> Option<&[u8]> {
        let row_bytes = (self.width as usize) * 4;
        if row_bytes == 0 {
            return None;
        }
        if dyn_y < self.top_height {
            let rev_idx = (self.top_height - 1 - dyn_y) as usize;
            self.top_rows_rev
                .get(rev_idx * row_bytes..(rev_idx + 1) * row_bytes)
        } else {
            let bot_idx = (dyn_y - self.top_height) as usize;
            self.bottom_pixels
                .get(bot_idx * row_bytes..(bot_idx + 1) * row_bytes)
        }
    }

    fn write_dyn_row(&mut self, dyn_y: u32, src: &[u8]) {
        let row_bytes = (self.width as usize) * 4;
        if row_bytes == 0 || src.len() != row_bytes {
            return;
        }
        if dyn_y < self.top_height {
            let rev_idx = (self.top_height - 1 - dyn_y) as usize;
            let off = rev_idx * row_bytes;
            if off + row_bytes <= self.top_rows_rev.len() {
                self.top_rows_rev[off..off + row_bytes].copy_from_slice(src);
            }
        } else {
            let bot_idx = (dyn_y - self.top_height) as usize;
            let off = bot_idx * row_bytes;
            if off + row_bytes <= self.bottom_pixels.len() {
                self.bottom_pixels[off..off + row_bytes].copy_from_slice(src);
            }
        }
    }

    fn snapshot_dyn_range(&self, start_dyn: u32, count: u32) -> Vec<u8> {
        let row_bytes = (self.width as usize) * 4;
        let mut out = Vec::with_capacity((count as usize) * row_bytes);
        for i in 0..count {
            if let Some(row) = self.read_dyn_row(start_dyn + i) {
                out.extend_from_slice(row);
            }
        }
        out
    }

    /// 推入新抓取的选区画面帧并执行双向精确拼接（自动支持向下 Append 与向上 Prepend）。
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
            self.bottom_height = frame.height.min(self.config.max_height_px);
            let row_bytes = (frame.width as usize) * 4;
            self.bottom_pixels = frame.pixels[..row_bytes * (self.bottom_height as usize)].to_vec();
            self.viewport_dyn_y = 0;
            self.last_frame = Some(frame);
            self.frame_count = 1;
            return StitchFrameOutcome::Initialized;
        };

        if frame.width != prev.width || frame.height != prev.height {
            return StitchFrameOutcome::ScrolledTooFast;
        }

        let w = frame.width as usize;
        let h = frame.height as usize;
        let row_bytes = w * 4;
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

        // 自动排除左右固定窄边栏或超宽自定义滚动条（最多各裁 25%，保证有效宽 >= 50%）。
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

        // 2. 在有效动态带内双向对称搜索垂直位移（向下 Down / 向上 Up）。
        let prev_search_bottom = if self.frame_count > 1 && footer_h < self.fixed_footer_h as usize
        {
            h.saturating_sub(self.fixed_footer_h as usize)
        } else {
            dyn_bottom
        };
        let match_bottom = prev_search_bottom.min(dyn_bottom);
        let scroll_match = find_vertical_scroll_delta(
            prev,
            &frame,
            dyn_top,
            match_bottom,
            active_left,
            active_right,
            self.last_signed_delta,
        );
        if matches!(scroll_match, ScrollMatch::None) {
            return StitchFrameOutcome::ScrolledTooFast;
        }

        // 记录变更前快照用于轻量撤销。
        let was_first_split = self.frame_count == 1;
        let prev_top_height = self.top_height;
        let prev_bottom_height = self.bottom_height;
        let prev_viewport_dyn_y = self.viewport_dyn_y;
        let prev_fixed_header_h = self.fixed_header_h;
        let prev_fixed_footer_h = self.fixed_footer_h;
        let prev_sticky_header_h = self.sticky_header_h;
        let prev_header_pixels = self.header_pixels.clone();
        let prev_latest_footer_pixels = self.latest_footer_pixels.clone();
        let prev_last_signed_delta = self.last_signed_delta;
        let prev_frame_count = self.frame_count;

        // 3. 维护固定顶栏/底栏与动态正文边界不变式。
        if self.frame_count == 1 {
            self.fixed_header_h = header_h as u32;
            self.fixed_footer_h = footer_h as u32;
            let full_prev = std::mem::take(&mut self.bottom_pixels);
            self.header_pixels = full_prev[..header_h * row_bytes].to_vec();
            let dyn_end = h.saturating_sub(footer_h);
            self.bottom_pixels = full_prev[header_h * row_bytes..dyn_end * row_bytes].to_vec();
            self.bottom_height = (dyn_end - header_h) as u32;
            self.latest_footer_pixels = full_prev[dyn_end * row_bytes..h * row_bytes].to_vec();
            self.viewport_dyn_y = 0;
        } else {
            // 若固定顶栏收缩，补回多裁的顶部行（仅当视口在顶端时补入 top_rows_rev）。
            let old_header = self.fixed_header_h as usize;
            if header_h < old_header {
                let restore_rows = old_header - header_h;
                if self.viewport_dyn_y == 0 {
                    for y in (header_h..old_header).rev() {
                        self.top_rows_rev
                            .extend_from_slice(&prev.pixels[y * row_bytes..(y + 1) * row_bytes]);
                    }
                    self.top_height += restore_rows as u32;
                }
                self.header_pixels.truncate(header_h * row_bytes);
                self.fixed_header_h = header_h as u32;
            }
            // 若固定底栏收缩（例如首帧底部偶发静止留白），补回 [h-old_footer .. h-footer_h) 至底端。
            let old_footer = self.fixed_footer_h as usize;
            if footer_h < old_footer {
                let restore_start = h - old_footer;
                let restore_end = h - footer_h;
                let restore_rows = restore_end - restore_start;
                let old_dyn_span = h.saturating_sub(self.fixed_header_h as usize + old_footer);
                if (self.viewport_dyn_y as usize) + old_dyn_span == self.dyn_total_height() as usize
                {
                    self.bottom_pixels.extend_from_slice(
                        &prev.pixels[restore_start * row_bytes..restore_end * row_bytes],
                    );
                    self.bottom_height += restore_rows as u32;
                }
                self.fixed_footer_h = footer_h as u32;
            }
        }

        self.sticky_header_h = next_sticky_h as u32;
        self.sticky_candidate = next_sticky_cand;

        let frame_dyn_span = h.saturating_sub(self.fixed_header_h as usize + self.fixed_footer_h as usize);
        let max_dyn = self
            .config
            .max_height_px
            .saturating_sub(self.fixed_header_h + self.fixed_footer_h);

        let mut overwritten_start_dyn = 0u32;
        let mut overwritten_bytes = Vec::new();

        match scroll_match {
            ScrollMatch::Down(delta_y) => {
                if self.fixed_footer_h > 0 {
                    let fh = self.fixed_footer_h as usize;
                    let f_start = (h - fh) * row_bytes;
                    self.latest_footer_pixels = frame.pixels[f_start..h * row_bytes].to_vec();
                } else {
                    self.latest_footer_pixels.clear();
                }

                let new_vp = self.viewport_dyn_y as usize + delta_y;
                let new_end = new_vp + frame_dyn_span;
                let cur_dyn_total = self.dyn_total_height() as usize;

                if new_end > cur_dyn_total {
                    let need_append = new_end - cur_dyn_total;
                    let remaining = max_dyn.saturating_sub(self.dyn_total_height()) as usize;
                    let append_rows = need_append.min(remaining);
                    if append_rows == 0 {
                        return StitchFrameOutcome::ReachedHeightLimit {
                            total_height: self.total_height(),
                        };
                    }

                    let src_start_y = dyn_bottom - need_append;
                    let src_byte_start = src_start_y * row_bytes;
                    let src_byte_end = (src_start_y + append_rows) * row_bytes;
                    let growth = (src_byte_end - src_byte_start)
                        .max(self.bottom_pixels.len() / 4)
                        .min(remaining * row_bytes);
                    if self.bottom_pixels.len() + src_byte_end - src_byte_start
                        > self.bottom_pixels.capacity()
                        && self.bottom_pixels.try_reserve_exact(growth).is_err()
                    {
                        return StitchFrameOutcome::ReachedHeightLimit {
                            total_height: self.total_height(),
                        };
                    }

                    // 接缝覆写：留出顶部六分之一重叠缓冲，用新帧正文覆盖旧帧中下部的悬浮箭头。
                    let overlap = match_bottom.saturating_sub(dyn_top + delta_y);
                    let seam = dyn_top + overlap / 6;
                    if src_start_y > seam {
                        let replace_rows = (src_start_y - seam).min(cur_dyn_total);
                        let dst_start_dyn = (cur_dyn_total - replace_rows) as u32;
                        if !was_first_split {
                            overwritten_start_dyn = dst_start_dyn;
                            overwritten_bytes =
                                self.snapshot_dyn_range(dst_start_dyn, replace_rows as u32);
                        }
                        let src_seam_base = src_start_y - replace_rows;
                        for r in 0..replace_rows {
                            let sy = src_seam_base + r;
                            self.write_dyn_row(
                                dst_start_dyn + r as u32,
                                &frame.pixels[sy * row_bytes..(sy + 1) * row_bytes],
                            );
                        }
                    }

                    self.bottom_pixels
                        .extend_from_slice(&frame.pixels[src_byte_start..src_byte_end]);
                    self.bottom_height += append_rows as u32;
                    self.viewport_dyn_y = (self.dyn_total_height() as usize)
                        .saturating_sub(frame_dyn_span) as u32;

                    self.push_undo(
                        was_first_split,
                        prev_top_height,
                        prev_bottom_height,
                        prev_viewport_dyn_y,
                        overwritten_start_dyn,
                        overwritten_bytes,
                        prev_fixed_header_h,
                        prev_fixed_footer_h,
                        prev_sticky_header_h,
                        prev_header_pixels,
                        prev_latest_footer_pixels,
                        prev_last_signed_delta,
                        prev_frame_count,
                        frame,
                        delta_y as i32,
                    );

                    let total = self.total_height();
                    if total >= self.config.max_height_px {
                        StitchFrameOutcome::ReachedHeightLimit {
                            total_height: total,
                        }
                    } else {
                        StitchFrameOutcome::Appended {
                            delta_y: append_rows as u32,
                            total_height: total,
                        }
                    }
                } else {
                    // 在已拼接画布内向下移动（如刚才往上滚后滚回），持续追踪视口与锚点。
                    self.viewport_dyn_y = new_vp as u32;
                    self.last_frame = Some(frame);
                    self.last_signed_delta = Some(delta_y as i32);
                    StitchFrameOutcome::MovedInCanvas {
                        total_height: self.total_height(),
                    }
                }
            }

            ScrollMatch::Up(delta_y) => {
                let signed_new_vp = self.viewport_dyn_y as i64 - delta_y as i64;
                if signed_new_vp < 0 {
                    let need_prepend = (-signed_new_vp) as usize;
                    let remaining = max_dyn.saturating_sub(self.dyn_total_height()) as usize;
                    let prepend_rows = need_prepend.min(remaining);
                    if prepend_rows == 0 {
                        return StitchFrameOutcome::ReachedHeightLimit {
                            total_height: self.total_height(),
                        };
                    }

                    let growth = (prepend_rows * row_bytes)
                        .max(self.top_rows_rev.len() / 4)
                        .min(remaining * row_bytes);
                    if self.top_rows_rev.len() + prepend_rows * row_bytes
                        > self.top_rows_rev.capacity()
                        && self.top_rows_rev.try_reserve_exact(growth).is_err()
                    {
                        return StitchFrameOutcome::ReachedHeightLimit {
                            total_height: self.total_height(),
                        };
                    }

                    // 向上滚对称接缝覆写：保留底部六分之一重叠缓冲，用新帧正文覆盖旧帧中上部悬浮控件。
                    let overlap = match_bottom.saturating_sub(dyn_top + delta_y);
                    let src_new_start = dyn_top;
                    let src_overlap_start = dyn_top + need_prepend;
                    let seam_end_in_curr =
                        (dyn_top + delta_y + (overlap * 5) / 6).min(match_bottom);
                    if seam_end_in_curr > src_overlap_start {
                        let replace_rows =
                            (seam_end_in_curr - src_overlap_start).min(self.dyn_total_height() as usize);
                        if !was_first_split {
                            overwritten_start_dyn = 0;
                            overwritten_bytes = self.snapshot_dyn_range(0, replace_rows as u32);
                        }
                        for r in 0..replace_rows {
                            let sy = src_overlap_start + r;
                            self.write_dyn_row(
                                r as u32,
                                &frame.pixels[sy * row_bytes..(sy + 1) * row_bytes],
                            );
                        }
                    }

                    // 倒序将新露出的顶部行追加到 top_rows_rev 末尾（O(prepend_rows) 零整图搬移）。
                    // 若受高度上限截断，保留离旧顶最近的 prepend_rows 行确保无缝连续。
                    let copy_start = src_new_start + (need_prepend - prepend_rows);
                    let copy_end = src_new_start + need_prepend;
                    for sy in (copy_start..copy_end).rev() {
                        self.top_rows_rev.extend_from_slice(
                            &frame.pixels[sy * row_bytes..(sy + 1) * row_bytes],
                        );
                    }
                    self.top_height += prepend_rows as u32;
                    self.viewport_dyn_y = 0;

                    if self.fixed_header_h > 0 {
                        let hh = self.fixed_header_h as usize;
                        self.header_pixels = frame.pixels[..hh * row_bytes].to_vec();
                    }

                    self.push_undo(
                        was_first_split,
                        prev_top_height,
                        prev_bottom_height,
                        prev_viewport_dyn_y,
                        overwritten_start_dyn,
                        overwritten_bytes,
                        prev_fixed_header_h,
                        prev_fixed_footer_h,
                        prev_sticky_header_h,
                        prev_header_pixels,
                        prev_latest_footer_pixels,
                        prev_last_signed_delta,
                        prev_frame_count,
                        frame,
                        -(delta_y as i32),
                    );

                    let total = self.total_height();
                    if total >= self.config.max_height_px {
                        StitchFrameOutcome::ReachedHeightLimit {
                            total_height: total,
                        }
                    } else {
                        StitchFrameOutcome::Prepended {
                            delta_y: prepend_rows as u32,
                            total_height: total,
                        }
                    }
                } else {
                    // 在已拼接画布内向上回滚，持续追踪视口与 last_frame（继续往上越过顶部即可自动向上拼接）。
                    self.viewport_dyn_y = signed_new_vp as u32;
                    self.last_frame = Some(frame);
                    self.last_signed_delta = Some(-(delta_y as i32));
                    StitchFrameOutcome::MovedInCanvas {
                        total_height: self.total_height(),
                    }
                }
            }

            ScrollMatch::None => unreachable!(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_undo(
        &mut self,
        was_first_split: bool,
        prev_top_height: u32,
        prev_bottom_height: u32,
        prev_viewport_dyn_y: u32,
        overwritten_start_dyn: u32,
        overwritten_bytes: Vec<u8>,
        prev_fixed_header_h: u32,
        prev_fixed_footer_h: u32,
        prev_sticky_header_h: u32,
        prev_header_pixels: Vec<u8>,
        prev_latest_footer_pixels: Vec<u8>,
        prev_last_signed_delta: Option<i32>,
        prev_frame_count: u32,
        new_frame: BgraImage,
        signed_delta: i32,
    ) {
        if let Some(prev_owned) = self.last_frame.replace(new_frame) {
            if self.undo_stack.len() >= MAX_UNDO_STEPS {
                self.undo_stack.pop_front();
            }
            self.undo_stack.push_back(UndoEntry {
                was_first_split,
                prev_top_height,
                prev_bottom_height,
                prev_viewport_dyn_y,
                overwritten_start_dyn,
                overwritten_bytes,
                prev_fixed_header_h,
                prev_fixed_footer_h,
                prev_sticky_header_h,
                prev_header_pixels,
                prev_latest_footer_pixels,
                prev_last_frame: prev_owned,
                prev_last_signed_delta,
                prev_frame_count,
            });
        }
        self.last_signed_delta = Some(signed_delta);
        self.frame_count += 1;
    }

    /// 零拷贝访问虚拟长图中的指定行像素切片（自动拼接 header + top + bottom + footer）。
    fn row_slice(&self, y: u32) -> Option<&[u8]> {
        let row_bytes = (self.width as usize) * 4;
        if row_bytes == 0 {
            return None;
        }
        if y < self.fixed_header_h {
            let off = (y as usize) * row_bytes;
            return self.header_pixels.get(off..off + row_bytes);
        }
        let dyn_y = y - self.fixed_header_h;
        let dyn_h = self.dyn_total_height();
        if dyn_y < dyn_h {
            return self.read_dyn_row(dyn_y);
        }
        let fy = dyn_y - dyn_h;
        let off = (fy as usize) * row_bytes;
        self.latest_footer_pixels.get(off..off + row_bytes)
    }

    /// 零整图拷贝渲染实时缩略图（`anchor_top == false` 锚定最新底部，`anchor_top == true` 锚定最新顶部）。
    pub fn render_live_thumbnail_anchored(
        &self,
        thumb_w: u32,
        max_thumb_h: u32,
        anchor_top: bool,
    ) -> Option<BgraImage> {
        let total_h = self.total_height();
        if self.width == 0 || total_h == 0 || thumb_w == 0 || max_thumb_h == 0 {
            return None;
        }
        let scale = thumb_w as f32 / self.width as f32;
        let scaled_total_h = ((total_h as f32) * scale).ceil().max(1.0) as u32;
        let out_h = scaled_total_h.min(max_thumb_h);
        let src_span_h = (out_h as f32 / scale).min(total_h as f32);
        let src_start_y = if anchor_top {
            0.0
        } else {
            (total_h as f32 - src_span_h).max(0.0)
        };
        self.render_preview_viewport(thumb_w, out_h, src_start_y, src_span_h)
    }

    /// 零整图拷贝渲染实时缩略图（默认展示最新底部区域）。
    pub fn render_live_thumbnail(&self, thumb_w: u32, max_thumb_h: u32) -> Option<BgraImage> {
        self.render_live_thumbnail_anchored(thumb_w, max_thumb_h, false)
    }

    /// 零整图拷贝渲染预览视口 BGRA 位图（直接采样，不复制整张长图）。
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

    /// 结束滚屏并输出完整无损长图，同时释放内部缓冲。
    pub fn take_final(&mut self) -> Option<BgraImage> {
        let out = self.finalize();
        *self = Self::new(self.config);
        out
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

/// 为图像每行在 `[active_left..active_right)` 内构建 64 维紧凑亮度签名。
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollMatch {
    Down(usize),
    Up(usize),
    None,
}

/// 在单方向上执行行签名粗搜 + 原像素精确 SAD/NCC 校验，返回最优 `(delta, mean_sad)`。
#[allow(clippy::too_many_arguments)]
fn search_one_direction(
    prev: &BgraImage,
    curr: &BgraImage,
    sig_prev: &[u8],
    sig_curr: &[u8],
    dyn_top: usize,
    dyn_h: usize,
    max_delta: usize,
    active_left: usize,
    active_right: usize,
    downward: bool,
    prior_mag: Option<usize>,
) -> Option<(usize, f32)> {
    let mut candidates: Vec<(usize, f32)> = Vec::with_capacity(max_delta);
    for delta in 1..=max_delta {
        let overlap_h = dyn_h - delta;
        let sample_lines = 20usize.min(overlap_h);
        let row_step = (overlap_h / sample_lines).max(1);
        let mut err_sum = 0u64;
        let mut rows = 0usize;
        let mut r = 0usize;
        while r < overlap_h {
            let e = if downward {
                compare_sig_row(sig_prev, delta + r, sig_curr, r)
            } else {
                compare_sig_row(sig_prev, r, sig_curr, delta + r)
            };
            err_sum += e as u64;
            rows += 1;
            r += row_step;
        }
        candidates.push((delta, err_sum as f32 / (rows.max(1) * ROW_SIG_LEN) as f32));
    }
    candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut shortlist: Vec<usize> = Vec::with_capacity(12);
    for &(delta, _) in &candidates {
        if shortlist.len() >= 8 {
            break;
        }
        if shortlist.iter().all(|&d| d.abs_diff(delta) > 3) {
            shortlist.push(delta);
        }
    }
    for &(delta, _) in candidates.iter().take(3) {
        if !shortlist.contains(&delta) {
            shortlist.push(delta);
        }
    }
    if let Some(ld) = prior_mag {
        if ld >= 1 && ld <= max_delta && !shortlist.contains(&ld) {
            shortlist.push(ld);
        }
    }

    let mut verified: Vec<(usize, f32)> = Vec::new();
    for delta in shortlist {
        let overlap_h = dyn_h - delta;
        let (start_a, start_b) = if downward {
            (dyn_top + delta, dyn_top)
        } else {
            (dyn_top, dyn_top + delta)
        };
        let (mean_sad, ncc) = verify_candidate(
            prev,
            curr,
            start_a,
            start_b,
            overlap_h,
            active_left,
            active_right,
        );
        if mean_sad <= 14.0 && ncc >= 0.78 {
            verified.push((delta, mean_sad));
        }
    }

    if verified.is_empty() {
        return None;
    }
    verified.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let best_sad = verified[0].1;
    if let Some(ld) = prior_mag {
        if let Some(&chosen) = verified
            .iter()
            .filter(|&&(_, sad)| sad <= best_sad + 1.8)
            .min_by_key(|&&(d, _)| d.abs_diff(ld))
        {
            return Some(chosen);
        }
    }
    Some(verified[0])
}

/// 在动态滚动带 `[dyn_top..dyn_bottom)` 中双向对称匹配垂直位移（Down 与 Up 同等精度择优）。
fn find_vertical_scroll_delta(
    prev: &BgraImage,
    curr: &BgraImage,
    dyn_top: usize,
    dyn_bottom: usize,
    active_left: usize,
    active_right: usize,
    last_signed_delta: Option<i32>,
) -> ScrollMatch {
    let dyn_h = dyn_bottom - dyn_top;
    let min_overlap = (dyn_h / 5).clamp(24, 64);
    let max_delta = dyn_h.saturating_sub(min_overlap);
    if max_delta < 1 {
        return ScrollMatch::None;
    }

    let sig_prev = build_row_signatures(prev, dyn_top, dyn_bottom, active_left, active_right);
    let sig_curr = build_row_signatures(curr, dyn_top, dyn_bottom, active_left, active_right);

    let down_prior = last_signed_delta.filter(|&d| d > 0).map(|d| d as usize);
    let up_prior = last_signed_delta.filter(|&d| d < 0).map(|d| (-d) as usize);

    let down_best = search_one_direction(
        prev,
        curr,
        &sig_prev,
        &sig_curr,
        dyn_top,
        dyn_h,
        max_delta,
        active_left,
        active_right,
        true,
        down_prior,
    );
    let up_best = search_one_direction(
        prev,
        curr,
        &sig_prev,
        &sig_curr,
        dyn_top,
        dyn_h,
        max_delta,
        active_left,
        active_right,
        false,
        up_prior,
    );

    match (down_best, up_best) {
        (Some((dd, dsad)), Some((ud, usad))) => {
            if (dsad - usad).abs() <= 1.2 {
                if last_signed_delta.is_some_and(|d| d < 0) {
                    ScrollMatch::Up(ud)
                } else {
                    ScrollMatch::Down(dd)
                }
            } else if dsad <= usad {
                ScrollMatch::Down(dd)
            } else {
                ScrollMatch::Up(ud)
            }
        }
        (Some((dd, _)), None) => ScrollMatch::Down(dd),
        (None, Some((ud, _))) => ScrollMatch::Up(ud),
        (None, None) => ScrollMatch::None,
    }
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
    fn test_upward_scroll_capture_prepends_exact_pixels_and_supports_undo() {
        // 模拟聊天记录/日志从最底部不断向上滚屏截长图（5 帧连续向上，含固定头尾）
        let page = make_synthetic_long_page(280, 900);
        let view_h = 260;
        let header_h = 24;
        let footer_h = 20;

        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        let offsets = [420, 340, 250, 160, 70];
        assert_eq!(
            stitcher.push_frame(slice_frame_with_fixed_bars(
                &page, offsets[0], view_h, header_h, footer_h
            )),
            StitchFrameOutcome::Initialized
        );
        for (&prev_off, &cur_off) in offsets.iter().zip(offsets.iter().skip(1)) {
            let expected_delta = prev_off - cur_off;
            let out = stitcher.push_frame(slice_frame_with_fixed_bars(
                &page, cur_off, view_h, header_h, footer_h,
            ));
            assert!(
                matches!(out, StitchFrameOutcome::Prepended { delta_y, .. } if delta_y == expected_delta),
                "向上滚动应精准前置 {expected_delta}px，实际: {out:?}"
            );
        }

        let expected = slice_frame_with_fixed_bars(&page, 70, view_h + 350, header_h, footer_h);
        let actual = stitcher.finalize().unwrap();
        assert_eq!(actual.height, expected.height);
        assert_eq!(
            actual
                .pixels
                .iter()
                .zip(&expected.pixels)
                .position(|(a, b)| a != b),
            None,
            "连续向上滚动拼接结果必须与真实长页逐字节一致"
        );

        // 验证撤销最近一次向上前置
        assert!(stitcher.undo_last());
        assert_eq!(stitcher.total_height(), view_h + 260);
    }

    #[test]
    fn test_bidirectional_scroll_never_falsely_triggers_too_fast() {
        // 先向下滚 2 帧，再连续向上回滚超过首帧继续往上扩展，全程不得误报 ScrolledTooFast
        let page = make_synthetic_long_page(260, 900);
        let view_h = 240;
        let mut stitcher = ScrollStitcher::new(ScrollStitchConfig::default());
        stitcher.push_frame(slice_frame_with_fixed_bars(&page, 200, view_h, 0, 0));
        assert!(matches!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 280, view_h, 0, 0)),
            StitchFrameOutcome::Appended { delta_y: 80, .. }
        ));
        assert!(matches!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 360, view_h, 0, 0)),
            StitchFrameOutcome::Appended { delta_y: 80, .. }
        ));
        // 往回滚回已拼接区内，不重复增加高度也不报过快
        assert_eq!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 260, view_h, 0, 0)),
            StitchFrameOutcome::MovedInCanvas {
                total_height: view_h + 160
            }
        );
        assert_eq!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 200, view_h, 0, 0)),
            StitchFrameOutcome::MovedInCanvas {
                total_height: view_h + 160
            }
        );
        // 继续向上滚越过首帧顶部 200 -> 110 -> 30，自动无缝前置拼接
        assert_eq!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 110, view_h, 0, 0)),
            StitchFrameOutcome::Prepended {
                delta_y: 90,
                total_height: view_h + 250
            }
        );
        assert_eq!(
            stitcher.push_frame(slice_frame_with_fixed_bars(&page, 30, view_h, 0, 0)),
            StitchFrameOutcome::Prepended {
                delta_y: 80,
                total_height: view_h + 330
            }
        );

        let expected = slice_frame_with_fixed_bars(&page, 30, view_h + 330, 0, 0);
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
    fn test_stitch_handles_delayed_sticky_header_and_dpi_scrollbar() {
        let cfg = ScrollStitchConfig::for_dpi(30_000, 2.0);
        assert_eq!(cfg.ignore_right_scrollbar_px, 40);

        let page = make_synthetic_long_page(320, 900);
        let mut stitcher = ScrollStitcher::new(cfg);
        let f0 = slice_frame_with_fixed_bars(&page, 0, 280, 0, 0);
        let f1 = slice_frame_with_fixed_bars(&page, 70, 280, 0, 0);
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

        let thumb = stitcher.render_live_thumbnail_anchored(120, 200, true).unwrap();
        assert_eq!(thumb.width, 120);
        assert!(thumb.height > 0 && thumb.height <= 200);

        let cropped = stitcher.finalize_cropped(40, 280).unwrap();
        assert_eq!(cropped.width, 320);
        assert_eq!(cropped.height, 240);
    }
}
