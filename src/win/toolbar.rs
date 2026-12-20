//! 截图与录屏共用的工具条尺寸、按钮状态和面板。所有几何量均使用 DIP。
use super::{
    gpu::rgba,
    to_wide_null,
    toolbar_icons::{draw_toolbar_icon, ToolbarIcon},
};
use crate::coords::RectDip;
use windows::{
    core::PCWSTR,
    Win32::Graphics::{
        Direct2D::{Common::*, *},
        DirectWrite::*,
    },
};
pub const BUTTON: f32 = 32.;
pub const GAP: f32 = 2.;
pub const SEPARATOR: f32 = 10.;
pub const LEFT: f32 = 18.;
pub const RIGHT: f32 = 7.;
pub const PAD_Y: f32 = 4.5;
pub const HEIGHT: f32 = BUTTON + 2. * PAD_Y;
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn draw_icon_toolbar_button(
    dc: &ID2D1DeviceContext,
    d2d_factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    rc: RectDip,
    icon: ToolbarIcon,
    active: bool,
    hovered: bool,
    primary_accent: bool,
    enabled: bool,
) {
    let ink = button_face(dc, rc, active, hovered, primary_accent, enabled);
    draw_toolbar_icon(dc, d2d_factory, dwrite, icon, rc, ink, primary_accent);
}

pub(crate) unsafe fn button_face(
    dc: &ID2D1DeviceContext,
    rc: RectDip,
    active: bool,
    hovered: bool,
    primary_accent: bool,
    enabled: bool,
) -> D2D1_COLOR_F {
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        },
        radiusX: 7.0,
        radiusY: 7.0,
    };
    if primary_accent {
        let fill = if hovered {
            rgba(29, 78, 216, 0.98)
        } else {
            rgba(37, 99, 235, 0.95)
        };
        if let Ok(b) = dc.CreateSolidColorBrush(&fill, None) {
            dc.FillRoundedRectangle(&rr, &b);
        }
    } else if active {
        let fill = rgba(37, 99, 235, 0.14);
        let bd = rgba(37, 99, 235, 0.42);
        if let (Ok(fb), Ok(bb)) = (
            dc.CreateSolidColorBrush(&fill, None),
            dc.CreateSolidColorBrush(&bd, None),
        ) {
            dc.FillRoundedRectangle(&rr, &fb);
            dc.DrawRoundedRectangle(&rr, &bb, 1.0, None);
        }
    } else if hovered {
        let fill = rgba(15, 23, 42, 0.075);
        if let Ok(fb) = dc.CreateSolidColorBrush(&fill, None) {
            dc.FillRoundedRectangle(&rr, &fb);
        }
    }

    if primary_accent {
        rgba(255, 255, 255, 1.0)
    } else if !enabled {
        rgba(100, 116, 139, 0.38)
    } else if active {
        rgba(37, 99, 235, 1.0)
    } else {
        rgba(30, 41, 59, 0.92)
    }
}

pub(crate) unsafe fn draw_dark_tooltip(
    dc: &ID2D1DeviceContext,
    dwrite: &IDWriteFactory,
    rc: RectDip,
    text: &str,
) {
    let bg = rgba(15, 23, 42, 0.88);
    let fg = rgba(255, 255, 255, 0.96);
    if let (Ok(bg_b), Ok(fg_b)) = (
        dc.CreateSolidColorBrush(&bg, None),
        dc.CreateSolidColorBrush(&fg, None),
    ) {
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            },
            radiusX: 6.0,
            radiusY: 6.0,
        };
        dc.FillRoundedRectangle(&rr, &bg_b);
        let fam = to_wide_null("Microsoft YaHei UI");
        let loc = to_wide_null("zh-CN");
        if let Ok(fmt) = dwrite.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.0,
            PCWSTR(loc.as_ptr()),
        ) {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let wide: Vec<u16> = text.encode_utf16().collect();
            dc.DrawText(
                &wide,
                &fmt,
                &D2D_RECT_F {
                    left: rc.left + 6.0,
                    top: rc.top,
                    right: rc.right - 6.0,
                    bottom: rc.bottom,
                },
                &fg_b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

pub(crate) unsafe fn draw_lumina_panel(dc: &ID2D1DeviceContext, rect: RectDip, radius: f32) {
    // 沿用 Lumina 通透浅色磨砂底雾 + 柔白内高光细边 + 细腻投影感外描边
    let bg = rgba(255, 255, 255, 0.88);
    let bd = rgba(15, 23, 42, 0.14);
    let inner = rgba(255, 255, 255, 0.92);
    if let (Ok(bg_b), Ok(bd_b), Ok(in_b)) = (
        dc.CreateSolidColorBrush(&bg, None),
        dc.CreateSolidColorBrush(&bd, None),
        dc.CreateSolidColorBrush(&inner, None),
    ) {
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            },
            radiusX: radius,
            radiusY: radius,
        };
        dc.FillRoundedRectangle(&rr, &bg_b);
        dc.DrawRoundedRectangle(&rr, &bd_b, 1.0, None);
        let rr_in = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: rect.left + 1.0,
                top: rect.top + 1.0,
                right: rect.right - 1.0,
                bottom: rect.bottom - 1.0,
            },
            radiusX: (radius - 1.0).max(1.0),
            radiusY: (radius - 1.0).max(1.0),
        };
        dc.DrawRoundedRectangle(&rr_in, &in_b, 0.8, None);
    }
}
