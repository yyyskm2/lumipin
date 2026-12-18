//! 非破坏性矢量标注模型、9 类工具、事后选中/拖拽/变形/属性回写与命令式撤销/重做栈。

pub mod mosaic;
pub mod render;

use crate::annotate::mosaic::{
    apply_blur_rect, apply_blur_stroke, apply_mosaic_rect, apply_mosaic_stroke, apply_solid_rect,
    apply_solid_stroke, dist_sq_point_segment, restore_from_base_stroke,
};
use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;

const MAX_UNDO_HISTORY: usize = 64;

/// 标注工具枚举（截屏工具条与贴图二次标注共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationTool {
    Select,
    Rect,
    Ellipse,
    Arrow,
    Polyline,
    Pen,
    Highlighter,
    Mosaic,
    Text,
    StepNumber,
    Eraser,
}

impl AnnotationTool {
    /// 对齐设计文档 `1`–`9` 数字快捷键映射。
    pub fn from_digit_key(digit: u8) -> Option<Self> {
        match digit {
            1 => Some(Self::Rect),
            2 => Some(Self::Ellipse),
            3 => Some(Self::Arrow),
            4 => Some(Self::Pen),
            5 => Some(Self::Highlighter),
            6 => Some(Self::Mosaic),
            7 => Some(Self::Text),
            8 => Some(Self::StepNumber),
            9 => Some(Self::Eraser),
            _ => None,
        }
    }
}

/// 8 个精选常用标注颜色预设（兼容 Lumina 浅/暗背景高辨识度）。
pub const PRESET_COLORS: &[(u8, u8, u8)] = &[
    (239, 68, 68),   // 警示红 #EF4444
    (249, 115, 22),  // 活力橙 #F97316
    (234, 179, 8),   // 荧光黄 #EAB308
    (34, 197, 94),   // 翠绿   #22C55E
    (37, 99, 235),   // 强调蓝 #2563EB
    (168, 85, 247),  // 靛紫   #A855F7
    (15, 23, 42),    // 墨黑   #0F172A
    (255, 255, 255), // 纯白   #FFFFFF
];

/// 马赛克/模糊/安全纯色遮盖样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MosaicMode {
    Pixelate,
    Blur,
    /// 纯色实心遮盖（零原始像素统计残留，防止 AI 图像复原破译）。
    Solid,
}

/// 标注通用视觉样式。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnnotationStyle {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub alpha: f32,
    pub stroke_width: f32,
    pub font_size: f32,
    pub filled: bool,
    pub mosaic_mode: MosaicMode,
    pub mosaic_block: u32,
    pub mosaic_brush: bool,
    pub eraser_radius: f32,
    pub text_backdrop: bool,
}

impl Default for AnnotationStyle {
    fn default() -> Self {
        Self {
            r: 239,
            g: 68,
            b: 68,
            alpha: 1.0,
            stroke_width: 3.5,
            font_size: 20.0,
            filled: false,
            mosaic_mode: MosaicMode::Pixelate,
            mosaic_block: 10,
            mosaic_brush: false,
            eraser_radius: 14.0,
            text_backdrop: true,
        }
    }
}

/// 矢量标注图元几何体（统一采用选区/贴图局部物理像素浮点坐标）。
#[derive(Debug, Clone, PartialEq)]
pub enum AnnotationKind {
    Rect {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Ellipse {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Arrow {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Polyline {
        points: Vec<(f32, f32)>,
    },
    Pen {
        points: Vec<(f32, f32)>,
    },
    Highlighter {
        points: Vec<(f32, f32)>,
    },
    MosaicRect {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    MosaicBrush {
        points: Vec<(f32, f32)>,
        radius: f32,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        with_backdrop: bool,
    },
    StepNumber {
        cx: f32,
        cy: f32,
        number: u32,
        radius: f32,
        tail: Option<(f32, f32)>,
    },
    /// 局部像素级非破坏性橡皮擦笔触（按时间顺序局部切开/擦除此前绘制的标注与打码，支持 Undo/Redo）。
    EraserStroke {
        points: Vec<(f32, f32)>,
        radius: f32,
    },
}

/// 单条独立矢量标注对象。
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationItem {
    pub id: u64,
    pub style: AnnotationStyle,
    pub kind: AnnotationKind,
}

/// 事后二次编辑的控制手柄。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditHandle {
    Move,
    TopLeft,
    TopRight,
    BottomRight,
    BottomLeft,
    StartPoint,
    EndPoint,
}

/// 矢量标注文档（包含图元集合、当前选中态与命令式 Undo/Redo 历史）。
#[derive(Debug, Clone, Default)]
pub struct AnnotationDoc {
    pub items: Vec<AnnotationItem>,
    pub selected_id: Option<u64>,
    next_id: u64,
    undo_stack: Vec<Vec<AnnotationItem>>,
    redo_stack: Vec<Vec<AnnotationItem>>,
}

impl AnnotationDoc {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            selected_id: None,
            next_id: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn record_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.items.clone());
        self.redo_stack.clear();
    }

    /// 计算下一个自增序号气泡编号（始终取当前最高序号 + 1，删除/撤销自动回退）。
    pub fn next_step_number(&self) -> u32 {
        self.items
            .iter()
            .filter_map(|it| match it.kind {
                AnnotationKind::StepNumber { number, .. } => Some(number),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    /// 新增图元并自动记录 Undo 点，返回新图元 ID。
    pub fn push_item(&mut self, style: AnnotationStyle, kind: AnnotationKind) -> u64 {
        self.record_undo();
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(AnnotationItem { id, style, kind });
        self.selected_id = Some(id);
        id
    }

    /// 在交互拖拽移动/变形开始前拍摄一次 Undo 快照。
    pub fn begin_edit_snapshot(&mut self) {
        self.record_undo();
    }

    /// 按 ID 查找图元引用。
    pub fn get_item(&self, id: u64) -> Option<&AnnotationItem> {
        self.items.iter().find(|it| it.id == id)
    }

    /// 按 ID 查找图元可变引用。
    pub fn get_item_mut(&mut self, id: u64) -> Option<&mut AnnotationItem> {
        self.items.iter_mut().find(|it| it.id == id)
    }

    /// 新增局部橡皮擦笔触并压入 Undo 栈（绝不选中橡皮擦自身，也不误删整块标注）。
    pub fn push_eraser_stroke(&mut self, points: Vec<(f32, f32)>, radius: f32) -> Option<u64> {
        if points.is_empty() {
            return None;
        }
        self.record_undo();
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(AnnotationItem {
            id,
            style: AnnotationStyle::default(),
            kind: AnnotationKind::EraserStroke {
                points,
                radius: radius.clamp(4.0, 64.0),
            },
        });
        self.selected_id = None;
        Some(id)
    }

    /// 检查当前文档是否包含局部橡皮擦笔触（无橡皮擦时渲染管线走零开销直绘快路径）。
    pub fn has_eraser_strokes(&self) -> bool {
        self.items
            .iter()
            .any(|it| matches!(it.kind, AnnotationKind::EraserStroke { .. }))
    }

    /// 事后按增量调节当前选中文字图元的字号并记入 Undo 栈。
    pub fn adjust_selected_font_size(&mut self, delta: f32) -> Option<f32> {
        let sel_id = self.selected_id?;
        let cur_size = {
            let item = self.get_item(sel_id)?;
            if !matches!(item.kind, AnnotationKind::Text { .. }) {
                return None;
            }
            item.style.font_size
        };
        let next = (cur_size + delta).clamp(12.0, 120.0);
        if (next - cur_size).abs() < 0.01 {
            return Some(cur_size);
        }
        self.record_undo();
        if let Some(item) = self.get_item_mut(sel_id) {
            item.style.font_size = next;
        }
        Some(next)
    }

    /// 命中测试顶层矢量图元（从后向前，优先命中最新绘制元素；跳过透明橡皮擦笔触）。
    pub fn hit_test(&self, x: f32, y: f32, tol: f32) -> Option<u64> {
        for item in self.items.iter().rev() {
            if matches!(item.kind, AnnotationKind::EraserStroke { .. }) {
                continue;
            }
            if hit_test_item(item, x, y, tol) {
                return Some(item.id);
            }
        }
        None
    }

    /// 命中测试当前选中图元的专属缩放/端点控点。
    pub fn hit_test_selected_handle(&self, x: f32, y: f32, tol: f32) -> Option<EditHandle> {
        let sel_id = self.selected_id?;
        let item = self.get_item(sel_id)?;
        let tol_sq = tol * tol;
        match &item.kind {
            AnnotationKind::Arrow { x0, y0, x1, y1 } => {
                if (x - *x0).powi(2) + (y - *y0).powi(2) <= tol_sq {
                    return Some(EditHandle::StartPoint);
                }
                if (x - *x1).powi(2) + (y - *y1).powi(2) <= tol_sq {
                    return Some(EditHandle::EndPoint);
                }
                None
            }
            AnnotationKind::Rect { .. }
            | AnnotationKind::Ellipse { .. }
            | AnnotationKind::MosaicRect { .. }
            | AnnotationKind::Text { .. } => {
                let (l, t, r, b) = Self::item_bounds(item);
                let corners = [
                    (EditHandle::TopLeft, l, t),
                    (EditHandle::TopRight, r, t),
                    (EditHandle::BottomRight, r, b),
                    (EditHandle::BottomLeft, l, b),
                ];
                for (h, cx, cy) in corners {
                    if (x - cx).powi(2) + (y - cy).powi(2) <= tol_sq {
                        return Some(h);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// 平移指定图元 `(dx, dy)`。
    pub fn translate_item(&mut self, id: u64, dx: f32, dy: f32) -> bool {
        let Some(item) = self.get_item_mut(id) else {
            return false;
        };
        match &mut item.kind {
            AnnotationKind::Rect { x0, y0, x1, y1 }
            | AnnotationKind::Ellipse { x0, y0, x1, y1 }
            | AnnotationKind::Arrow { x0, y0, x1, y1 }
            | AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
                *x0 += dx;
                *y0 += dy;
                *x1 += dx;
                *y1 += dy;
            }
            AnnotationKind::Polyline { points }
            | AnnotationKind::Pen { points }
            | AnnotationKind::Highlighter { points }
            | AnnotationKind::MosaicBrush { points, .. }
            | AnnotationKind::EraserStroke { points, .. } => {
                for p in points.iter_mut() {
                    p.0 += dx;
                    p.1 += dy;
                }
            }
            AnnotationKind::Text { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
            AnnotationKind::StepNumber { cx, cy, tail, .. } => {
                *cx += dx;
                *cy += dy;
                if let Some(t) = tail {
                    t.0 += dx;
                    t.1 += dy;
                }
            }
        }
        true
    }

    /// 拖拽前规范化矩形/椭圆/马赛克框的 `(x0 <= x1, y0 <= y1)`，保障拖拽跨对边时锚点稳定不跳变。
    pub fn normalize_item_geometry(&mut self, id: u64) {
        if let Some(item) = self.get_item_mut(id) {
            match &mut item.kind {
                AnnotationKind::Rect { x0, y0, x1, y1 }
                | AnnotationKind::Ellipse { x0, y0, x1, y1 }
                | AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
                    if *x0 > *x1 {
                        std::mem::swap(x0, x1);
                    }
                    if *y0 > *y1 {
                        std::mem::swap(y0, y1);
                    }
                }
                _ => {}
            }
        }
    }

    /// 通过指定控制手柄实时调整选中图元形状或端点（按固定字段写入，跨对边不互换锁死）。
    pub fn drag_handle(&mut self, id: u64, handle: EditHandle, x: f32, y: f32) -> bool {
        let Some(item) = self.get_item_mut(id) else {
            return false;
        };
        match &mut item.kind {
            AnnotationKind::Arrow { x0, y0, x1, y1 } => match handle {
                EditHandle::StartPoint => {
                    *x0 = x;
                    *y0 = y;
                    true
                }
                EditHandle::EndPoint => {
                    *x1 = x;
                    *y1 = y;
                    true
                }
                _ => false,
            },
            AnnotationKind::Rect { x0, y0, x1, y1 }
            | AnnotationKind::Ellipse { x0, y0, x1, y1 }
            | AnnotationKind::MosaicRect { x0, y0, x1, y1 } => match handle {
                EditHandle::TopLeft => {
                    *x0 = x;
                    *y0 = y;
                    true
                }
                EditHandle::TopRight => {
                    *x1 = x;
                    *y0 = y;
                    true
                }
                EditHandle::BottomRight => {
                    *x1 = x;
                    *y1 = y;
                    true
                }
                EditHandle::BottomLeft => {
                    *x0 = x;
                    *y1 = y;
                    true
                }
                _ => false,
            },
            AnnotationKind::Text { x: tx, y: ty, text, .. } => {
                let (l, t, r, b) = estimate_text_bounds(*tx, *ty, text, item.style.font_size);
                let old_w = (r - l).max(16.0);
                let old_h = (b - t).max(16.0);
                let (anchor_x, anchor_y) = match handle {
                    EditHandle::TopLeft => (r, b),
                    EditHandle::TopRight => (l, b),
                    EditHandle::BottomRight => (l, t),
                    EditHandle::BottomLeft => (r, t),
                    _ => return false,
                };
                let new_w = (x - anchor_x).abs().max(16.0);
                let new_h = (y - anchor_y).abs().max(16.0);
                let scale = (new_w / old_w).max(new_h / old_h);
                let next_fs = (item.style.font_size * scale).clamp(12.0, 120.0);
                item.style.font_size = next_fs;
                let (_, _, nr, nb) = estimate_text_bounds(0.0, 0.0, text, next_fs);
                match handle {
                    EditHandle::TopLeft => {
                        *tx = anchor_x - nr;
                        *ty = anchor_y - nb;
                    }
                    EditHandle::TopRight => {
                        *ty = anchor_y - nb;
                    }
                    EditHandle::BottomLeft => {
                        *tx = anchor_x - nr;
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        }
    }

    /// 事后修改选中图元的颜色/线宽/字号等样式并记入 Undo 栈。
    pub fn update_selected_style(&mut self, new_style: AnnotationStyle) -> bool {
        let Some(sel_id) = self.selected_id else {
            return false;
        };
        if self.get_item(sel_id).is_none() {
            return false;
        }
        self.record_undo();
        if let Some(item) = self.get_item_mut(sel_id) {
            item.style = new_style;
            true
        } else {
            false
        }
    }

    /// 双击已固化文字标注后更新文本内容并记入 Undo 栈（文本为空则删除该项）。
    pub fn update_text_item(&mut self, id: u64, new_text: String) -> bool {
        let exists = self
            .get_item(id)
            .is_some_and(|it| matches!(it.kind, AnnotationKind::Text { .. }));
        if !exists {
            return false;
        }
        self.record_undo();
        if new_text.trim().is_empty() {
            self.items.retain(|it| it.id != id);
            if self.selected_id == Some(id) {
                self.selected_id = None;
            }
            return true;
        }
        if let Some(item) = self.get_item_mut(id) {
            if let AnnotationKind::Text { text, .. } = &mut item.kind {
                *text = new_text;
                return true;
            }
        }
        false
    }

    /// 橡皮擦按坐标移除命中的顶层矢量图元。
    pub fn erase_at(&mut self, x: f32, y: f32, tol: f32) -> bool {
        let Some(hit_id) = self.hit_test(x, y, tol) else {
            return false;
        };
        self.record_undo();
        self.items.retain(|it| it.id != hit_id);
        if self.selected_id == Some(hit_id) {
            self.selected_id = None;
        }
        true
    }

    /// 删除当前选中的图元（Delete / Backspace 快捷键）。
    pub fn delete_selected(&mut self) -> bool {
        let Some(sel_id) = self.selected_id else {
            return false;
        };
        if self.get_item(sel_id).is_none() {
            self.selected_id = None;
            return false;
        }
        self.record_undo();
        self.items.retain(|it| it.id != sel_id);
        self.selected_id = None;
        true
    }

    /// 撤销上一步标注操作（`Ctrl+Z`）。
    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(std::mem::replace(&mut self.items, prev));
        if let Some(sel) = self.selected_id {
            if self.get_item(sel).is_none() {
                self.selected_id = None;
            }
        }
        true
    }

    /// 重做已撤销操作（`Ctrl+Y`），并自动清理失效的悬空 `selected_id`。
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(std::mem::replace(&mut self.items, next));
        if let Some(sel) = self.selected_id {
            if self.get_item(sel).is_none() {
                self.selected_id = None;
            }
        }
        true
    }

    /// 对底图副本按时间顺序应用全部非破坏性马赛克、模糊、纯色安全遮盖与局部橡皮擦还原。
    pub fn apply_mosaics_to_image(&self, base: &BgraImage) -> BgraImage {
        let mut out = base.clone();
        for item in &self.items {
            match &item.kind {
                AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
                    let rc = RectPx::new(
                        x0.min(*x1).floor() as i32,
                        y0.min(*y1).floor() as i32,
                        x0.max(*x1).ceil() as i32,
                        y0.max(*y1).ceil() as i32,
                    );
                    match item.style.mosaic_mode {
                        MosaicMode::Pixelate => {
                            apply_mosaic_rect(&mut out, rc, item.style.mosaic_block);
                        }
                        MosaicMode::Blur => {
                            apply_blur_rect(&mut out, rc, (item.style.mosaic_block / 2).max(2));
                        }
                        MosaicMode::Solid => {
                            apply_solid_rect(&mut out, rc, item.style.r, item.style.g, item.style.b);
                        }
                    }
                }
                AnnotationKind::MosaicBrush { points, radius } => match item.style.mosaic_mode {
                    MosaicMode::Pixelate => {
                        apply_mosaic_stroke(&mut out, points, *radius, item.style.mosaic_block);
                    }
                    MosaicMode::Blur => {
                        apply_blur_stroke(
                            &mut out,
                            points,
                            *radius,
                            (item.style.mosaic_block / 2).max(2),
                        );
                    }
                    MosaicMode::Solid => {
                        apply_solid_stroke(
                            &mut out,
                            points,
                            *radius,
                            item.style.r,
                            item.style.g,
                            item.style.b,
                        );
                    }
                },
                AnnotationKind::EraserStroke { points, radius } => {
                    restore_from_base_stroke(&mut out, base, points, *radius);
                }
                _ => {}
            }
        }
        out
    }

    /// 返回图元外接包围盒 `(x0, y0, x1, y1)`（用于绘制选中虚线框与控点）。
    pub fn item_bounds(item: &AnnotationItem) -> (f32, f32, f32, f32) {
        match &item.kind {
            AnnotationKind::Rect { x0, y0, x1, y1 }
            | AnnotationKind::Ellipse { x0, y0, x1, y1 }
            | AnnotationKind::Arrow { x0, y0, x1, y1 }
            | AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
                (x0.min(*x1), y0.min(*y1), x0.max(*x1), y0.max(*y1))
            }
            AnnotationKind::Polyline { points }
            | AnnotationKind::Pen { points }
            | AnnotationKind::Highlighter { points }
            | AnnotationKind::MosaicBrush { points, .. }
            | AnnotationKind::EraserStroke { points, .. } => {
                if points.is_empty() {
                    return (0.0, 0.0, 0.0, 0.0);
                }
                let mut l = f32::MAX;
                let mut t = f32::MAX;
                let mut r = f32::MIN;
                let mut b = f32::MIN;
                for &(px, py) in points {
                    l = l.min(px);
                    t = t.min(py);
                    r = r.max(px);
                    b = b.max(py);
                }
                (l, t, r, b)
            }
            AnnotationKind::Text { x, y, text, .. } => estimate_text_bounds(*x, *y, text, item.style.font_size),
            AnnotationKind::StepNumber { cx, cy, radius, .. } => {
                (cx - radius, cy - radius, cx + radius, cy + radius)
            }
        }
    }
}

fn estimate_text_bounds(x: f32, y: f32, text: &str, font_size: f32) -> (f32, f32, f32, f32) {
    let lines: Vec<&str> = text.split('\n').collect();
    let max_units = lines
        .iter()
        .map(|l| {
            l.chars()
                .map(|c| if c.is_ascii() { 0.6_f32 } else { 1.05_f32 })
                .sum::<f32>()
        })
        .fold(1.0_f32, f32::max);
    let w = (max_units * font_size + 14.0).max(font_size * 1.5);
    let h = (lines.len().max(1) as f32 * font_size * 1.35 + 10.0).max(font_size * 1.4);
    (x, y, x + w, y + h)
}

fn hit_test_item(item: &AnnotationItem, x: f32, y: f32, tol: f32) -> bool {
    let pad = tol + item.style.stroke_width * 0.5;
    match &item.kind {
        AnnotationKind::Rect { x0, y0, x1, y1 } => {
            let (l, t, r, b) = (x0.min(*x1), y0.min(*y1), x0.max(*x1), y0.max(*y1));
            if item.style.filled {
                x >= l - tol && x <= r + tol && y >= t - tol && y <= b + tol
            } else {
                let outer = x >= l - pad && x <= r + pad && y >= t - pad && y <= b + pad;
                let inner = x > l + pad && x < r - pad && y > t + pad && y < b - pad;
                outer && !inner
            }
        }
        AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
            let (l, t, r, b) = (x0.min(*x1), y0.min(*y1), x0.max(*x1), y0.max(*y1));
            x >= l - tol && x <= r + tol && y >= t - tol && y <= b + tol
        }
        AnnotationKind::Ellipse { x0, y0, x1, y1 } => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = ((x1 - x0).abs() * 0.5).max(1.0);
            let ry = ((y1 - y0).abs() * 0.5).max(1.0);
            let nx = (x - cx) / (rx + pad);
            let ny = (y - cy) / (ry + pad);
            let outer = nx * nx + ny * ny <= 1.0;
            if item.style.filled {
                outer
            } else {
                let irx = (rx - pad).max(0.1);
                let iry = (ry - pad).max(0.1);
                let inx = (x - cx) / irx;
                let iny = (y - cy) / iry;
                let inner = (rx > pad && ry > pad) && (inx * inx + iny * iny < 1.0);
                outer && !inner
            }
        }
        AnnotationKind::Arrow { x0, y0, x1, y1 } => {
            let d_sq = dist_sq_point_segment(x, y, *x0, *y0, *x1, *y1);
            d_sq <= (pad + 4.0).powi(2)
        }
        AnnotationKind::Polyline { points }
        | AnnotationKind::Pen { points }
        | AnnotationKind::Highlighter { points } => {
            let extra = if matches!(item.kind, AnnotationKind::Highlighter { .. }) {
                10.0
            } else {
                pad
            };
            let thr_sq = extra * extra;
            if points.len() == 1 {
                (x - points[0].0).powi(2) + (y - points[0].1).powi(2) <= thr_sq
            } else {
                points
                    .windows(2)
                    .any(|w| dist_sq_point_segment(x, y, w[0].0, w[0].1, w[1].0, w[1].1) <= thr_sq)
            }
        }
        AnnotationKind::MosaicBrush { points, radius } => {
            let thr_sq = (*radius + tol).powi(2);
            if points.len() == 1 {
                (x - points[0].0).powi(2) + (y - points[0].1).powi(2) <= thr_sq
            } else {
                points
                    .windows(2)
                    .any(|w| dist_sq_point_segment(x, y, w[0].0, w[0].1, w[1].0, w[1].1) <= thr_sq)
            }
        }
        AnnotationKind::Text { .. } => {
            let (l, t, r, b) = AnnotationDoc::item_bounds(item);
            x >= l - tol && x <= r + tol && y >= t - tol && y <= b + tol
        }
        AnnotationKind::StepNumber { cx, cy, radius, .. } => {
            (x - cx).powi(2) + (y - cy).powi(2) <= (radius + tol).powi(2)
        }
        AnnotationKind::EraserStroke { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secondary_edit_select_move_resize_restyle_and_undo_redo() {
        let mut doc = AnnotationDoc::new();
        let arrow_id = doc.push_item(
            AnnotationStyle::default(),
            AnnotationKind::Arrow {
                x0: 10.0,
                y0: 20.0,
                x1: 110.0,
                y1: 20.0,
            },
        );
        assert_eq!(doc.hit_test(60.0, 22.0, 6.0), Some(arrow_id));
        doc.selected_id = Some(arrow_id);

        assert_eq!(
            doc.hit_test_selected_handle(110.0, 20.0, 8.0),
            Some(EditHandle::EndPoint)
        );
        doc.begin_edit_snapshot();
        assert!(doc.drag_handle(arrow_id, EditHandle::EndPoint, 200.0, 50.0));
        assert_eq!(
            doc.items[0].kind,
            AnnotationKind::Arrow {
                x0: 10.0,
                y0: 20.0,
                x1: 200.0,
                y1: 50.0
            }
        );

        doc.begin_edit_snapshot();
        assert!(doc.translate_item(arrow_id, 10.0, 5.0));
        assert_eq!(
            doc.items[0].kind,
            AnnotationKind::Arrow {
                x0: 20.0,
                y0: 25.0,
                x1: 210.0,
                y1: 55.0
            }
        );

        let mut blue = AnnotationStyle::default();
        blue.r = 37;
        blue.g = 99;
        blue.b = 235;
        blue.stroke_width = 7.0;
        assert!(doc.update_selected_style(blue));
        assert_eq!(doc.items[0].style.b, 235);

        assert!(doc.undo());
        assert_eq!(doc.items[0].style.r, 239);
        assert!(doc.undo());
        assert!(doc.undo());
        assert_eq!(
            doc.items[0].kind,
            AnnotationKind::Arrow {
                x0: 10.0,
                y0: 20.0,
                x1: 110.0,
                y1: 20.0
            }
        );
        assert!(doc.redo());
        assert_eq!(
            doc.items[0].kind,
            AnnotationKind::Arrow {
                x0: 10.0,
                y0: 20.0,
                x1: 200.0,
                y1: 50.0
            }
        );
    }

    #[test]
    fn test_step_number_auto_increment_and_eraser_recomputes() {
        let mut doc = AnnotationDoc::new();
        assert_eq!(doc.next_step_number(), 1);
        doc.push_item(
            AnnotationStyle::default(),
            AnnotationKind::StepNumber {
                cx: 50.0,
                cy: 50.0,
                number: doc.next_step_number(),
                radius: 14.0,
                tail: None,
            },
        );
        assert_eq!(doc.next_step_number(), 2);
        doc.push_item(
            AnnotationStyle::default(),
            AnnotationKind::StepNumber {
                cx: 120.0,
                cy: 50.0,
                number: doc.next_step_number(),
                radius: 14.0,
                tail: None,
            },
        );
        assert_eq!(doc.next_step_number(), 3);

        assert!(doc.erase_at(122.0, 52.0, 6.0));
        assert_eq!(doc.items.len(), 1);
        assert_eq!(doc.next_step_number(), 2);

        assert!(doc.undo());
        assert_eq!(doc.items.len(), 2);
        assert_eq!(doc.next_step_number(), 3);
    }

    #[test]
    fn test_text_annotation_double_click_reedit() {
        let mut doc = AnnotationDoc::new();
        let tid = doc.push_item(
            AnnotationStyle::default(),
            AnnotationKind::Text {
                x: 40.0,
                y: 60.0,
                text: "旧文本".to_string(),
                with_backdrop: true,
            },
        );
        assert_eq!(doc.hit_test(55.0, 72.0, 6.0), Some(tid));
        assert!(doc.update_text_item(tid, "更新后的中文标注".to_string()));
        if let AnnotationKind::Text { text, .. } = &doc.items[0].kind {
            assert_eq!(text, "更新后的中文标注");
        } else {
            panic!("类型不匹配");
        }
        assert!(doc.undo());
        if let AnnotationKind::Text { text, .. } = &doc.items[0].kind {
            assert_eq!(text, "旧文本");
        }
    }

    #[test]
    fn test_drag_handle_crossing_opposite_edge_stays_stable_and_redo_clears_selection() {
        let mut doc = AnnotationDoc::new();
        let rid = doc.push_item(
            AnnotationStyle::default(),
            AnnotationKind::Rect {
                x0: 20.0,
                y0: 20.0,
                x1: 100.0,
                y1: 80.0,
            },
        );
        // 连续把 TopLeft 拖过右边 x=100 到 150 再到 180：原右边界 x1=100 必须保持不动！
        assert!(doc.drag_handle(rid, EditHandle::TopLeft, 150.0, 40.0));
        assert!(doc.drag_handle(rid, EditHandle::TopLeft, 180.0, 40.0));
        assert_eq!(
            doc.items[0].kind,
            AnnotationKind::Rect {
                x0: 180.0,
                y0: 40.0,
                x1: 100.0,
                y1: 80.0
            }
        );

        // 删除 -> 撤销 -> 选中 -> 重做删除：selected_id 必须清空防悬空
        doc.selected_id = Some(rid);
        assert!(doc.delete_selected());
        assert!(doc.undo());
        doc.selected_id = Some(rid);
        assert!(doc.redo());
        assert_eq!(doc.selected_id, None, "redo 删除后必须清理悬空 selected_id");
    }

    #[test]
    fn test_text_corner_resize_and_font_size_step_with_undo() {
        let mut doc = AnnotationDoc::new();
        let mut style = AnnotationStyle::default();
        style.font_size = 20.0;
        let tid = doc.push_item(
            style,
            AnnotationKind::Text {
                x: 40.0,
                y: 40.0,
                text: "测试文字".to_string(),
                with_backdrop: true,
            },
        );
        doc.selected_id = Some(tid);
        let (_, _, r, b) = AnnotationDoc::item_bounds(&doc.items[0]);
        assert_eq!(
            doc.hit_test_selected_handle(r, b, 8.0),
            Some(EditHandle::BottomRight)
        );
        doc.begin_edit_snapshot();
        assert!(doc.drag_handle(tid, EditHandle::BottomRight, r + 60.0, b + 40.0));
        assert!(
            doc.items[0].style.font_size > 26.0,
            "拖拽文字角点应放大字号，实际={}",
            doc.items[0].style.font_size
        );
        let after_drag = doc.items[0].style.font_size;
        let bumped = doc.adjust_selected_font_size(6.0).unwrap();
        assert!((bumped - (after_drag + 6.0)).abs() < 0.01);
        assert!(doc.undo());
        assert!((doc.items[0].style.font_size - after_drag).abs() < 0.01);
        assert!(doc.undo());
        assert!((doc.items[0].style.font_size - 20.0).abs() < 0.01);
    }

    #[test]
    fn test_eraser_stroke_chronological_split_on_solid_mosaic_and_undo() {
        let base = BgraImage::new_solid(24, 24, 200, 180, 160, 255);
        let mut doc = AnnotationDoc::new();
        let mut s_solid = AnnotationStyle::default();
        s_solid.mosaic_mode = MosaicMode::Solid;
        s_solid.r = 15;
        s_solid.g = 23;
        s_solid.b = 42;
        doc.push_item(
            s_solid,
            AnnotationKind::MosaicRect {
                x0: 2.0,
                y0: 4.0,
                x1: 22.0,
                y1: 20.0,
            },
        );
        doc.push_eraser_stroke(vec![(12.0, 2.0), (12.0, 22.0)], 2.2);
        assert!(doc.has_eraser_strokes());
        let out = doc.apply_mosaics_to_image(&base);
        // 中间被橡皮擦切开露出底图，左右保持纯色打码
        assert_eq!(out.get_rgba(12, 12), Some((200, 180, 160, 255)));
        assert_eq!(out.get_rgba(5, 12), Some((15, 23, 42, 255)));
        assert_eq!(out.get_rgba(19, 12), Some((15, 23, 42, 255)));
        // 撤销橡皮擦，恢复完整打码
        assert!(doc.undo());
        let out_undo = doc.apply_mosaics_to_image(&base);
        assert_eq!(out_undo.get_rgba(12, 12), Some((15, 23, 42, 255)));
    }
}
