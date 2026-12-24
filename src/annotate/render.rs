//! Direct2D 矢量标注统一绘制与离屏无损合成导出（截屏遮罩与贴图窗口共用一套渲染管线）。

use crate::annotate::{AnnotationDoc, AnnotationItem, AnnotationKind, EditHandle, MosaicMode};
use crate::win::clipboard::BgraImage;
use crate::win::gpu::{rgba, SharedGpu};
use crate::win::to_wide_null;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED,
    D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1, ID2D1StrokeStyle,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_DASH,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LINE_JOIN_ROUND, D2D1_MAP_OPTIONS_READ,
    D2D1_PRIMITIVE_BLEND_COPY, D2D1_PRIMITIVE_BLEND_SOURCE_OVER, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_UNIT_MODE_PIXELS,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

/// 将全部非马赛克矢量标注绘制到当前 Direct2D 上下文（兼容无橡皮擦的快路径调用）。
pub fn draw_annotations_d2d(
    dc: &ID2D1DeviceContext,
    d2d_factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    doc: &AnnotationDoc,
    draw_selection_handles: bool,
) {
    let round_stroke = create_round_stroke_style(d2d_factory, false);
    let dash_stroke = create_round_stroke_style(d2d_factory, true);

    for item in &doc.items {
        draw_single_item(dc, d2d_factory, dwrite, item, round_stroke.as_ref());
    }

    if draw_selection_handles {
        if let Some(sel_id) = doc.selected_id {
            if let Some(item) = doc.get_item(sel_id) {
                draw_selection_overlay(dc, item, dash_stroke.as_ref());
            }
        }
    }
}

/// 支持局部像素级橡皮擦（时序切开任意标注而不伤及原图）的分层 Direct2D 标注渲染管线。
/// 无 `EraserStroke` 时自动走零额外位图开销的快路径；存在 `EraserStroke` 时用独立离屏透明标注层以 `D2D1_PRIMITIVE_BLEND_COPY` 精确挖空。
pub fn draw_annotations_d2d_layered(
    dc: &ID2D1DeviceContext,
    gpu: &SharedGpu,
    doc: &AnnotationDoc,
    preview_item: Option<&AnnotationItem>,
    canvas_size_px: Option<(u32, u32)>,
    draw_selection_handles: bool,
) {
    let has_eraser = doc.has_eraser_strokes()
        || preview_item.is_some_and(|p| matches!(p.kind, AnnotationKind::EraserStroke { .. }));
    let dash_stroke = create_round_stroke_style(&gpu.d2d_factory, true);

    if has_eraser {
        if let Some((cw, ch)) = canvas_size_px {
            if cw > 0 && ch > 0 {
                let tile = unsafe { dc.GetMaximumBitmapSize() }.clamp(1, 4096);
                for y in (0..ch).step_by(tile as usize) {
                    for x in (0..cw).step_by(tile as usize) {
                        let w = tile.min(cw - x);
                        let h = tile.min(ch - y);
                        let Some(layer_bmp) = render_annotations_to_transparent_layer(
                            gpu,
                            (x, y),
                            w,
                            h,
                            doc,
                            preview_item,
                        ) else {
                            // 不可退回忽略橡皮笔迹的直绘路径。
                            return;
                        };
                        let dst = D2D_RECT_F {
                            left: x as f32,
                            top: y as f32,
                            right: (x + w) as f32,
                            bottom: (y + h) as f32,
                        };
                        unsafe {
                            dc.DrawBitmap(
                                &layer_bmp,
                                Some(&dst),
                                1.,
                                D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                        }
                    }
                }
                {
                    if let Some(prev) = preview_item {
                        draw_preview_overlay_guides(dc, prev, dash_stroke.as_ref());
                    }
                    if draw_selection_handles {
                        if let Some(sel_id) = doc.selected_id {
                            if let Some(item) = doc.get_item(sel_id) {
                                draw_selection_overlay(dc, item, dash_stroke.as_ref());
                            }
                        }
                    }
                    return;
                }
            }
        }
    }

    // 零开销快路径：无橡皮擦笔触时直接绘制在主上下文
    let round_stroke = create_round_stroke_style(&gpu.d2d_factory, false);
    for item in &doc.items {
        draw_single_item(
            dc,
            &gpu.d2d_factory,
            &gpu.dwrite_factory,
            item,
            round_stroke.as_ref(),
        );
    }
    if let Some(prev) = preview_item {
        draw_single_item(
            dc,
            &gpu.d2d_factory,
            &gpu.dwrite_factory,
            prev,
            round_stroke.as_ref(),
        );
        draw_preview_overlay_guides(dc, prev, dash_stroke.as_ref());
    }
    if draw_selection_handles {
        if let Some(sel_id) = doc.selected_id {
            if let Some(item) = doc.get_item(sel_id) {
                draw_selection_overlay(dc, item, dash_stroke.as_ref());
            }
        }
    }
}

fn render_annotations_to_transparent_layer(
    gpu: &SharedGpu,
    origin: (u32, u32),
    w: u32,
    h: u32,
    doc: &AnnotationDoc,
    preview_item: Option<&AnnotationItem>,
) -> Option<ID2D1Bitmap1> {
    unsafe {
        let layer_dc = gpu
            .d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .ok()?;
        layer_dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        layer_dc.SetDpi(96.0, 96.0);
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
        let bmp = layer_dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &props,
            )
            .ok()?;
        let round_stroke = create_round_stroke_style(&gpu.d2d_factory, false);
        layer_dc.SetTarget(&bmp);
        layer_dc.BeginDraw();
        layer_dc.SetTransform(&offset_matrix(origin.0, origin.1));
        layer_dc.Clear(Some(&rgba(0, 0, 0, 0.0)));
        for item in &doc.items {
            draw_item_or_erase(
                &layer_dc,
                &gpu.d2d_factory,
                &gpu.dwrite_factory,
                item,
                round_stroke.as_ref(),
            );
        }
        if let Some(prev) = preview_item {
            draw_item_or_erase(
                &layer_dc,
                &gpu.d2d_factory,
                &gpu.dwrite_factory,
                prev,
                round_stroke.as_ref(),
            );
        }
        let ok = layer_dc.EndDraw(None, None).is_ok();
        layer_dc.SetTarget(None);
        if ok {
            Some(bmp)
        } else {
            None
        }
    }
}

unsafe fn draw_item_or_erase(
    dc: &ID2D1DeviceContext,
    d2d_factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    item: &AnnotationItem,
    round_stroke: Option<&ID2D1StrokeStyle>,
) {
    if let AnnotationKind::EraserStroke { points, radius } = &item.kind {
        if points.is_empty() {
            return;
        }
        let clear = rgba(0, 0, 0, 0.0);
        if let Ok(clear_b) = dc.CreateSolidColorBrush(&clear, None) {
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
            if points.len() == 1 {
                let ell = D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: points[0].0,
                        y: points[0].1,
                    },
                    radiusX: *radius,
                    radiusY: *radius,
                };
                dc.FillEllipse(&ell, &clear_b);
            } else {
                for seg in points.windows(2) {
                    dc.DrawLine(
                        D2D_POINT_2F {
                            x: seg[0].0,
                            y: seg[0].1,
                        },
                        D2D_POINT_2F {
                            x: seg[1].0,
                            y: seg[1].1,
                        },
                        &clear_b,
                        *radius * 2.0,
                        round_stroke,
                    );
                }
            }
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
        }
    } else {
        draw_single_item(dc, d2d_factory, dwrite, item, round_stroke);
    }
}

/// 为拖拽中的打码框/纯色遮盖/橡皮擦绘制清晰的实时交互预览框与光标光圈。
fn draw_preview_overlay_guides(
    dc: &ID2D1DeviceContext,
    prev: &AnnotationItem,
    dash_stroke: Option<&ID2D1StrokeStyle>,
) {
    unsafe {
        match &prev.kind {
            AnnotationKind::MosaicRect { x0, y0, x1, y1 } => {
                let rc = D2D_RECT_F {
                    left: x0.min(*x1),
                    top: y0.min(*y1),
                    right: x0.max(*x1),
                    bottom: y0.max(*y1),
                };
                if prev.style.mosaic_mode == MosaicMode::Solid {
                    let solid = rgba(prev.style.r, prev.style.g, prev.style.b, 1.0);
                    if let Ok(sb) = dc.CreateSolidColorBrush(&solid, None) {
                        dc.FillRectangle(&rc, &sb);
                    }
                } else {
                    let tint = rgba(37, 99, 235, 0.08);
                    if let Ok(tb) = dc.CreateSolidColorBrush(&tint, None) {
                        dc.FillRectangle(&rc, &tb);
                    }
                }
                let white = rgba(255, 255, 255, 0.92);
                let accent = rgba(37, 99, 235, 0.96);
                if let (Ok(wb), Ok(ab)) = (
                    dc.CreateSolidColorBrush(&white, None),
                    dc.CreateSolidColorBrush(&accent, None),
                ) {
                    dc.DrawRectangle(&rc, &wb, 2.2, None);
                    dc.DrawRectangle(&rc, &ab, 1.4, dash_stroke);
                }
            }
            AnnotationKind::MosaicBrush { points, radius } => {
                if let Some(&(lx, ly)) = points.last() {
                    let accent = rgba(37, 99, 235, 0.9);
                    let white = rgba(255, 255, 255, 0.9);
                    if let (Ok(ab), Ok(wb)) = (
                        dc.CreateSolidColorBrush(&accent, None),
                        dc.CreateSolidColorBrush(&white, None),
                    ) {
                        let ell = D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: lx, y: ly },
                            radiusX: *radius,
                            radiusY: *radius,
                        };
                        dc.DrawEllipse(&ell, &wb, 2.4, None);
                        dc.DrawEllipse(&ell, &ab, 1.4, dash_stroke);
                    }
                }
            }
            AnnotationKind::EraserStroke { points, radius } => {
                if let Some(&(lx, ly)) = points.last() {
                    let dark = rgba(15, 23, 42, 0.85);
                    let white = rgba(255, 255, 255, 0.95);
                    if let (Ok(db), Ok(wb)) = (
                        dc.CreateSolidColorBrush(&dark, None),
                        dc.CreateSolidColorBrush(&white, None),
                    ) {
                        let ell = D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: lx, y: ly },
                            radiusX: *radius,
                            radiusY: *radius,
                        };
                        dc.DrawEllipse(&ell, &wb, 2.6, None);
                        dc.DrawEllipse(&ell, &db, 1.3, None);
                    }
                }
            }
            _ => {}
        }
    }
}

fn create_round_stroke_style(factory: &ID2D1Factory1, dashed: bool) -> Option<ID2D1StrokeStyle> {
    let props = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 4.0,
        dashStyle: if dashed {
            D2D1_DASH_STYLE_DASH
        } else {
            windows::Win32::Graphics::Direct2D::D2D1_DASH_STYLE_SOLID
        },
        dashOffset: 0.0,
    };
    unsafe { ID2D1Factory::CreateStrokeStyle(factory, &props, None).ok() }
}

fn draw_single_item(
    dc: &ID2D1DeviceContext,
    d2d_factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    item: &AnnotationItem,
    round_stroke: Option<&ID2D1StrokeStyle>,
) {
    let st = item.style;
    let color = rgba(st.r, st.g, st.b, st.alpha);
    unsafe {
        let Ok(brush) = dc.CreateSolidColorBrush(&color, None) else {
            return;
        };
        match &item.kind {
            AnnotationKind::Rect { x0, y0, x1, y1 } => {
                let rc = D2D_RECT_F {
                    left: x0.min(*x1),
                    top: y0.min(*y1),
                    right: x0.max(*x1),
                    bottom: y0.max(*y1),
                };
                if st.filled {
                    let fill_c = rgba(st.r, st.g, st.b, 0.25);
                    if let Ok(fb) = dc.CreateSolidColorBrush(&fill_c, None) {
                        dc.FillRectangle(&rc, &fb);
                    }
                }
                dc.DrawRectangle(&rc, &brush, st.stroke_width, round_stroke);
            }
            AnnotationKind::Ellipse { x0, y0, x1, y1 } => {
                let ell = D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: (x0 + x1) * 0.5,
                        y: (y0 + y1) * 0.5,
                    },
                    radiusX: (x1 - x0).abs() * 0.5,
                    radiusY: (y1 - y0).abs() * 0.5,
                };
                if st.filled {
                    let fill_c = rgba(st.r, st.g, st.b, 0.25);
                    if let Ok(fb) = dc.CreateSolidColorBrush(&fill_c, None) {
                        dc.FillEllipse(&ell, &fb);
                    }
                }
                dc.DrawEllipse(&ell, &brush, st.stroke_width, round_stroke);
            }
            AnnotationKind::Arrow { x0, y0, x1, y1 } => {
                draw_tapered_arrow(
                    dc,
                    d2d_factory,
                    (*x0, *y0),
                    (*x1, *y1),
                    st.stroke_width,
                    &brush,
                );
            }
            AnnotationKind::Polyline { points } | AnnotationKind::Pen { points } => {
                for seg in points.windows(2) {
                    dc.DrawLine(
                        D2D_POINT_2F {
                            x: seg[0].0,
                            y: seg[0].1,
                        },
                        D2D_POINT_2F {
                            x: seg[1].0,
                            y: seg[1].1,
                        },
                        &brush,
                        st.stroke_width,
                        round_stroke,
                    );
                }
            }
            AnnotationKind::Highlighter { points } => {
                let hl_color = rgba(st.r, st.g, st.b, 0.36);
                if let Ok(hl_brush) = dc.CreateSolidColorBrush(&hl_color, None) {
                    let w = (st.stroke_width * 4.2).max(14.0);
                    for seg in points.windows(2) {
                        dc.DrawLine(
                            D2D_POINT_2F {
                                x: seg[0].0,
                                y: seg[0].1,
                            },
                            D2D_POINT_2F {
                                x: seg[1].0,
                                y: seg[1].1,
                            },
                            &hl_brush,
                            w,
                            round_stroke,
                        );
                    }
                }
            }
            AnnotationKind::Text {
                x,
                y,
                text,
                with_backdrop,
            } => {
                let family = to_wide_null("Microsoft YaHei UI");
                let locale = to_wide_null("zh-CN");
                if let Ok(fmt) = dwrite.CreateTextFormat(
                    PCWSTR(family.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    st.font_size.max(12.0),
                    PCWSTR(locale.as_ptr()),
                ) {
                    let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                    let wide: Vec<u16> = text.encode_utf16().collect();
                    let (l, t, r, b) = AnnotationDoc::item_bounds(item);
                    if *with_backdrop {
                        let bg = rgba(255, 255, 255, 0.86);
                        if let Ok(bg_brush) = dc.CreateSolidColorBrush(&bg, None) {
                            let rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: l - 4.0,
                                    top: t - 2.0,
                                    right: r + 4.0,
                                    bottom: b + 2.0,
                                },
                                radiusX: 6.0,
                                radiusY: 6.0,
                            };
                            dc.FillRoundedRectangle(&rr, &bg_brush);
                        }
                    }
                    let text_rc = D2D_RECT_F {
                        left: *x,
                        top: *y,
                        right: r + 24.0,
                        bottom: b + 24.0,
                    };
                    dc.DrawText(
                        &wide,
                        &fmt,
                        &text_rc,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
            AnnotationKind::StepNumber {
                cx,
                cy,
                number,
                radius,
                tail,
            } => {
                if let Some((tx, ty)) = tail {
                    dc.DrawLine(
                        D2D_POINT_2F { x: *cx, y: *cy },
                        D2D_POINT_2F { x: *tx, y: *ty },
                        &brush,
                        3.0,
                        round_stroke,
                    );
                }
                let ell = D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: *cx, y: *cy },
                    radiusX: *radius,
                    radiusY: *radius,
                };
                dc.FillEllipse(&ell, &brush);
                let white = rgba(255, 255, 255, 1.0);
                if let Ok(wb) = dc.CreateSolidColorBrush(&white, None) {
                    dc.DrawEllipse(&ell, &wb, 1.8, None);
                    let family = to_wide_null("Segoe UI Variable Text");
                    let locale = to_wide_null("en-US");
                    if let Ok(fmt) = dwrite.CreateTextFormat(
                        PCWSTR(family.as_ptr()),
                        None,
                        DWRITE_FONT_WEIGHT_BOLD,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        (*radius * 1.15).max(12.0),
                        PCWSTR(locale.as_ptr()),
                    ) {
                        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                        let label: Vec<u16> = number.to_string().encode_utf16().collect();
                        let rc = D2D_RECT_F {
                            left: cx - radius,
                            top: cy - radius,
                            right: cx + radius,
                            bottom: cy + radius,
                        };
                        dc.DrawText(
                            &label,
                            &fmt,
                            &rc,
                            &wb,
                            D2D1_DRAW_TEXT_OPTIONS_NONE,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }
            // 马赛克、纯色遮盖与局部橡皮擦已在底图/分层管线处理，此处不重复绘制。
            AnnotationKind::MosaicRect { .. }
            | AnnotationKind::MosaicBrush { .. }
            | AnnotationKind::EraserStroke { .. } => {}
        }
    }
}

/// 计算渐宽实心几何箭头的 7 个轮廓顶点（短拖动距离下严格防 `clamp` `min > max` panic）。
pub fn compute_tapered_arrow_points(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    stroke_w: f32,
) -> Option<[(f32, f32); 7]> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = dx.hypot(dy);
    if !len.is_finite() || len < 2.0 {
        return None;
    }
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;

    let sw = stroke_w.clamp(1.0, 24.0);
    let max_head = (len * 0.48).max(1.0);
    let min_head = 12.0_f32.min(max_head);
    let head_len = (sw * 4.4).clamp(min_head, max_head);
    let scale_for_short = (len / 28.0).clamp(0.35, 1.0);
    let head_half_w = (sw * 2.2).max(6.5) * scale_for_short;
    let neck_half_w = (sw * 0.75).max(2.2) * scale_for_short;
    let tail_half_w = (sw * 0.25).max(0.8) * scale_for_short;

    let bx = x1 - ux * head_len;
    let by = y1 - uy * head_len;

    Some([
        (x0 + px * tail_half_w, y0 + py * tail_half_w),
        (bx + px * neck_half_w, by + py * neck_half_w),
        (bx + px * head_half_w, by + py * head_half_w),
        (x1, y1),
        (bx - px * head_half_w, by - py * head_half_w),
        (bx - px * neck_half_w, by - py * neck_half_w),
        (x0 - px * tail_half_w, y0 - py * tail_half_w),
    ])
}

/// 绘制 PixPin/Snipaste 经典的渐宽实心几何箭头。
unsafe fn draw_tapered_arrow(
    dc: &ID2D1DeviceContext,
    factory: &ID2D1Factory1,
    (x0, y0): (f32, f32),
    (x1, y1): (f32, f32),
    stroke_w: f32,
    brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let Some(raw) = compute_tapered_arrow_points(x0, y0, x1, y1, stroke_w) else {
        return;
    };
    let pts = raw.map(|(x, y)| D2D_POINT_2F { x, y });
    if let Ok(geo) = factory.CreatePathGeometry() {
        if let Ok(sink) = geo.Open() {
            sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&pts[1..]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            let _ = sink.Close();
            dc.FillGeometry(&geo, brush, None);
        }
    }
}

/// 为当前选中的矢量标注绘制强调蓝虚线框与圆润控制点。
fn draw_selection_overlay(
    dc: &ID2D1DeviceContext,
    item: &AnnotationItem,
    dash_stroke: Option<&ID2D1StrokeStyle>,
) {
    let accent: D2D1_COLOR_F = rgba(37, 99, 235, 0.95);
    let white: D2D1_COLOR_F = rgba(255, 255, 255, 1.0);
    unsafe {
        let (Ok(ab), Ok(wb)) = (
            dc.CreateSolidColorBrush(&accent, None),
            dc.CreateSolidColorBrush(&white, None),
        ) else {
            return;
        };
        let (l, t, r, b) = AnnotationDoc::item_bounds(item);
        let rc = D2D_RECT_F {
            left: l - 4.0,
            top: t - 4.0,
            right: r + 4.0,
            bottom: b + 4.0,
        };
        dc.DrawRectangle(&rc, &ab, 1.2, dash_stroke);

        let handles: Vec<(EditHandle, f32, f32)> = match &item.kind {
            AnnotationKind::Arrow { x0, y0, x1, y1 } => vec![
                (EditHandle::StartPoint, *x0, *y0),
                (EditHandle::EndPoint, *x1, *y1),
            ],
            AnnotationKind::Rect { .. }
            | AnnotationKind::Ellipse { .. }
            | AnnotationKind::MosaicRect { .. } => {
                let mx = (l + r) * 0.5;
                let my = (t + b) * 0.5;
                vec![
                    (EditHandle::TopLeft, l, t),
                    (EditHandle::Top, mx, t),
                    (EditHandle::TopRight, r, t),
                    (EditHandle::Right, r, my),
                    (EditHandle::BottomRight, r, b),
                    (EditHandle::Bottom, mx, b),
                    (EditHandle::BottomLeft, l, b),
                    (EditHandle::Left, l, my),
                ]
            }
            AnnotationKind::Text { .. } => vec![
                (EditHandle::TopLeft, l, t),
                (EditHandle::TopRight, r, t),
                (EditHandle::BottomRight, r, b),
                (EditHandle::BottomLeft, l, b),
            ],
            _ => Vec::new(),
        };
        for (_, hx, hy) in handles {
            let ell = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: hx, y: hy },
                radiusX: 4.5,
                radiusY: 4.5,
            };
            dc.FillEllipse(&ell, &wb);
            dc.DrawEllipse(&ell, &ab, 1.6, None);
        }
    }
}

fn offset_matrix(x: u32, y: u32) -> windows::Foundation::Numerics::Matrix3x2 {
    windows::Foundation::Numerics::Matrix3x2 {
        M31: -(x as f32),
        M32: -(y as f32),
        ..windows::Foundation::Numerics::Matrix3x2::identity()
    }
}

/// 无额外译文层时的快速合成入口：无标注免拷贝、仅打码免 GPU 往返、含矢量时仅执行单趟 GPU 合成。
pub fn bake_annotations_only(
    gpu: &SharedGpu,
    base: &BgraImage,
    annotations: &AnnotationDoc,
) -> Result<BgraImage, String> {
    if base.width == 0 || base.height == 0 {
        return Err("导出图像尺寸为空".into());
    }
    if annotations.is_empty() {
        return Ok(base.clone());
    }
    let masked = if annotations.has_masks() {
        std::borrow::Cow::Owned(annotations.apply_mosaics_to_image(base))
    } else {
        std::borrow::Cow::Borrowed(base)
    };
    if !annotations.has_vector_items() {
        return Ok(masked.into_owned());
    }
    render_tiled_pass(gpu, &masked, Some(annotations), &|_| {})
}

/// 分带导出，额外图层（如原位译文）可重复绘制，所有坐标保持在文档空间。
/// 图层顺序与屏幕预览严格一致：底图 + 额外译文层 -> 安全打码掩码覆写（杜绝译文覆盖打码）-> 顶层矢量标注（含局部橡皮擦）。
pub fn bake_document_to_bgra<F: Fn(&ID2D1DeviceContext)>(
    gpu: &SharedGpu,
    base: &BgraImage,
    annotations: &AnnotationDoc,
    extra: F,
) -> Result<BgraImage, String> {
    if base.width == 0 || base.height == 0 {
        return Err("导出图像尺寸为空".into());
    }
    if !annotations.has_masks() {
        return render_tiled_pass(gpu, base, Some(annotations), &extra);
    }
    let mut with_extra = render_tiled_pass(gpu, base, None, &extra)?;
    annotations.apply_masks_over(base, &mut with_extra);
    if !annotations.has_vector_items() {
        return Ok(with_extra);
    }
    render_tiled_pass(gpu, &with_extra, Some(annotations), &|_| {})
}

fn render_tiled_pass(
    gpu: &SharedGpu,
    base: &BgraImage,
    annotations: Option<&AnnotationDoc>,
    extra: &impl Fn(&ID2D1DeviceContext),
) -> Result<BgraImage, String> {
    let (w, h) = (base.width, base.height);
    if w <= 4096 && h <= 4096 {
        return bake_tile(gpu, base, annotations, extra, 0, 0);
    }
    let mut result = base.clone();
    for y in (0..h).step_by(4096) {
        for x in (0..w).step_by(4096) {
            let rect = crate::coords::RectPx::new(
                x as i32,
                y as i32,
                (x + 4096).min(w) as i32,
                (y + 4096).min(h) as i32,
            );
            let piece = bake_tile(gpu, &base.crop(rect)?, annotations, extra, x, y)?;
            for (i, row) in piece
                .pixels
                .chunks_exact(piece.width as usize * 4)
                .enumerate()
            {
                let offset = ((i + y as usize) * w as usize + x as usize) * 4;
                result.pixels[offset..offset + row.len()].copy_from_slice(row);
            }
        }
    }
    Ok(result)
}

fn bake_tile(
    gpu: &SharedGpu,
    base: &BgraImage,
    annotations: Option<&AnnotationDoc>,
    extra: &impl Fn(&ID2D1DeviceContext),
    x: u32,
    y: u32,
) -> Result<BgraImage, String> {
    let (w, h) = (base.width, base.height);
    unsafe {
        let dc = gpu
            .d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| format!("离屏 CreateDeviceContext 失败: {e}"))?;
        dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        dc.SetDpi(96.0, 96.0);

        let target_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        let target_bmp: ID2D1Bitmap1 = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &target_props,
            )
            .map_err(|e| format!("创建离屏渲染目标失败: {e}"))?;

        let src_bmp = SharedGpu::create_bitmap_bgra(&dc, w, h, &base.pixels)?;
        dc.SetTarget(&target_bmp);
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.)));
        let dest = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: w as f32,
            bottom: h as f32,
        };
        dc.DrawBitmap(
            &src_bmp,
            Some(&dest),
            1.0,
            windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_LINEAR,
            None,
            None,
        );
        dc.SetTransform(&offset_matrix(x, y));
        extra(&dc);
        if let Some(annotations) = annotations {
            if annotations.has_eraser_strokes() {
                let layer =
                    render_annotations_to_transparent_layer(gpu, (x, y), w, h, annotations, None)
                        .ok_or("无法合成橡皮擦图层")?;
                dc.SetTransform(&windows::Foundation::Numerics::Matrix3x2::identity());
                dc.DrawBitmap(
                    &layer,
                    Some(&dest),
                    1.,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            } else if annotations.has_vector_items() {
                draw_annotations_d2d(
                    &dc,
                    &gpu.d2d_factory,
                    &gpu.dwrite_factory,
                    annotations,
                    false,
                );
            }
        }
        dc.EndDraw(None, None)
            .map_err(|e| format!("离屏 EndDraw 失败: {e}"))?;
        dc.SetTarget(None);

        let staging_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let staging: ID2D1Bitmap1 = dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &staging_props,
            )
            .map_err(|e| format!("创建 CPU 回读位图失败: {e}"))?;
        staging
            .CopyFromBitmap(None, &target_bmp, None)
            .map_err(|e| format!("CopyFromBitmap 失败: {e}"))?;
        let mapped = staging
            .Map(D2D1_MAP_OPTIONS_READ)
            .map_err(|e| format!("Map Staging 位图失败: {e}"))?;

        let row_bytes = (w as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * (h as usize)];
        let pitch = mapped.pitch as usize;
        for row in 0..h as usize {
            let src = std::slice::from_raw_parts(mapped.bits.add(row * pitch), row_bytes);
            pixels[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(src);
        }
        let _ = staging.Unmap();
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

    #[test]
    fn test_short_arrow_never_panics_for_any_drag_length() {
        for &len in &[0.0_f32, 0.5, 2.0, 2.1, 5.0, 10.0, 20.0, 24.9, 25.0, 120.0] {
            for &sw in &[1.0_f32, 2.0, 3.5, 6.5, 12.0] {
                let res = compute_tapered_arrow_points(10.0, 10.0, 10.0 + len, 10.0, sw);
                if len < 2.0 {
                    assert!(res.is_none());
                } else {
                    let pts = res.expect("长度 >= 2 应生成合法箭头顶点且绝不 panic");
                    for (x, y) in pts {
                        assert!(x.is_finite() && y.is_finite());
                    }
                }
            }
        }
    }
}
