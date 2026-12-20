//! PixPin 风格高精度 Direct2D 矢量线条图标渲染器（零位图依赖、高 DPI 锐利抗锯齿）。

use crate::coords::RectDip;
use crate::win::gpu::rgba;
use crate::win::to_wide_null;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED,
    D2D1_FIGURE_END_OPEN, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_LINE_JOIN_ROUND, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER,
};

/// 悬浮工具条图标枚举（全矢量自绘，一眼可识）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarIcon {
    Rect,
    Ellipse,
    Arrow,
    Pen,
    Highlighter,
    Text,
    StepNumber,
    Mosaic,
    Eraser,
    Undo,
    Redo,
    Record,
    Camera,
    Pointer,
    Speaker,
    Muted,
    Play,
    Pause,
    Stop,
    DragFile,
    ScrollCapture,
    ExtractOcr,
    Translate,
    Pin,
    Download,
    Close,
    CopyConfirm,
    More,
}

fn round_stroke_style(factory: &ID2D1Factory1) -> Option<ID2D1StrokeStyle> {
    let props = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 4.0,
        dashStyle: D2D1_DASH_STYLE_SOLID,
        dashOffset: 0.0,
    };
    unsafe { ID2D1Factory::CreateStrokeStyle(factory, &props, None).ok() }
}

unsafe fn draw_poly(
    dc: &ID2D1DeviceContext,
    factory: &ID2D1Factory1,
    pts: &[(f32, f32)],
    (closed, filled): (bool, bool),
    stroke_w: f32,
    brush: &ID2D1SolidColorBrush,
    style: Option<&ID2D1StrokeStyle>,
) {
    if pts.len() < 2 {
        return;
    }
    let Ok(geo) = factory.CreatePathGeometry() else {
        return;
    };
    let Ok(sink) = geo.Open() else {
        return;
    };
    sink.BeginFigure(
        D2D_POINT_2F {
            x: pts[0].0,
            y: pts[0].1,
        },
        if filled {
            D2D1_FIGURE_BEGIN_FILLED
        } else {
            D2D1_FIGURE_BEGIN_HOLLOW
        },
    );
    let rest: Vec<D2D_POINT_2F> = pts[1..]
        .iter()
        .map(|&(x, y)| D2D_POINT_2F { x, y })
        .collect();
    sink.AddLines(&rest);
    sink.EndFigure(if closed {
        D2D1_FIGURE_END_CLOSED
    } else {
        D2D1_FIGURE_END_OPEN
    });
    let _ = sink.Close();
    if filled {
        dc.FillGeometry(&geo, brush, None);
    } else {
        dc.DrawGeometry(&geo, brush, stroke_w, style);
    }
}

unsafe fn draw_small_label(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    rc: D2D_RECT_F,
    text: &str,
    size: f32,
    bold: bool,
    brush: &ID2D1SolidColorBrush,
) {
    let fam = to_wide_null("Segoe UI Variable Text");
    let loc = to_wide_null("zh-CN");
    if let Ok(fmt) = dwrite.CreateTextFormat(
        PCWSTR(fam.as_ptr()),
        None,
        if bold {
            DWRITE_FONT_WEIGHT_BOLD
        } else {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        },
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        size,
        PCWSTR(loc.as_ptr()),
    ) {
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let wide: Vec<u16> = text.encode_utf16().collect();
        dc.DrawText(
            &wide,
            &fmt,
            &rc,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// 在目标按钮矩形居中绘制 PixPin 风格 18×18 DIP 精致矢量图标。
///
/// # Safety
/// 调用者必须在所属图形线程的有效绘制区间内使用同一设备上下文。
pub unsafe fn draw_toolbar_icon(
    dc: &ID2D1DeviceContext,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    icon: ToolbarIcon,
    btn_rc: RectDip,
    color: D2D1_COLOR_F,
    primary_accent: bool,
) {
    let Ok(brush) = dc.CreateSolidColorBrush(&color, None) else {
        return;
    };
    let st = round_stroke_style(factory);
    let style = st.as_ref();
    let cx = (btn_rc.left + btn_rc.right) * 0.5;
    let cy = (btn_rc.top + btn_rc.bottom) * 0.5;
    let sw = 1.65_f32;

    match icon {
        ToolbarIcon::Rect => {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - 7.0,
                    top: cy - 5.5,
                    right: cx + 7.0,
                    bottom: cy + 5.5,
                },
                radiusX: 1.8,
                radiusY: 1.8,
            };
            dc.DrawRoundedRectangle(&rr, &brush, sw, style);
        }
        ToolbarIcon::Ellipse => {
            let ell = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: 7.2,
                radiusY: 5.8,
            };
            dc.DrawEllipse(&ell, &brush, sw, style);
        }
        ToolbarIcon::Arrow => {
            // 右上斜向经典箭头（与 PixPin 截图一致）
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 5.8,
                    y: cy + 5.8,
                },
                D2D_POINT_2F {
                    x: cx + 5.6,
                    y: cy - 5.6,
                },
                &brush,
                sw + 0.15,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[
                    (cx + 0.2, cy - 5.8),
                    (cx + 5.8, cy - 5.8),
                    (cx + 5.8, cy - 0.2),
                ],
                (false, false),
                sw + 0.15,
                &brush,
                style,
            );
        }
        ToolbarIcon::Pen => {
            // 45° 倾斜精致铅笔轮廓
            let body = [
                (cx - 6.2, cy + 6.2),
                (cx - 5.0, cy + 2.0),
                (cx + 3.0, cy - 6.0),
                (cx + 6.0, cy - 3.0),
                (cx - 2.0, cy + 5.0),
            ];
            draw_poly(dc, factory, &body, (true, false), 1.5, &brush, style);
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx + 1.0,
                    y: cy - 4.0,
                },
                D2D_POINT_2F {
                    x: cx + 4.0,
                    y: cy - 1.0,
                },
                &brush,
                1.35,
                style,
            );
        }
        ToolbarIcon::Highlighter => {
            // 荧光笔：斜平头笔身 + 底部高亮淡黄笔痕
            let hl_c = rgba(234, 179, 8, 0.92);
            if let Ok(hb) = dc.CreateSolidColorBrush(&hl_c, None) {
                dc.DrawLine(
                    D2D_POINT_2F {
                        x: cx - 6.5,
                        y: cy + 6.6,
                    },
                    D2D_POINT_2F {
                        x: cx + 4.5,
                        y: cy + 6.6,
                    },
                    &hb,
                    2.6,
                    style,
                );
            }
            let body = [
                (cx - 4.2, cy + 4.2),
                (cx - 4.8, cy + 1.4),
                (cx + 2.2, cy - 5.6),
                (cx + 5.8, cy - 2.0),
                (cx - 1.2, cy + 5.0),
            ];
            draw_poly(dc, factory, &body, (true, false), 1.5, &brush, style);
        }
        ToolbarIcon::Text => {
            // 精致大写 T（带细微顶边横饰）
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 5.8,
                    y: cy - 6.2,
                },
                D2D_POINT_2F {
                    x: cx + 5.8,
                    y: cy - 6.2,
                },
                &brush,
                sw + 0.1,
                style,
            );
            dc.DrawLine(
                D2D_POINT_2F { x: cx, y: cy - 6.0 },
                D2D_POINT_2F { x: cx, y: cy + 6.5 },
                &brush,
                sw + 0.1,
                style,
            );
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 2.4,
                    y: cy + 6.5,
                },
                D2D_POINT_2F {
                    x: cx + 2.4,
                    y: cy + 6.5,
                },
                &brush,
                1.35,
                style,
            );
        }
        ToolbarIcon::StepNumber => {
            let ell = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: 7.4,
                radiusY: 7.4,
            };
            dc.DrawEllipse(&ell, &brush, 1.5, style);
            draw_small_label(
                dc,
                dwrite,
                D2D_RECT_F {
                    left: cx - 7.0,
                    top: cy - 7.0,
                    right: cx + 7.0,
                    bottom: cy + 7.0,
                },
                "1",
                10.5,
                true,
                &brush,
            );
        }
        ToolbarIcon::Mosaic => {
            // 3×3 黑白棋盘打码方格图标（100% 对齐 PixPin 截图风格）
            let s = 4.6_f32;
            let x0 = cx - s * 1.5;
            let y0 = cy - s * 1.5;
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: x0,
                    top: y0,
                    right: x0 + s * 3.0,
                    bottom: y0 + s * 3.0,
                },
                radiusX: 1.6,
                radiusY: 1.6,
            };
            dc.DrawRoundedRectangle(&rr, &brush, 1.35, style);
            for gy in 0..3 {
                for gx in 0..3 {
                    if (gx + gy) % 2 == 0 {
                        let cell = D2D_RECT_F {
                            left: x0 + gx as f32 * s + 0.3,
                            top: y0 + gy as f32 * s + 0.3,
                            right: x0 + (gx + 1) as f32 * s - 0.3,
                            bottom: y0 + (gy + 1) as f32 * s - 0.3,
                        };
                        dc.FillRectangle(&cell, &brush);
                    }
                }
            }
        }
        ToolbarIcon::Eraser => {
            // 经典斜向双段橡皮擦 + 底部擦除基线（对齐 PixPin 截图）
            let outline = [
                (cx - 2.6, cy + 5.6),
                (cx - 6.2, cy + 2.0),
                (cx + 1.2, cy - 5.4),
                (cx + 6.0, cy - 0.6),
                (cx + 0.6, cy + 5.6),
            ];
            draw_poly(dc, factory, &outline, (true, false), 1.55, &brush, style);
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 2.4,
                    y: cy - 1.8,
                },
                D2D_POINT_2F {
                    x: cx + 2.4,
                    y: cy + 3.0,
                },
                &brush,
                1.4,
                style,
            );
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 1.0,
                    y: cy + 6.0,
                },
                D2D_POINT_2F {
                    x: cx + 6.2,
                    y: cy + 6.0,
                },
                &brush,
                1.5,
                style,
            );
        }
        ToolbarIcon::Undo => {
            // 圆润回撤箭头
            let path = [
                (cx - 5.8, cy - 1.5),
                (cx + 2.2, cy - 1.5),
                (cx + 5.2, cy + 0.2),
                (cx + 5.8, cy + 2.6),
                (cx + 4.4, cy + 5.0),
                (cx + 1.4, cy + 5.8),
                (cx - 2.2, cy + 5.8),
            ];
            draw_poly(dc, factory, &path, (false, false), 1.55, &brush, style);
            draw_poly(
                dc,
                factory,
                &[
                    (cx - 2.4, cy - 4.8),
                    (cx - 6.0, cy - 1.5),
                    (cx - 2.4, cy + 1.8),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
        }
        ToolbarIcon::Redo => {
            let path = [
                (cx + 5.8, cy - 1.5),
                (cx - 2.2, cy - 1.5),
                (cx - 5.2, cy + 0.2),
                (cx - 5.8, cy + 2.6),
                (cx - 4.4, cy + 5.0),
                (cx - 1.4, cy + 5.8),
                (cx + 2.2, cy + 5.8),
            ];
            draw_poly(dc, factory, &path, (false, false), 1.55, &brush, style);
            draw_poly(
                dc,
                factory,
                &[
                    (cx + 2.4, cy - 4.8),
                    (cx + 6.0, cy - 1.5),
                    (cx + 2.4, cy + 1.8),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
        }
        ToolbarIcon::Camera => {
            let points = [
                (-8., -4.),
                (-4., -4.),
                (-2.5, -6.4),
                (2.5, -6.4),
                (4., -4.),
                (8., -4.),
                (8., 6.),
                (-8., 6.),
            ]
            .map(|(x, y)| (cx + x, cy + y));
            draw_poly(dc, factory, &points, (true, false), sw, &brush, style);
            dc.DrawEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy + 0.8 },
                    radiusX: 3.,
                    radiusY: 3.,
                },
                &brush,
                sw,
                style,
            );
        }
        ToolbarIcon::Pointer => {
            let points = [
                (-6.5, -7.5),
                (-2.2, 7.4),
                (0.1, 2.6),
                (5.1, 7.6),
                (7.4, 5.3),
                (2.4, 0.3),
                (7.3, -1.9),
            ]
            .map(|(x, y)| (cx + x, cy + y));
            draw_poly(dc, factory, &points, (true, false), sw, &brush, style);
        }
        ToolbarIcon::Play => {
            draw_poly(
                dc,
                factory,
                &[(cx - 4.7, cy - 7.), (cx + 6.6, cy), (cx - 4.7, cy + 7.)],
                (true, true),
                sw,
                &brush,
                style,
            );
        }
        ToolbarIcon::Pause | ToolbarIcon::Stop => {
            let bar = |l: f32, r: f32| {
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: cx + l,
                            right: cx + r,
                            top: cy - 6.4,
                            bottom: cy + 6.4,
                        },
                        radiusX: 1.6,
                        radiusY: 1.6,
                    },
                    &brush,
                )
            };
            if icon == ToolbarIcon::Pause {
                bar(-5.3, -1.6);
                bar(1.6, 5.3)
            } else {
                bar(-6.4, 6.4)
            }
        }
        ToolbarIcon::Speaker | ToolbarIcon::Muted => {
            let points = [
                (-8., -2.7),
                (-5., -2.7),
                (-0.6, -6.5),
                (-0.6, 6.5),
                (-5., 2.7),
                (-8., 2.7),
            ]
            .map(|(x, y)| (cx + x, cy + y));
            draw_poly(dc, factory, &points, (true, false), sw, &brush, style);
            let stroke =
                |pts: &[(f32, f32)]| draw_poly(dc, factory, pts, (false, false), sw, &brush, style);
            if icon == ToolbarIcon::Muted {
                stroke(&[(cx + 3., cy - 2.5), (cx + 8., cy + 2.5)]);
                stroke(&[(cx + 3., cy + 2.5), (cx + 8., cy - 2.5)]);
            } else {
                for radius in [4.3_f32, 7.8] {
                    let arc = [-0.78_f32, -0.52, -0.26, 0., 0.26, 0.52, 0.78]
                        .map(|a| (cx + radius * a.cos(), cy + radius * a.sin()));
                    stroke(&arc);
                }
            }
        }
        ToolbarIcon::DragFile => {
            let page = [
                (cx - 0.5, cy + 7.),
                (cx - 6., cy + 7.),
                (cx - 6., cy - 7.),
                (cx + 1., cy - 7.),
                (cx + 5., cy - 3.),
                (cx + 5., cy - 1.),
            ];
            draw_poly(dc, factory, &page, (false, false), sw, &brush, style);
            draw_poly(
                dc,
                factory,
                &[
                    (cx + 1., cy + 1.),
                    (cx + 8., cy + 3.6),
                    (cx + 5., cy + 4.6),
                    (cx + 3.6, cy + 8.),
                ],
                (true, true),
                sw,
                &brush,
                style,
            );
        }
        ToolbarIcon::Record => {
            let lens = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - 8.,
                    top: cy - 5.5,
                    right: cx + 2.,
                    bottom: cy + 5.5,
                },
                radiusX: 2.,
                radiusY: 2.,
            };
            dc.DrawRoundedRectangle(&lens, &brush, 1.6, style);
            draw_poly(
                dc,
                factory,
                &[
                    (cx + 2., cy - 2.),
                    (cx + 7., cy - 5.),
                    (cx + 7., cy + 5.),
                    (cx + 2., cy + 2.),
                ],
                (false, false),
                1.6,
                &brush,
                style,
            );
        }
        ToolbarIcon::ScrollCapture => {
            // 长截图：外框 + 向下延伸滚动箭头
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - 6.4,
                    top: cy - 6.6,
                    right: cx + 6.4,
                    bottom: cy + 2.4,
                },
                radiusX: 1.8,
                radiusY: 1.8,
            };
            dc.DrawRoundedRectangle(&rr, &brush, 1.45, style);
            dc.DrawLine(
                D2D_POINT_2F { x: cx, y: cy - 3.6 },
                D2D_POINT_2F { x: cx, y: cy + 6.8 },
                &brush,
                1.55,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[(cx - 3.0, cy + 4.0), (cx, cy + 7.0), (cx + 3.0, cy + 4.0)],
                (false, false),
                1.55,
                &brush,
                style,
            );
        }
        ToolbarIcon::ExtractOcr => {
            // 四角取景框 [A]（100% 呼应 PixPin 截图）
            let d = 6.8_f32;
            let arm = 3.2_f32;
            // 左上、右上、左下、右下四角
            draw_poly(
                dc,
                factory,
                &[
                    (cx - d, cy - d + arm),
                    (cx - d, cy - d),
                    (cx - d + arm, cy - d),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[
                    (cx + d - arm, cy - d),
                    (cx + d, cy - d),
                    (cx + d, cy - d + arm),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[
                    (cx - d, cy + d - arm),
                    (cx - d, cy + d),
                    (cx - d + arm, cy + d),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[
                    (cx + d - arm, cy + d),
                    (cx + d, cy + d),
                    (cx + d, cy + d - arm),
                ],
                (false, false),
                1.55,
                &brush,
                style,
            );
            draw_small_label(
                dc,
                dwrite,
                D2D_RECT_F {
                    left: cx - 6.0,
                    top: cy - 6.0,
                    right: cx + 6.0,
                    bottom: cy + 6.0,
                },
                "A",
                11.0,
                true,
                &brush,
            );
        }
        ToolbarIcon::Translate => {
            // 文 / A + 右上暖金小星芒（呼应 PixPin 亮眼翻译图标，免费无锁）
            draw_small_label(
                dc,
                dwrite,
                D2D_RECT_F {
                    left: cx - 8.5,
                    top: cy - 7.8,
                    right: cx + 2.5,
                    bottom: cy + 2.6,
                },
                "文",
                10.2,
                true,
                &brush,
            );
            draw_small_label(
                dc,
                dwrite,
                D2D_RECT_F {
                    left: cx - 1.5,
                    top: cy - 1.5,
                    right: cx + 8.5,
                    bottom: cy + 8.2,
                },
                "A",
                10.2,
                true,
                &brush,
            );
            let gold = rgba(245, 158, 11, 1.0);
            if let Ok(gb) = dc.CreateSolidColorBrush(&gold, None) {
                let sx = cx + 5.6;
                let sy = cy - 5.6;
                let star = [
                    (sx, sy - 3.0),
                    (sx + 0.9, sy - 0.9),
                    (sx + 3.0, sy),
                    (sx + 0.9, sy + 0.9),
                    (sx, sy + 3.0),
                    (sx - 0.9, sy + 0.9),
                    (sx - 3.0, sy),
                    (sx - 0.9, sy - 0.9),
                ];
                draw_poly(dc, factory, &star, (true, true), 1.0, &gb, None);
            }
        }
        ToolbarIcon::Pin => {
            // 45° 斜放经典图钉（对齐 PixPin 截图）
            let head = [
                (cx + 0.8, cy - 6.8),
                (cx + 6.8, cy - 0.8),
                (cx + 5.0, cy + 1.0),
                (cx + 3.4, cy - 0.4),
                (cx + 0.8, cy + 2.2),
                (cx + 1.8, cy + 4.4),
                (cx + 0.4, cy + 5.4),
                (cx - 5.4, cy - 0.4),
                (cx - 4.4, cy - 1.8),
                (cx - 2.2, cy - 0.8),
                (cx + 0.4, cy - 3.4),
                (cx - 1.0, cy - 5.0),
            ];
            draw_poly(dc, factory, &head, (true, false), 1.4, &brush, style);
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - 2.6,
                    y: cy + 2.6,
                },
                D2D_POINT_2F {
                    x: cx - 6.6,
                    y: cy + 6.6,
                },
                &brush,
                1.6,
                style,
            );
        }
        ToolbarIcon::Download => {
            // 经典向下箭头 + 底部托盘槽（直接下载保存到 D 盘）
            dc.DrawLine(
                D2D_POINT_2F { x: cx, y: cy - 6.6 },
                D2D_POINT_2F { x: cx, y: cy + 3.0 },
                &brush,
                sw,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[(cx - 3.6, cy - 0.4), (cx, cy + 3.2), (cx + 3.6, cy - 0.4)],
                (false, false),
                sw,
                &brush,
                style,
            );
            draw_poly(
                dc,
                factory,
                &[
                    (cx - 6.4, cy + 3.0),
                    (cx - 6.4, cy + 6.4),
                    (cx + 6.4, cy + 6.4),
                    (cx + 6.4, cy + 3.0),
                ],
                (false, false),
                sw,
                &brush,
                style,
            );
        }
        ToolbarIcon::Close => {
            let d = 5.2_f32;
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx - d,
                    y: cy - d,
                },
                D2D_POINT_2F {
                    x: cx + d,
                    y: cy + d,
                },
                &brush,
                sw + 0.1,
                style,
            );
            dc.DrawLine(
                D2D_POINT_2F {
                    x: cx + d,
                    y: cy - d,
                },
                D2D_POINT_2F {
                    x: cx - d,
                    y: cy + d,
                },
                &brush,
                sw + 0.1,
                style,
            );
        }
        ToolbarIcon::CopyConfirm => {
            // 双页重叠复制卡片图标（高亮确认复制，呼应 PixPin 截图）
            let back = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - 2.6,
                    top: cy - 6.4,
                    right: cx + 6.2,
                    bottom: cy + 2.8,
                },
                radiusX: 1.8,
                radiusY: 1.8,
            };
            dc.DrawRoundedRectangle(&back, &brush, 1.5, style);
            // 前层卡片填充底色遮挡重叠线
            let mask_c = if primary_accent {
                rgba(37, 99, 235, 1.0)
            } else {
                rgba(255, 255, 255, 0.96)
            };
            let front = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - 6.2,
                    top: cy - 2.6,
                    right: cx + 2.6,
                    bottom: cy + 6.6,
                },
                radiusX: 1.8,
                radiusY: 1.8,
            };
            if let Ok(mb) = dc.CreateSolidColorBrush(&mask_c, None) {
                dc.FillRoundedRectangle(&front, &mb);
            }
            dc.DrawRoundedRectangle(&front, &brush, 1.55, style);
        }
        ToolbarIcon::More => {
            for ox in [-5.0_f32, 0.0, 5.0] {
                let ell = D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx + ox, y: cy },
                    radiusX: 1.35,
                    radiusY: 1.35,
                };
                dc.FillEllipse(&ell, &brush);
            }
        }
    }
}

/// 绘制悬浮工具条左侧经典的 2×3 可拖动手柄。
///
/// # Safety
/// 调用者必须在所属图形线程的有效绘制区间内使用同一设备上下文。
pub unsafe fn draw_grip_dots(dc: &ID2D1DeviceContext, x: f32, cy: f32) {
    let c = rgba(100, 116, 139, 0.36);
    if let Ok(b) = dc.CreateSolidColorBrush(&c, None) {
        for gx in [0.0_f32, 4.0] {
            for gy in [-4.5_f32, 0.0, 4.5] {
                let ell = D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: x + gx,
                        y: cy + gy,
                    },
                    radiusX: 1.05,
                    radiusY: 1.05,
                };
                dc.FillEllipse(&ell, &b);
            }
        }
    }
}
