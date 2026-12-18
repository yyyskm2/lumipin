//! Direct2D 矢量标注统一绘制与离屏无损合成导出（截屏遮罩与贴图窗口共用一套渲染管线）。

use crate::annotate::{AnnotationDoc, AnnotationItem, AnnotationKind, EditHandle};
use crate::win::clipboard::BgraImage;
use crate::win::gpu::{rgba, SharedGpu};
use crate::win::to_wide_null;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1, ID2D1StrokeStyle,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_DASH,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_LINE_JOIN_ROUND, D2D1_MAP_OPTIONS_READ, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_UNIT_MODE_PIXELS,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

/// 将全部非马赛克矢量标注绘制到当前 Direct2D 上下文（调用方可通过 D2D Transform 映射到任意偏移/缩放/旋转）。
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
                draw_tapered_arrow(dc, d2d_factory, *x0, *y0, *x1, *y1, st.stroke_width, &brush);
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
            // 马赛克与模糊已在底图预处理阶段非破坏性合成，此处无需重复绘制。
            AnnotationKind::MosaicRect { .. } | AnnotationKind::MosaicBrush { .. } => {}
        }
    }
}

/// 绘制 PixPin/Snipaste 经典的渐宽实心几何箭头。
unsafe fn draw_tapered_arrow(
    dc: &ID2D1DeviceContext,
    factory: &ID2D1Factory1,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    stroke_w: f32,
    brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = dx.hypot(dy);
    if len < 2.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;

    let head_len = (stroke_w * 4.4).clamp(12.0, len * 0.48);
    let head_half_w = (stroke_w * 2.2).max(6.5);
    let neck_half_w = (stroke_w * 0.75).max(2.2);
    let tail_half_w = (stroke_w * 0.25).max(0.8);

    let bx = x1 - ux * head_len;
    let by = y1 - uy * head_len;

    let pts = [
        D2D_POINT_2F {
            x: x0 + px * tail_half_w,
            y: y0 + py * tail_half_w,
        },
        D2D_POINT_2F {
            x: bx + px * neck_half_w,
            y: by + py * neck_half_w,
        },
        D2D_POINT_2F {
            x: bx + px * head_half_w,
            y: by + py * head_half_w,
        },
        D2D_POINT_2F { x: x1, y: y1 },
        D2D_POINT_2F {
            x: bx - px * head_half_w,
            y: by - py * head_half_w,
        },
        D2D_POINT_2F {
            x: bx - px * neck_half_w,
            y: by - py * neck_half_w,
        },
        D2D_POINT_2F {
            x: x0 - px * tail_half_w,
            y: y0 - py * tail_half_w,
        },
    ];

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
            | AnnotationKind::MosaicRect { .. } => vec![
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

/// 使用共享 Direct2D 离屏目标将「底图（含马赛克/模糊）+ 可选回调叠加层（如原位译文）+ 全部矢量标注」无损烘焙为 BGRA32。
pub fn bake_document_to_bgra<F>(
    gpu: &SharedGpu,
    base: &BgraImage,
    annotations: &AnnotationDoc,
    draw_extra_before_annotations: F,
) -> Result<BgraImage, String>
where
    F: FnOnce(&ID2D1DeviceContext),
{
    let mosaiced = annotations.apply_mosaics_to_image(base);
    let w = mosaiced.width;
    let h = mosaiced.height;
    if w == 0 || h == 0 {
        return Err("导出图像尺寸为空".to_string());
    }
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
            .CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &target_props)
            .map_err(|e| format!("创建离屏渲染目标失败: {e}"))?;

        let src_bmp = SharedGpu::create_bitmap_bgra(&dc, w, h, &mosaiced.pixels)?;
        dc.SetTarget(&target_bmp);
        dc.BeginDraw();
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
        draw_extra_before_annotations(&dc);
        draw_annotations_d2d(&dc, &gpu.d2d_factory, &gpu.dwrite_factory, annotations, false);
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
            .CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &staging_props)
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
