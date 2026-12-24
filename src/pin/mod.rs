//! 贴图（Pin）核心文档模型、几何变换、划词防冲突判定、隐私安全本地预 OCR、剪贴板卡片与恢复历史管理。

pub mod window;

use crate::annotate::AnnotationDoc;
use crate::coords::{PointPx, RectPx};
use crate::ocr::{
    build_selectable_glyphs, extract_selected_text, hit_test_glyph, hit_test_glyph_direct,
    line_span_for_glyph, selected_line_rects, OcrBackend, OcrDocument, OcrSelectableGlyph,
};
use crate::translate::overlay_layout::{build_translation_selectable_glyphs, OverlayBlockLayout};
use crate::win::clipboard::BgraImage;
use crate::win::gpu::{rgba, SharedGpu};
use crate::win::to_wide_null;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_MAP_OPTIONS_READ, D2D1_ROUNDED_RECT, D2D1_UNIT_MODE_PIXELS,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

pub const MIN_PIN_SCALE: f32 = 0.10;
pub const MAX_PIN_SCALE: f32 = 5.00;
pub const MIN_PIN_OPACITY: f32 = 0.15;
pub const MAX_PIN_OPACITY: f32 = 1.00;
pub const MAX_CLOSED_HISTORY: usize = 3;
pub const CLOSED_HISTORY_TTL_SECS: u64 = 600;
pub const MAX_GPU_TEXTURE_DIM: u32 = 16_384;

/// 贴图全局唯一 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PinId(pub u64);

/// 贴图视口与无损几何变换状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PinTransform {
    pub scale: f32,
    pub opacity: f32,
    pub rotation_quarter_turns: u8,
    pub flip_h: bool,
    pub flip_v: bool,
    pub collapsed: bool,
    pub click_through: bool,
    pub shadow_enabled: bool,
    pub topmost: bool,
}

impl Default for PinTransform {
    fn default() -> Self {
        Self {
            scale: 1.0,
            opacity: 1.0,
            rotation_quarter_turns: 0,
            flip_h: false,
            flip_v: false,
            collapsed: false,
            click_through: false,
            shadow_enabled: true,
            topmost: true,
        }
    }
}

impl PinTransform {
    pub fn zoom_by_factor(&mut self, factor: f32) {
        self.scale = (self.scale * factor).clamp(MIN_PIN_SCALE, MAX_PIN_SCALE);
    }

    pub fn adjust_opacity(&mut self, delta: f32) {
        self.opacity = (self.opacity + delta).clamp(MIN_PIN_OPACITY, MAX_PIN_OPACITY);
    }

    pub fn rotate_cw_90(&mut self) {
        self.rotation_quarter_turns = (self.rotation_quarter_turns + 1) % 4;
    }

    pub fn toggle_flip_h(&mut self) {
        self.flip_h = !self.flip_h;
    }

    pub fn toggle_flip_v(&mut self) {
        self.flip_v = !self.flip_v;
    }

    /// 旋转后视图宽和高（未乘以 `scale`）。
    pub fn oriented_size(self, orig_w: u32, orig_h: u32) -> (u32, u32) {
        if self.rotation_quarter_turns % 2 == 1 {
            (orig_h, orig_w)
        } else {
            (orig_w, orig_h)
        }
    }

    /// 将贴图窗口客户区局部像素点反变换回原始底图坐标（支持任意缩放/旋转/翻转）。
    pub fn view_to_base_px(self, vx: f32, vy: f32, orig_w: u32, orig_h: u32) -> (f32, f32) {
        let s = self.scale.max(f32::EPSILON);
        let (ow, oh) = self.oriented_size(orig_w, orig_h);
        let owf = ow.max(1) as f32;
        let ohf = oh.max(1) as f32;

        let mut ux = vx / s;
        let mut uy = vy / s;
        if self.flip_h {
            ux = owf - ux;
        }
        if self.flip_v {
            uy = ohf - uy;
        }
        let w = orig_w.max(1) as f32;
        let h = orig_h.max(1) as f32;
        match self.rotation_quarter_turns % 4 {
            1 => (uy, h - ux),
            2 => (w - ux, h - uy),
            3 => (w - uy, ux),
            _ => (ux, uy),
        }
    }

    /// 将原始底图坐标 `(bx, by)` 正向映射到当前旋转/翻转方向（scale=1.0）下的坐标，与 `view_to_base_px` 严格互逆。
    pub fn base_to_oriented_px(self, bx: f32, by: f32, orig_w: u32, orig_h: u32) -> (f32, f32) {
        let w = orig_w.max(1) as f32;
        let h = orig_h.max(1) as f32;
        let (ow, oh) = self.oriented_size(orig_w, orig_h);
        let (mut ux, mut uy) = match self.rotation_quarter_turns % 4 {
            1 => (h - by, bx),
            2 => (w - bx, h - by),
            3 => (by, w - bx),
            _ => (bx, by),
        };
        if self.flip_h {
            ux = ow.max(1) as f32 - ux;
        }
        if self.flip_v {
            uy = oh.max(1) as f32 - uy;
        }
        (ux, uy)
    }
}

/// 贴图携带的原位翻译语块（支撑无损双层 `Tab` 对比与译图划词复制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinTranslatedBlock {
    pub block_id: usize,
    pub rect_px: RectPx,
    pub original_text: String,
    pub translated_text: String,
}

/// 贴图窗口四边与四角拖拽缩放手柄。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinResizeEdge {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

/// 贴图点击命中区域语义（零冲突判定缩放、划词 vs 拖动窗口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinHitZone {
    DragWindow,
    ResizeWindow(PinResizeEdge),
    SelectText,
    EditAnnotation,
}

/// 单张贴图的完整无损文档状态。
#[derive(Debug, Clone)]
pub struct PinDocument {
    pub id: PinId,
    pub base_image: Arc<BgraImage>,
    pub display_image: Arc<BgraImage>,
    pub annotations: AnnotationDoc,
    pub transform: PinTransform,
    pub screen_pos_px: PointPx,
    pub ocr_doc: Option<OcrDocument>,
    pub ocr_glyphs: Vec<OcrSelectableGlyph>,
    pub translated_blocks: Vec<PinTranslatedBlock>,
    pub trans_glyphs: Vec<OcrSelectableGlyph>,
    pub trans_orientation: PinTransform,
    pub show_translated: bool,
    pub editing_annotations: bool,
    pub text_select_mode: bool,
    pub ocr_sel_range: Option<(usize, usize)>,
    pub trans_sel_range: Option<(usize, usize)>,
    pub selected_ocr_lines: Vec<usize>,
    pub selected_translated_blocks: Vec<usize>,
    /// 超长图定宽滚动阅读模式的视口像素高度（None 表示常规全图适配模式）。
    pub scroll_viewport_h: Option<u32>,
    /// 超长图滚动阅读模式下当前纵向滚动偏移（物理像素）。
    pub scroll_offset_y: f32,
}

impl PinDocument {
    pub fn new(id: PinId, base_image: BgraImage, screen_pos_px: PointPx) -> Self {
        Self::from_shared(id, Arc::new(base_image), screen_pos_px)
    }
    pub fn from_shared(id: PinId, base_image: Arc<BgraImage>, screen_pos_px: PointPx) -> Self {
        let display_image =
            if base_image.width > MAX_GPU_TEXTURE_DIM || base_image.height > MAX_GPU_TEXTURE_DIM {
                Arc::new(base_image.downscale_to_max_dim(MAX_GPU_TEXTURE_DIM))
            } else {
                base_image.clone()
            };
        let initial = Self::scale_limit(&base_image).min(1.);
        Self {
            id,
            base_image,
            display_image,
            annotations: AnnotationDoc::new(),
            transform: PinTransform {
                scale: initial,
                ..Default::default()
            },
            screen_pos_px,
            ocr_doc: None,
            ocr_glyphs: Vec::new(),
            translated_blocks: Vec::new(),
            trans_glyphs: Vec::new(),
            trans_orientation: PinTransform::default(),
            show_translated: false,
            editing_annotations: false,
            text_select_mode: false,
            ocr_sel_range: None,
            trans_sel_range: None,
            selected_ocr_lines: Vec::new(),
            selected_translated_blocks: Vec::new(),
            scroll_viewport_h: None,
            scroll_offset_y: 0.0,
        }
    }

    /// 同步设置 OCR 文档并立即构建逐字自由划选单元。
    pub fn set_ocr_doc(&mut self, doc: Option<OcrDocument>) {
        self.ocr_glyphs = doc
            .as_ref()
            .map(build_selectable_glyphs)
            .unwrap_or_default();
        self.ocr_doc = doc;
        self.ocr_sel_range = None;
        self.selected_ocr_lines.clear();
    }

    /// 同步设置原位译文排版并构建基于 DirectWrite 精确排版的逐字自由划选单元。
    pub fn set_translation_layouts(
        &mut self,
        layouts: &[OverlayBlockLayout],
        orientation: PinTransform,
    ) {
        self.trans_glyphs = build_translation_selectable_glyphs(layouts);
        self.trans_orientation = orientation;
        self.trans_sel_range = None;
        self.selected_translated_blocks.clear();
    }

    /// 清除全部文字划选高亮，返回原先是否存在选区。
    pub fn clear_text_selection(&mut self) -> bool {
        let had = self.ocr_sel_range.is_some()
            || self.trans_sel_range.is_some()
            || !self.selected_ocr_lines.is_empty()
            || !self.selected_translated_blocks.is_empty();
        self.ocr_sel_range = None;
        self.trans_sel_range = None;
        self.selected_ocr_lines.clear();
        self.selected_translated_blocks.clear();
        had
    }

    /// 判断当前可见层是否存在可供自由划选的文字。
    pub fn has_selectable_text(&self) -> bool {
        if self.show_translated
            && (!self.trans_glyphs.is_empty() || !self.translated_blocks.is_empty())
        {
            true
        } else {
            !self.ocr_glyphs.is_empty()
                || self.ocr_doc.as_ref().is_some_and(|d| !d.lines.is_empty())
        }
    }

    /// 将当前窗口视图坐标 `(vx, vy)` 映射到底图原始物理像素（自动计入超长图滚动偏移）。
    pub fn doc_view_to_base_px(&self, vx: f32, vy: f32) -> (f32, f32) {
        self.transform.view_to_base_px(
            vx,
            vy + self.scroll_offset_y,
            self.base_image.width,
            self.base_image.height,
        )
    }

    fn view_to_ocr_point(&self, vx: f32, vy: f32) -> PointPx {
        let (bx, by) = self.doc_view_to_base_px(vx, vy);
        PointPx::new(bx.round() as i32, by.round() as i32)
    }

    fn view_to_trans_point(&self, vx: f32, vy: f32) -> PointPx {
        let (bx, by) = self.doc_view_to_base_px(vx, vy);
        let (ox, oy) = self.trans_orientation.base_to_oriented_px(
            bx,
            by,
            self.base_image.width,
            self.base_image.height,
        );
        PointPx::new(ox.round() as i32, oy.round() as i32)
    }

    /// 将交换链限制在 8192 像素、约 1600 万像素以内，原图导出不受影响。
    fn scale_limit(img: &BgraImage) -> f32 {
        let edge = img.width.max(img.height).max(1) as f32;
        let area = img.width.max(1) as f32 * img.height.max(1) as f32;
        MAX_PIN_SCALE
            .min(8192. / edge)
            .min((16_777_216. / area).sqrt())
    }
    pub fn constrain_scale(&mut self) {
        let limit = Self::scale_limit(&self.base_image);
        let min = MIN_PIN_SCALE
            .min(320. / self.base_image.width.max(self.base_image.height).max(1) as f32);
        self.transform.scale = self.transform.scale.clamp(min, limit);
        self.clamp_scroll_offset();
    }

    /// 完整缩放后的文档内容像素尺寸（不含视口高度裁剪）。
    pub fn content_pixel_size(&self) -> (u32, u32) {
        let (ow, oh) = self
            .transform
            .oriented_size(self.base_image.width, self.base_image.height);
        let s = self
            .transform
            .scale
            .min(Self::scale_limit(&self.base_image));
        let w = ((ow as f32) * s).round().max(32.0) as u32;
        let h = ((oh as f32) * s).round().max(32.0) as u32;
        (w, h)
    }

    pub fn max_scroll_y(&self) -> f32 {
        let Some(vh) = self.scroll_viewport_h else {
            return 0.0;
        };
        let (_, ch) = self.content_pixel_size();
        (ch as f32 - vh as f32).max(0.0)
    }

    pub fn is_scroll_reading(&self) -> bool {
        !self.transform.collapsed && self.max_scroll_y() > 1.0
    }

    pub fn clamp_scroll_offset(&mut self) {
        self.scroll_offset_y = self.scroll_offset_y.clamp(0.0, self.max_scroll_y());
    }

    pub fn scroll_by(&mut self, dy_px: f32) {
        self.scroll_offset_y = (self.scroll_offset_y + dy_px).clamp(0.0, self.max_scroll_y());
    }

    pub fn fit_work_area(&mut self, wa: RectPx) {
        let (w, h) = self
            .transform
            .oriented_size(self.base_image.width, self.base_image.height);
        // 真实超长图（宽度可读且竖向显著超屏）启用定宽滚轮阅读模式，避免被压成极细长条。
        let is_tall_long_img = w >= 120
            && (h as i32) > wa.height()
            && (h as f32) >= (w as f32) * 1.8;
        if is_tall_long_img {
            let max_w_scale = (wa.width() as f32 * 0.85) / w.max(1) as f32;
            self.transform.scale = self.transform.scale.min(max_w_scale).min(1.0);
            self.scroll_viewport_h =
                Some(((wa.height() as f32) * 0.84).round().clamp(240.0, wa.height() as f32) as u32);
            self.scroll_offset_y = 0.0;
        } else {
            self.scroll_viewport_h = None;
            self.scroll_offset_y = 0.0;
            self.transform.scale = self
                .transform
                .scale
                .min(wa.width() as f32 / w.max(1) as f32)
                .min(wa.height() as f32 / h.max(1) as f32);
        }
        self.constrain_scale();
        let (w, h) = self.window_pixel_size();
        let p = self.screen_pos_px;
        let r = RectPx::new(p.x, p.y, p.x + w as i32, p.y + h as i32).clamp_within(wa);
        self.screen_pos_px = PointPx::new(r.left, r.top);
    }
    /// 计算当前贴图窗口应呈现的像素宽高（统一以 `base_image` 物理坐标系为基准，折叠态返回 76×76 缩略方块）。
    pub fn window_pixel_size(&self) -> (u32, u32) {
        if self.transform.collapsed {
            return (76, 76);
        }
        let (w, h) = self.content_pixel_size();
        if let Some(vh) = self.scroll_viewport_h {
            (w, h.min(vh.max(64)))
        } else {
            (w, h)
        }
    }

    /// 命中测试贴图窗口四边与四角拖拽缩放热区（折叠态或二次标注态返回 `None`）。
    pub fn hit_test_resize_edge(&self, vx: f32, vy: f32, edge_px: f32) -> Option<PinResizeEdge> {
        if self.transform.collapsed || self.editing_annotations {
            return None;
        }
        let (w, h) = self.window_pixel_size();
        let wf = w as f32;
        let hf = h as f32;
        if vx < -2.0 || vy < -2.0 || vx > wf + 2.0 || vy > hf + 2.0 {
            return None;
        }
        let edge = edge_px.clamp(4.0, 14.0).min(wf * 0.22).min(hf * 0.22);
        if edge < 3.0 {
            return None;
        }
        let corner = (edge * 1.6).min(wf * 0.30).min(hf * 0.30);
        let on_left_c = vx <= corner;
        let on_right_c = vx >= wf - corner;
        let on_top_c = vy <= corner;
        let on_bottom_c = vy >= hf - corner;
        if on_left_c && on_top_c {
            return Some(PinResizeEdge::TopLeft);
        }
        if on_right_c && on_top_c {
            return Some(PinResizeEdge::TopRight);
        }
        if on_right_c && on_bottom_c {
            return Some(PinResizeEdge::BottomRight);
        }
        if on_left_c && on_bottom_c {
            return Some(PinResizeEdge::BottomLeft);
        }
        if vy <= edge {
            return Some(PinResizeEdge::Top);
        }
        if vy >= hf - edge {
            return Some(PinResizeEdge::Bottom);
        }
        if vx <= edge {
            return Some(PinResizeEdge::Left);
        }
        if vx >= wf - edge {
            return Some(PinResizeEdge::Right);
        }
        None
    }

    /// 含四边/四角缩放热区的完整命中判定（`alt_down` 强制拖动窗口）。
    pub fn hit_zone_with_edge(
        &self,
        vx: f32,
        vy: f32,
        alt_down: bool,
        edge_px: f32,
    ) -> PinHitZone {
        if self.transform.collapsed {
            return PinHitZone::DragWindow;
        }
        if self.editing_annotations {
            return PinHitZone::EditAnnotation;
        }
        if alt_down {
            return PinHitZone::DragWindow;
        }
        if let Some(edge) = self.hit_test_resize_edge(vx, vy, edge_px) {
            return PinHitZone::ResizeWindow(edge);
        }
        self.hit_zone(vx, vy, alt_down)
    }

    /// 根据拖拽的边框/角点与屏幕位移 `(dx_px, dy_px)`，按对边/对角锚定计算新的贴图缩放与窗口位置。
    pub fn resize_from_edge(
        &mut self,
        edge: PinResizeEdge,
        start_rect: RectPx,
        start_scale: f32,
        start_viewport_h: Option<u32>,
        dx_px: i32,
        dy_px: i32,
    ) -> (PointPx, u32, u32) {
        let init_w = start_rect.width().max(1) as f32;
        let init_h = start_rect.height().max(1) as f32;

        // 超长图定宽滚动阅读模式下，拖上下边仅调整阅读视口高度，不改变缩放比例。
        if let Some(vh0) = start_viewport_h {
            if matches!(edge, PinResizeEdge::Top | PinResizeEdge::Bottom) {
                let target_h = match edge {
                    PinResizeEdge::Top => (vh0 as i32 - dy_px).max(120) as u32,
                    PinResizeEdge::Bottom => (vh0 as i32 + dy_px).max(120) as u32,
                    _ => vh0,
                };
                self.scroll_viewport_h = Some(target_h);
                self.clamp_scroll_offset();
                let (new_w, new_h) = self.window_pixel_size();
                let new_y = if edge == PinResizeEdge::Top {
                    start_rect.bottom - new_h as i32
                } else {
                    start_rect.top
                };
                self.screen_pos_px = PointPx::new(start_rect.left, new_y);
                return (self.screen_pos_px, new_w, new_h);
            }
        }

        let ratio = match edge {
            PinResizeEdge::Left => (init_w - dx_px as f32) / init_w,
            PinResizeEdge::Right => (init_w + dx_px as f32) / init_w,
            PinResizeEdge::Top => (init_h - dy_px as f32) / init_h,
            PinResizeEdge::Bottom => (init_h + dy_px as f32) / init_h,
            PinResizeEdge::TopLeft => {
                ((init_w - dx_px as f32) / init_w).max((init_h - dy_px as f32) / init_h)
            }
            PinResizeEdge::TopRight => {
                ((init_w + dx_px as f32) / init_w).max((init_h - dy_px as f32) / init_h)
            }
            PinResizeEdge::BottomRight => {
                ((init_w + dx_px as f32) / init_w).max((init_h + dy_px as f32) / init_h)
            }
            PinResizeEdge::BottomLeft => {
                ((init_w - dx_px as f32) / init_w).max((init_h + dy_px as f32) / init_h)
            }
        };
        self.transform.scale = start_scale * ratio.max(0.05);
        self.constrain_scale();
        let (new_w, new_h) = self.window_pixel_size();
        let new_x = match edge {
            PinResizeEdge::TopLeft | PinResizeEdge::Left | PinResizeEdge::BottomLeft => {
                start_rect.right - new_w as i32
            }
            PinResizeEdge::Top | PinResizeEdge::Bottom => {
                start_rect.left + (start_rect.width() - new_w as i32) / 2
            }
            PinResizeEdge::TopRight | PinResizeEdge::Right | PinResizeEdge::BottomRight => {
                start_rect.left
            }
        };
        let new_y = match edge {
            PinResizeEdge::TopLeft | PinResizeEdge::Top | PinResizeEdge::TopRight => {
                start_rect.bottom - new_h as i32
            }
            PinResizeEdge::Left | PinResizeEdge::Right => {
                start_rect.top + (start_rect.height() - new_h as i32) / 2
            }
            PinResizeEdge::BottomLeft | PinResizeEdge::Bottom | PinResizeEdge::BottomRight => {
                start_rect.top
            }
        };
        self.screen_pos_px = PointPx::new(new_x, new_y);
        (self.screen_pos_px, new_w, new_h)
    }

    /// 判定在贴图视图坐标 `(vx, vy)` 按下左键时的行为（`alt_down` 强制拖动窗口）。
    pub fn hit_zone(&self, vx: f32, vy: f32, alt_down: bool) -> PinHitZone {
        if self.transform.collapsed {
            return PinHitZone::DragWindow;
        }
        if self.editing_annotations {
            return PinHitZone::EditAnnotation;
        }
        if alt_down {
            return PinHitZone::DragWindow;
        }
        if self.text_select_mode {
            return PinHitZone::SelectText;
        }
        if self.show_translated && !self.trans_glyphs.is_empty() {
            let pt = self.view_to_trans_point(vx, vy);
            if hit_test_glyph_direct(&self.trans_glyphs, pt, 4).is_some() {
                return PinHitZone::SelectText;
            }
            return PinHitZone::DragWindow;
        }
        let pt = self.view_to_ocr_point(vx, vy);
        if self.show_translated && !self.translated_blocks.is_empty() {
            if self
                .translated_blocks
                .iter()
                .any(|b| b.rect_px.contains(pt))
            {
                return PinHitZone::SelectText;
            }
        } else if !self.ocr_glyphs.is_empty() {
            if hit_test_glyph_direct(&self.ocr_glyphs, pt, 4).is_some() {
                return PinHitZone::SelectText;
            }
        } else if let Some(ref ocr) = self.ocr_doc {
            if ocr.lines.iter().any(|l| l.rect_px.contains(pt)) {
                return PinHitZone::SelectText;
            }
        }
        PinHitZone::DragWindow
    }

    /// 在视图坐标 `(vx, vy)` 开始逐字流式自由划选（译图态划选译文字形，原图态划选 OCR 字形）。
    pub fn begin_glyph_selection(&mut self, vx: f32, vy: f32) -> bool {
        self.clear_text_selection();
        if self.show_translated && !self.trans_glyphs.is_empty() {
            let pt = self.view_to_trans_point(vx, vy);
            let hit = hit_test_glyph_direct(&self.trans_glyphs, pt, 4).or_else(|| {
                self.text_select_mode
                    .then(|| hit_test_glyph(&self.trans_glyphs, pt))
                    .flatten()
            });
            if let Some(idx) = hit {
                self.trans_sel_range = Some((idx, idx));
                return true;
            }
            return false;
        }
        if !self.ocr_glyphs.is_empty() {
            let pt = self.view_to_ocr_point(vx, vy);
            let hit = hit_test_glyph_direct(&self.ocr_glyphs, pt, 4).or_else(|| {
                self.text_select_mode
                    .then(|| hit_test_glyph(&self.ocr_glyphs, pt))
                    .flatten()
            });
            if let Some(idx) = hit {
                self.ocr_sel_range = Some((idx, idx));
                return true;
            }
            return false;
        }
        false
    }

    /// 拖拽过程中更新逐字流式自由划选终点，返回选区是否发生变化（避免无变化重绘）。
    pub fn update_glyph_selection(&mut self, vx: f32, vy: f32) -> bool {
        if self.show_translated && !self.trans_glyphs.is_empty() {
            let pt = self.view_to_trans_point(vx, vy);
            let Some(idx) = hit_test_glyph(&self.trans_glyphs, pt) else {
                return false;
            };
            return match self.trans_sel_range {
                Some((_, head)) if head == idx => false,
                Some((anchor, _)) => {
                    self.trans_sel_range = Some((anchor, idx));
                    true
                }
                None => {
                    self.trans_sel_range = Some((idx, idx));
                    true
                }
            };
        }
        if !self.ocr_glyphs.is_empty() {
            let pt = self.view_to_ocr_point(vx, vy);
            let Some(idx) = hit_test_glyph(&self.ocr_glyphs, pt) else {
                return false;
            };
            return match self.ocr_sel_range {
                Some((_, head)) if head == idx => false,
                Some((anchor, _)) => {
                    self.ocr_sel_range = Some((anchor, idx));
                    true
                }
                None => {
                    self.ocr_sel_range = Some((idx, idx));
                    true
                }
            };
        }
        false
    }

    /// 双击视图点时仅在精确命中文字的情况下选中该整行并返回该行文本（空白处返回 `None` 以触发折叠）。
    pub fn select_line_at_view_point(&mut self, vx: f32, vy: f32) -> Option<String> {
        if self.show_translated && !self.trans_glyphs.is_empty() {
            let pt = self.view_to_trans_point(vx, vy);
            let idx = hit_test_glyph_direct(&self.trans_glyphs, pt, 4)?;
            let span = line_span_for_glyph(&self.trans_glyphs, idx)?;
            self.clear_text_selection();
            self.trans_sel_range = Some(span);
            return self.selected_text();
        }
        if !self.ocr_glyphs.is_empty() {
            let pt = self.view_to_ocr_point(vx, vy);
            let idx = hit_test_glyph_direct(&self.ocr_glyphs, pt, 4)?;
            let span = line_span_for_glyph(&self.ocr_glyphs, idx)?;
            self.clear_text_selection();
            self.ocr_sel_range = Some(span);
            return self.selected_text();
        }
        None
    }

    /// 全选当前可见层的全部识别/翻译文字（`Ctrl+A`）。
    pub fn select_all_text(&mut self) -> Option<String> {
        self.clear_text_selection();
        if self.show_translated && !self.trans_glyphs.is_empty() {
            self.trans_sel_range = Some((0, self.trans_glyphs.len() - 1));
            return self.selected_text();
        }
        if self.show_translated && !self.translated_blocks.is_empty() {
            self.selected_translated_blocks = (0..self.translated_blocks.len()).collect();
            return self.selected_text();
        }
        if !self.ocr_glyphs.is_empty() {
            self.ocr_sel_range = Some((0, self.ocr_glyphs.len() - 1));
            return self.selected_text();
        }
        if let Some(ref ocr) = self.ocr_doc {
            if !ocr.lines.is_empty() {
                self.selected_ocr_lines = (0..ocr.lines.len()).collect();
                return self.selected_text();
            }
        }
        None
    }

    /// 按视图矩形框选划词（兼容旧接口；译图态划选译文块，原图态划选 OCR 行）。
    pub fn select_text_in_view_rect(&mut self, vx0: f32, vy0: f32, vx1: f32, vy1: f32) -> usize {
        self.clear_text_selection();

        let (bx0, by0) = self.doc_view_to_base_px(vx0, vy0);
        let (bx1, by1) = self.doc_view_to_base_px(vx1, vy1);
        let sel = RectPx::new(
            bx0.min(bx1).floor() as i32,
            by0.min(by1).floor() as i32,
            bx0.max(bx1).ceil() as i32,
            by0.max(by1).ceil() as i32,
        );

        if self.show_translated && !self.translated_blocks.is_empty() {
            for (i, b) in self.translated_blocks.iter().enumerate() {
                if !b.rect_px.intersect(sel).is_empty() {
                    self.selected_translated_blocks.push(i);
                }
            }
            self.selected_translated_blocks.len()
        } else if let Some(ref ocr) = self.ocr_doc {
            for (i, l) in ocr.lines.iter().enumerate() {
                if !l.rect_px.intersect(sel).is_empty() {
                    self.selected_ocr_lines.push(i);
                }
            }
            self.selected_ocr_lines.len()
        } else {
            0
        }
    }

    /// 提取当前划词选中的文本（所见即所得：译图态复制译文，原图态复制原文；优先逐字自由选区）。
    pub fn selected_text(&self) -> Option<String> {
        if self.show_translated {
            if let Some((a, b)) = self.trans_sel_range {
                let txt = extract_selected_text(&self.trans_glyphs, a, b);
                if !txt.is_empty() {
                    return Some(txt);
                }
            }
            if !self.selected_translated_blocks.is_empty() {
                let joined = self
                    .selected_translated_blocks
                    .iter()
                    .filter_map(|&i| self.translated_blocks.get(i))
                    .map(|b| b.translated_text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                return if joined.is_empty() {
                    None
                } else {
                    Some(joined)
                };
            }
        }
        if let Some((a, b)) = self.ocr_sel_range {
            let txt = extract_selected_text(&self.ocr_glyphs, a, b);
            if !txt.is_empty() {
                return Some(txt);
            }
        }
        if !self.selected_ocr_lines.is_empty() {
            if let Some(ref ocr) = self.ocr_doc {
                let joined = self
                    .selected_ocr_lines
                    .iter()
                    .filter_map(|&i| ocr.lines.get(i))
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                return if joined.is_empty() {
                    None
                } else {
                    Some(joined)
                };
            }
        }
        None
    }

    /// 返回当前划选中的字符数。
    pub fn selected_char_count(&self) -> usize {
        self.selected_text().map_or(0, |s| s.chars().count())
    }

    /// 返回原图逐字选区的连续行高亮矩形列表（位于 `base_image` 坐标系）。
    pub fn active_ocr_selected_rects(&self) -> Vec<RectPx> {
        if let Some((a, b)) = self.ocr_sel_range {
            return selected_line_rects(&self.ocr_glyphs, a, b);
        }
        if !self.selected_ocr_lines.is_empty() {
            if let Some(ref ocr) = self.ocr_doc {
                return self
                    .selected_ocr_lines
                    .iter()
                    .filter_map(|&i| ocr.lines.get(i).map(|l| l.rect_px))
                    .collect();
            }
        }
        Vec::new()
    }

    /// 返回译图逐字选区的连续行高亮矩形列表（位于 `trans_orientation` 排版坐标系）。
    pub fn active_trans_selected_rects(&self) -> Vec<RectPx> {
        if let Some((a, b)) = self.trans_sel_range {
            return selected_line_rects(&self.trans_glyphs, a, b);
        }
        Vec::new()
    }

    /// 切换原图/译图对比（`Tab` 键）。
    pub fn toggle_translated_layer(&mut self) -> bool {
        if self.translated_blocks.is_empty() && self.trans_glyphs.is_empty() {
            return false;
        }
        self.show_translated = !self.show_translated;
        self.clear_text_selection();
        true
    }

    /// 贴图后台自动预 OCR 隐私守卫：强制仅允许本地离线引擎执行，绝不静默上传付费云端 API！
    pub fn run_background_pre_ocr(&mut self, backend: &dyn OcrBackend) -> Result<bool, String> {
        if !backend.is_local_offline() {
            return Ok(false);
        }
        let doc = backend.recognize(
            &self.annotations.recognition_image(&self.base_image),
            "auto",
        )?;
        self.set_ocr_doc(Some(doc));
        Ok(true)
    }
}

/// 最近关闭贴图的轻量内存恢复项（PNG 压缩字节 + 超时自动清理）。
#[derive(Debug, Clone)]
pub struct PinHistoryEntry {
    pub png_bytes: Vec<u8>,
    pending: Option<(PinId, Option<Arc<BgraImage>>)>,
    pub screen_pos_px: PointPx,
    pub closed_at: Instant,
}

/// 贴图关闭历史管理（最多保留 3 张，超过 10 分钟自动回收）。
#[derive(Debug, Default)]
pub struct ClosedPinHistory {
    entries: Vec<PinHistoryEntry>,
}

impl ClosedPinHistory {
    pub fn push(&mut self, png_bytes: Vec<u8>, screen_pos_px: PointPx) {
        self.prune_expired(Duration::from_secs(CLOSED_HISTORY_TTL_SECS));
        if self.entries.len() >= MAX_CLOSED_HISTORY {
            self.entries.remove(0);
        }
        self.entries.push(PinHistoryEntry {
            png_bytes,
            pending: None,
            screen_pos_px,
            closed_at: Instant::now(),
        });
        self.limit_bytes();
    }
    fn limit_bytes(&mut self) {
        while self
            .entries
            .iter()
            .map(|e| {
                e.png_bytes.len()
                    + e.pending
                        .as_ref()
                        .and_then(|(_, img)| img.as_ref())
                        .map_or(0, |img| img.pixels.len())
            })
            .sum::<usize>()
            > 96 * 1024 * 1024
        {
            self.entries.remove(0);
        }
    }
    fn remember(&mut self, id: PinId, img: Arc<BgraImage>, pos: PointPx) {
        self.push(Vec::new(), pos);
        if let Some(last) = self.entries.last_mut() {
            last.pending = Some((id, (img.pixels.len() <= 96 * 1024 * 1024).then_some(img)));
        }
        self.limit_bytes();
    }
    fn compression_failed(&mut self, id: PinId) {
        self.entries
            .retain(|e| !matches!(e.pending,Some((key,None)) if key==id));
    }
    fn compressed(&mut self, id: PinId, bytes: Vec<u8>) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.pending.as_ref().is_some_and(|(key, _)| *key == id))
        {
            if bytes.len() > 96 * 1024 * 1024 {
                self.entries
                    .retain(|e| !matches!(e.pending,Some((key,_)) if key==id));
                return;
            }
            entry.pending = None;
            entry.png_bytes = bytes;
            self.limit_bytes();
        }
    }
    pub fn pop_latest(&mut self) -> Option<PinHistoryEntry> {
        self.prune_expired(Duration::from_secs(CLOSED_HISTORY_TTL_SECS));
        self.entries.pop()
    }

    pub fn prune_expired(&mut self, ttl: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|e| now.duration_since(e.closed_at) <= ttl);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 将剪贴板十六进制色值渲染为精致圆角色卡贴图（Lumina 浅色磨砂卡片风格）。
pub fn render_color_card_image(
    gpu: &SharedGpu,
    hex: &str,
    r: u8,
    g: u8,
    b: u8,
) -> Result<BgraImage, String> {
    render_card_via_d2d(gpu, 220, 116, |dc, dwrite| unsafe {
        let bg = rgba(250, 252, 255, 1.0);
        let border = rgba(15, 23, 42, 0.14);
        let swatch = rgba(r, g, b, 1.0);
        let ink = rgba(15, 23, 42, 1.0);
        let sub = rgba(71, 85, 105, 0.9);
        if let (Ok(bg_b), Ok(bd_b), Ok(sw_b), Ok(ink_b), Ok(sub_b)) = (
            dc.CreateSolidColorBrush(&bg, None),
            dc.CreateSolidColorBrush(&border, None),
            dc.CreateSolidColorBrush(&swatch, None),
            dc.CreateSolidColorBrush(&ink, None),
            dc.CreateSolidColorBrush(&sub, None),
        ) {
            let full = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: 219.5,
                    bottom: 115.5,
                },
                radiusX: 12.0,
                radiusY: 12.0,
            };
            dc.FillRoundedRectangle(&full, &bg_b);
            dc.DrawRoundedRectangle(&full, &bd_b, 1.0, None);

            let sw_rc = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 14.0,
                    top: 14.0,
                    right: 206.0,
                    bottom: 62.0,
                },
                radiusX: 8.0,
                radiusY: 8.0,
            };
            dc.FillRoundedRectangle(&sw_rc, &sw_b);

            let fam = to_wide_null("Cascadia Mono");
            let loc = to_wide_null("en-US");
            if let Ok(fmt) = dwrite.CreateTextFormat(
                PCWSTR(fam.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                16.0,
                PCWSTR(loc.as_ptr()),
            ) {
                let w_hex: Vec<u16> = hex.encode_utf16().collect();
                dc.DrawText(
                    &w_hex,
                    &fmt,
                    &D2D_RECT_F {
                        left: 16.0,
                        top: 70.0,
                        right: 206.0,
                        bottom: 92.0,
                    },
                    &ink_b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            if let Ok(fmt2) = dwrite.CreateTextFormat(
                PCWSTR(fam.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                12.0,
                PCWSTR(loc.as_ptr()),
            ) {
                let rgb_str = format!("RGB({r}, {g}, {b})");
                let w_rgb: Vec<u16> = rgb_str.encode_utf16().collect();
                dc.DrawText(
                    &w_rgb,
                    &fmt2,
                    &D2D_RECT_F {
                        left: 16.0,
                        top: 92.0,
                        right: 206.0,
                        bottom: 110.0,
                    },
                    &sub_b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    })
}

/// 将剪贴板纯文本渲染为高分清晰 Lumina 浅色磨砂卡片贴图。
pub fn render_text_card_image(gpu: &SharedGpu, text: &str) -> Result<BgraImage, String> {
    let clipped: String = text.chars().take(1500).collect();
    let line_count = clipped.lines().count().max(1);
    let est_w = (clipped
        .lines()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(16) as u32
        * 14
        + 40)
        .clamp(220, 640);
    let est_h =
        ((line_count as u32 + (clipped.chars().count() as u32 / 36)) * 24 + 36).clamp(72, 560);

    render_card_via_d2d(gpu, est_w, est_h, |dc, dwrite| unsafe {
        let bg = rgba(250, 252, 255, 1.0);
        let border = rgba(37, 99, 235, 0.24);
        let ink = rgba(15, 23, 42, 1.0);
        if let (Ok(bg_b), Ok(bd_b), Ok(ink_b)) = (
            dc.CreateSolidColorBrush(&bg, None),
            dc.CreateSolidColorBrush(&border, None),
            dc.CreateSolidColorBrush(&ink, None),
        ) {
            let card = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: est_w as f32 - 0.5,
                    bottom: est_h as f32 - 0.5,
                },
                radiusX: 12.0,
                radiusY: 12.0,
            };
            dc.FillRoundedRectangle(&card, &bg_b);
            dc.DrawRoundedRectangle(&card, &bd_b, 1.2, None);

            let fam = to_wide_null("Microsoft YaHei UI");
            let loc = to_wide_null("zh-CN");
            if let Ok(fmt) = dwrite.CreateTextFormat(
                PCWSTR(fam.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                15.0,
                PCWSTR(loc.as_ptr()),
            ) {
                let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                let wide: Vec<u16> = clipped.encode_utf16().collect();
                dc.DrawText(
                    &wide,
                    &fmt,
                    &D2D_RECT_F {
                        left: 16.0,
                        top: 14.0,
                        right: est_w as f32 - 16.0,
                        bottom: est_h as f32 - 14.0,
                    },
                    &ink_b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    })
}

fn render_card_via_d2d<F>(gpu: &SharedGpu, w: u32, h: u32, draw_fn: F) -> Result<BgraImage, String>
where
    F: FnOnce(
        &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
        &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    ),
{
    unsafe {
        let dc = gpu
            .d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| format!("卡片 CreateDeviceContext 失败: {e}"))?;
        dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        dc.SetDpi(96.0, 96.0);
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        let target: ID2D1Bitmap1 = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &props,
            )
            .map_err(|e| format!("创建卡片目标位图失败: {e}"))?;
        dc.SetTarget(&target);
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.0)));
        draw_fn(&dc, &gpu.dwrite_factory);
        dc.EndDraw(None, None)
            .map_err(|e| format!("卡片 EndDraw 失败: {e}"))?;
        dc.SetTarget(None);

        let stage_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let stage: ID2D1Bitmap1 = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &stage_props,
            )
            .map_err(|e| format!("创建卡片回读位图失败: {e}"))?;
        stage
            .CopyFromBitmap(None, &target, None)
            .map_err(|e| format!("CopyFromBitmap 失败: {e}"))?;
        let mapped = stage
            .Map(D2D1_MAP_OPTIONS_READ)
            .map_err(|e| format!("Map 失败: {e}"))?;
        let row_bytes = (w as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * (h as usize)];
        for row in 0..h as usize {
            let src =
                std::slice::from_raw_parts(mapped.bits.add(row * mapped.pitch as usize), row_bytes);
            pixels[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(src);
        }
        let _ = stage.Unmap();
        Ok(BgraImage {
            width: w,
            height: h,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{OcrBlock, OcrLine, OcrWord};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct FakeCloudOcr {
        calls: Arc<AtomicUsize>,
    }

    impl OcrBackend for FakeCloudOcr {
        fn is_local_offline(&self) -> bool {
            false
        }
        fn name(&self) -> &'static str {
            "FakeCloud"
        }
        fn recognize(&self, _img: &BgraImage, _lang: &str) -> Result<OcrDocument, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(OcrDocument::default())
        }
    }

    struct FakeLocalOcr;

    impl OcrBackend for FakeLocalOcr {
        fn is_local_offline(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "FakeLocal"
        }
        fn recognize(&self, _img: &BgraImage, _lang: &str) -> Result<OcrDocument, String> {
            Ok(OcrDocument {
                lines: vec![OcrLine {
                    rect_px: RectPx::new(10, 10, 120, 34),
                    text: "Hello World".to_string(),
                    words: vec![OcrWord {
                        rect_px: RectPx::new(10, 10, 120, 34),
                        text: "Hello World".to_string(),
                    }],
                }],
                blocks: vec![OcrBlock {
                    id: 0,
                    rect_px: RectPx::new(10, 10, 120, 34),
                    text: "Hello World".to_string(),
                    line_indices: vec![0],
                }],
                detected_language: Some("en".to_string()),
            })
        }
    }

    #[test]
    fn test_pin_background_pre_ocr_strictly_blocks_cloud_backend() {
        let mut doc = PinDocument::new(
            PinId(1),
            BgraImage::new_solid(200, 100, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        let cloud_calls = Arc::new(AtomicUsize::new(0));
        let cloud = FakeCloudOcr {
            calls: Arc::clone(&cloud_calls),
        };
        assert!(!doc.run_background_pre_ocr(&cloud).unwrap());
        assert_eq!(
            cloud_calls.load(Ordering::SeqCst),
            0,
            "严禁贴图后台自动预 OCR 静默上传云端 API"
        );

        assert!(doc.run_background_pre_ocr(&FakeLocalOcr).unwrap());
        assert!(doc.ocr_doc.is_some());
    }

    #[test]
    fn test_pin_wysiwyg_text_selection_and_alt_drag_override() {
        let mut doc = PinDocument::new(
            PinId(2),
            BgraImage::new_solid(200, 100, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        doc.run_background_pre_ocr(&FakeLocalOcr).unwrap();
        doc.translated_blocks.push(PinTranslatedBlock {
            block_id: 0,
            rect_px: RectPx::new(10, 10, 120, 34),
            original_text: "Hello World".to_string(),
            translated_text: "你好世界".to_string(),
        });

        assert_eq!(doc.hit_zone(50.0, 20.0, false), PinHitZone::SelectText);
        assert_eq!(doc.hit_zone(180.0, 80.0, false), PinHitZone::DragWindow);
        assert_eq!(doc.hit_zone(50.0, 20.0, true), PinHitZone::DragWindow);

        doc.show_translated = false;
        assert_eq!(doc.select_text_in_view_rect(5.0, 5.0, 130.0, 40.0), 1);
        assert_eq!(doc.selected_text().as_deref(), Some("Hello World"));

        assert!(doc.toggle_translated_layer());
        assert!(doc.show_translated);
        assert_eq!(doc.select_text_in_view_rect(5.0, 5.0, 130.0, 40.0), 1);
        assert_eq!(doc.selected_text().as_deref(), Some("你好世界"));
    }

    #[test]
    fn test_pin_transform_clamping_rotation_inverse_and_history_cap() {
        let mut tf = PinTransform::default();
        tf.zoom_by_factor(100.0);
        assert!((tf.scale - MAX_PIN_SCALE).abs() < 1e-4);
        tf.zoom_by_factor(0.001);
        assert!((tf.scale - MIN_PIN_SCALE).abs() < 1e-4);
        tf.adjust_opacity(-5.0);
        assert!((tf.opacity - MIN_PIN_OPACITY).abs() < 1e-4);

        let mut rot = PinTransform::default();
        rot.rotate_cw_90();
        let (bx, by) = rot.view_to_base_px(99.5, 0.5, 200, 100);
        assert!(bx < 1.5 && by < 1.5, "got ({bx}, {by})");

        let mut hist = ClosedPinHistory::default();
        for i in 0..5 {
            hist.push(vec![i as u8], PointPx::new(i * 10, 0));
        }
        assert_eq!(hist.len(), MAX_CLOSED_HISTORY);
        assert_eq!(hist.pop_latest().unwrap().png_bytes, vec![4]);
    }

    #[test]
    fn long_pin_fits_and_shares_pixels() {
        let mut doc = PinDocument::new(
            PinId(2),
            BgraImage::new_solid(8, 30000, 0, 1, 2, 255),
            PointPx::new(100, 200),
        );
        doc.fit_work_area(RectPx::new(-1920, 0, 0, 1080));
        assert_eq!(doc.window_pixel_size().1, 1080);
        assert!(doc.screen_pos_px.x < 0);
        doc.transform.scale = 5.;
        doc.constrain_scale();
        assert!(doc.window_pixel_size().1 <= 8192);
        let small = PinDocument::new(
            PinId(3),
            BgraImage::new_solid(32, 32, 0, 1, 2, 255),
            PointPx::new(0, 0),
        );
        assert!(Arc::ptr_eq(&small.base_image, &small.display_image));
    }

    #[test]
    fn tall_readable_long_pin_uses_fixed_width_scroll_reading_mode() {
        let mut doc = PinDocument::new(
            PinId(4),
            BgraImage::new_solid(600, 4800, 255, 255, 255, 255),
            PointPx::new(100, 100),
        );
        doc.fit_work_area(RectPx::new(0, 0, 1920, 1040));
        assert!(doc.is_scroll_reading());
        let (w, h) = doc.window_pixel_size();
        assert_eq!(w, 600, "长图贴图应保持清晰可读宽度，不压成细长条");
        assert!((800..=1040).contains(&h));
        assert_eq!(doc.scroll_offset_y, 0.0);
        doc.scroll_by(300.0);
        assert_eq!(doc.scroll_offset_y, 300.0);
        let (_, by) = doc.doc_view_to_base_px(50.0, 20.0);
        assert!((by - 320.0).abs() < 1.5);
    }
    #[test]
    fn test_downscaled_pin_uses_unified_base_coordinate_space() {
        // 模拟超长图降采样：base_image=400x200, display_image=200x100，窗口与划词都应与 base_image 一致
        let mut doc = PinDocument::new(
            PinId(9),
            BgraImage::new_solid(400, 200, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        doc.display_image = BgraImage::new_solid(200, 100, 255, 255, 255, 255).into();
        assert_eq!(doc.window_pixel_size(), (400, 200));
    }

    #[test]
    fn test_pin_transform_base_to_oriented_roundtrip_all_16_poses() {
        let (w, h) = (240u32, 130u32);
        let (bx, by) = (73.5_f32, 41.25_f32);
        for turns in 0..4u8 {
            for flip_h in [false, true] {
                for flip_v in [false, true] {
                    let tf = PinTransform {
                        rotation_quarter_turns: turns,
                        flip_h,
                        flip_v,
                        ..Default::default()
                    };
                    let (ox, oy) = tf.base_to_oriented_px(bx, by, w, h);
                    let (rx, ry) = tf.view_to_base_px(ox, oy, w, h);
                    assert!(
                        (rx - bx).abs() < 1e-4 && (ry - by).abs() < 1e-4,
                        "pose turns={turns} fh={flip_h} fv={flip_v} got ({rx},{ry})"
                    );
                }
            }
        }
    }

    #[test]
    fn test_pin_free_glyph_selection_partial_reverse_multiline_and_double_click() {
        let mut doc = PinDocument::new(
            PinId(10),
            BgraImage::new_solid(360, 160, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        doc.set_ocr_doc(Some(OcrDocument {
            lines: vec![
                OcrLine {
                    rect_px: RectPx::new(20, 20, 180, 44),
                    text: "Hello World".to_string(),
                    words: vec![
                        OcrWord {
                            rect_px: RectPx::new(20, 20, 90, 44),
                            text: "Hello".to_string(),
                        },
                        OcrWord {
                            rect_px: RectPx::new(100, 20, 180, 44),
                            text: "World".to_string(),
                        },
                    ],
                },
                OcrLine {
                    rect_px: RectPx::new(20, 64, 170, 90),
                    text: "你好世界工具".to_string(),
                    words: vec![OcrWord {
                        rect_px: RectPx::new(20, 64, 170, 90),
                        text: "你好世界工具".to_string(),
                    }],
                },
            ],
            blocks: vec![],
            detected_language: Some("zh-Hans".to_string()),
        }));
        assert_eq!(doc.ocr_glyphs.len(), 16);

        // 普通模式下，空白区不抢拖窗；开启自由划选模式后整窗划选；Alt 强制拖窗
        assert_eq!(doc.hit_zone(300.0, 130.0, false), PinHitZone::DragWindow);
        doc.text_select_mode = true;
        assert_eq!(doc.hit_zone(300.0, 130.0, false), PinHitZone::SelectText);
        assert_eq!(doc.hit_zone(300.0, 130.0, true), PinHitZone::DragWindow);
        doc.text_select_mode = false;

        // 1. 行内自由局部划选："World"（正向与反向）
        let w_start = doc.ocr_glyphs[5].rect_px;
        let w_end = doc.ocr_glyphs[9].rect_px;
        assert!(doc.begin_glyph_selection(
            (w_start.left + w_start.right) as f32 * 0.5,
            (w_start.top + w_start.bottom) as f32 * 0.5,
        ));
        assert!(doc.update_glyph_selection(
            (w_end.left + w_end.right) as f32 * 0.5,
            (w_end.top + w_end.bottom) as f32 * 0.5,
        ));
        assert_eq!(doc.selected_text().as_deref(), Some("World"));
        assert_eq!(doc.active_ocr_selected_rects().len(), 1);

        // 反向拖选：从第二行“界”拖到第一行“W”
        let g_jie = doc.ocr_glyphs[13].rect_px;
        assert!(doc.begin_glyph_selection(
            (g_jie.left + g_jie.right) as f32 * 0.5,
            (g_jie.top + g_jie.bottom) as f32 * 0.5,
        ));
        assert!(doc.update_glyph_selection(
            (w_start.left + w_start.right) as f32 * 0.5,
            (w_start.top + w_start.bottom) as f32 * 0.5,
        ));
        assert_eq!(doc.selected_text().as_deref(), Some("World\n你好世界"));
        assert_eq!(doc.active_ocr_selected_rects().len(), 2);

        // 双击第二行某字选中整行；双击空白处返回 None
        assert_eq!(
            doc.select_line_at_view_point(
                (g_jie.left + g_jie.right) as f32 * 0.5,
                (g_jie.top + g_jie.bottom) as f32 * 0.5,
            )
            .as_deref(),
            Some("你好世界工具")
        );
        assert!(doc.select_line_at_view_point(320.0, 140.0).is_none());

        // Ctrl+A 全选全部文字 & 清除选区
        assert_eq!(
            doc.select_all_text().as_deref(),
            Some("Hello World\n你好世界工具")
        );
        assert!(doc.clear_text_selection());
        assert_eq!(doc.selected_text(), None);
    }

    #[test]
    fn test_pin_translated_glyph_selection_with_rotation_and_flip() {
        use crate::translate::overlay_layout::layout_translation_overlay;
        let base = BgraImage::new_solid(320, 160, 255, 255, 255, 255);
        let mut doc = PinDocument::new(PinId(11), base.clone(), PointPx::new(0, 0));
        let blocks = vec![OcrBlock {
            id: 0,
            rect_px: RectPx::new(20, 20, 220, 52),
            text: "Hello World".to_string(),
            line_indices: vec![0],
        }];
        let layouts = layout_translation_overlay(&base, &blocks, &["你好世界工具".to_string()]);
        let orientation = PinTransform {
            rotation_quarter_turns: 1,
            flip_h: true,
            ..Default::default()
        };
        doc.transform = orientation;
        doc.set_translation_layouts(&layouts, orientation);
        doc.show_translated = true;
        assert_eq!(doc.trans_glyphs.len(), 6);

        // 将排版坐标系下的第 2、3 个字（“世界”）映回当前旋转/翻转后的视图坐标，再执行自由划选
        let g_shi = doc.trans_glyphs[2].rect_px;
        let g_jie = doc.trans_glyphs[3].rect_px;
        let (sx, sy) = (
            (g_shi.left + g_shi.right) as f32 * 0.5,
            (g_shi.top + g_shi.bottom) as f32 * 0.5,
        );
        let (ex, ey) = (
            (g_jie.left + g_jie.right) as f32 * 0.5,
            (g_jie.top + g_jie.bottom) as f32 * 0.5,
        );
        // 因 doc.transform == orientation 且 scale=1.0，oriented 坐标即为当前视图坐标
        assert_eq!(doc.hit_zone(sx, sy, false), PinHitZone::SelectText);
        assert!(doc.begin_glyph_selection(sx, sy));
        assert!(doc.update_glyph_selection(ex, ey));
        assert_eq!(doc.selected_text().as_deref(), Some("世界"));
        assert_eq!(doc.active_trans_selected_rects().len(), 1);
    }

    #[test]
    fn test_pin_border_and_corner_drag_resize_anchors_opposite_side() {
        let mut doc = PinDocument::new(
            PinId(99),
            BgraImage::new_solid(200, 100, 0, 0, 0, 255),
            PointPx::new(300, 200),
        );
        // 命中测试：四角优先于四边，中心为拖动窗口
        assert_eq!(
            doc.hit_zone_with_edge(2.0, 2.0, false, 7.0),
            PinHitZone::ResizeWindow(PinResizeEdge::TopLeft)
        );
        assert_eq!(
            doc.hit_zone_with_edge(100.0, 3.0, false, 7.0),
            PinHitZone::ResizeWindow(PinResizeEdge::Top)
        );
        assert_eq!(
            doc.hit_zone_with_edge(197.0, 50.0, false, 7.0),
            PinHitZone::ResizeWindow(PinResizeEdge::Right)
        );
        assert_eq!(
            doc.hit_zone_with_edge(100.0, 50.0, false, 7.0),
            PinHitZone::DragWindow
        );
        // Alt 强制拖动窗口，不触发边框缩放
        assert_eq!(
            doc.hit_zone_with_edge(197.0, 50.0, true, 7.0),
            PinHitZone::DragWindow
        );

        // 拖右下角放大到 2 倍：左上角 (300, 200) 锚定不动
        let start_rect = RectPx::new(300, 200, 500, 300);
        let (pos, w, h) = doc.resize_from_edge(
            PinResizeEdge::BottomRight,
            start_rect,
            1.0,
            None,
            200,
            100,
        );
        assert_eq!(pos, PointPx::new(300, 200));
        assert_eq!((w, h), (400, 200));
        assert!((doc.transform.scale - 2.0).abs() < 0.01);

        // 拖左上角缩小到 1 倍：右下角 (700, 400) 锚定不动
        let start_rect2 = RectPx::new(300, 200, 700, 400);
        let (pos2, w2, h2) = doc.resize_from_edge(
            PinResizeEdge::TopLeft,
            start_rect2,
            2.0,
            None,
            200,
            100,
        );
        assert_eq!((w2, h2), (200, 100));
        assert_eq!(pos2, PointPx::new(500, 300));
    }
}
