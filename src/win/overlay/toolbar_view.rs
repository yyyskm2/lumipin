use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn draw_toolbar_and_subbars(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    d2d_factory: &windows::Win32::Graphics::Direct2D::ID2D1Factory1,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    mon: MonitorInfo,
    sel_px: RectPx,
    active_tool: Option<AnnotationTool>,
    active_style: AnnotationStyle,
    annotations: &AnnotationDoc,
    text_editing: bool,
    hover_btn: Option<(RectDip, ToolbarBtn)>,
    ocr_mode_active: bool,
    ocr_sel_char_count: usize,
    qr_codes: &[QrDetection],
    translate_mode_active: bool,
    show_translated: bool,
    source_lang: &str,
    target_lang: &str,
    source_label: &str,
    toolbar_origin: Option<PointPx>,
    hit_buttons: &mut Vec<(RectDip, ToolbarBtn)>,
) {
    let scale = mon.scale_factor();
    let hovered_kind = hover_btn.map(|(_, b)| b);

    // PixPin 风格高清矢量图标分组布局（左侧抓握点 + 绘图组 | 撤销重做 | 高频动作组 + 更多）
    enum BarSlot {
        Btn(ToolbarBtn, ToolbarIcon, bool),
        Sep,
    }
    let slots: &[BarSlot] = &[
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Rect),
            ToolbarIcon::Rect,
            active_tool == Some(AnnotationTool::Rect),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Ellipse),
            ToolbarIcon::Ellipse,
            active_tool == Some(AnnotationTool::Ellipse),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Pen),
            ToolbarIcon::Pen,
            active_tool == Some(AnnotationTool::Pen),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Highlighter),
            ToolbarIcon::Highlighter,
            active_tool == Some(AnnotationTool::Highlighter),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Arrow),
            ToolbarIcon::Arrow,
            active_tool == Some(AnnotationTool::Arrow),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Text),
            ToolbarIcon::Text,
            active_tool == Some(AnnotationTool::Text),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::StepNumber),
            ToolbarIcon::StepNumber,
            active_tool == Some(AnnotationTool::StepNumber),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Mosaic),
            ToolbarIcon::Mosaic,
            active_tool == Some(AnnotationTool::Mosaic),
        ),
        BarSlot::Btn(
            ToolbarBtn::Tool(AnnotationTool::Eraser),
            ToolbarIcon::Eraser,
            active_tool == Some(AnnotationTool::Eraser),
        ),
        BarSlot::Sep,
        BarSlot::Btn(ToolbarBtn::Undo, ToolbarIcon::Undo, false),
        BarSlot::Btn(ToolbarBtn::Redo, ToolbarIcon::Redo, false),
        BarSlot::Sep,
        BarSlot::Btn(ToolbarBtn::Record, ToolbarIcon::Record, false),
        BarSlot::Btn(ToolbarBtn::ScrollCapture, ToolbarIcon::ScrollCapture, false),
        BarSlot::Btn(
            ToolbarBtn::ExtractOcr,
            ToolbarIcon::ExtractOcr,
            ocr_mode_active,
        ),
        BarSlot::Btn(
            ToolbarBtn::TranslateInPlace,
            ToolbarIcon::Translate,
            translate_mode_active,
        ),
        BarSlot::Btn(ToolbarBtn::Pin, ToolbarIcon::Pin, false),
        BarSlot::Btn(ToolbarBtn::QuickSave, ToolbarIcon::Download, false),
        BarSlot::Btn(ToolbarBtn::Cancel, ToolbarIcon::Close, false),
        BarSlot::Btn(ToolbarBtn::ConfirmCopy, ToolbarIcon::CopyConfirm, true),
        BarSlot::Btn(ToolbarBtn::MoreMenu, ToolbarIcon::More, false),
    ];

    let btn_w = toolbar::BUTTON;
    let btn_h = toolbar::BUTTON;
    let sep_w = toolbar::SEPARATOR;
    let pad_l = toolbar::LEFT; // 预留左侧 2×3 抓握点呼吸空间
    let pad_r = toolbar::RIGHT;
    let pad_y = toolbar::PAD_Y;
    let gap = toolbar::GAP;

    // 先按屏幕可用宽度排好行，再复用同一组坐标绘制和命中。
    let max_x = mon.bounds_px.width() as f32 / scale - pad_r;
    let mut positions = Vec::with_capacity(slots.len());
    let (mut x, mut y) = (pad_l, pad_y);
    let mut total_w_dip = 0.0f32;
    for slot in slots {
        let width = match slot {
            BarSlot::Btn(..) => btn_w,
            BarSlot::Sep => sep_w,
        };
        if x > pad_l && x + width > max_x {
            x = pad_l;
            y += btn_h + gap;
        }
        positions.push((x, y));
        total_w_dip = total_w_dip.max(x + width + pad_r);
        x += width + gap;
    }
    let bar_h_dip = y + btn_h + pad_y;

    let bar_px = clamp_floating_rect(
        sel_px,
        (total_w_dip * scale).round() as i32,
        (bar_h_dip * scale).round() as i32,
        (8.0 * scale).round() as i32,
        mon.bounds_px,
    );
    let bar_px = toolbar_origin
        .map(|p| {
            RectPx::new(p.x, p.y, p.x + bar_px.width(), p.y + bar_px.height())
                .clamp_within(mon.bounds_px)
        })
        .unwrap_or(bar_px);
    let bar_dip = mon.virtual_rect_to_local_dip(bar_px);
    hit_buttons.push((
        RectDip::new(
            bar_dip.left,
            bar_dip.top,
            bar_dip.left + pad_l,
            bar_dip.bottom,
        ),
        ToolbarBtn::Grip,
    ));
    draw_lumina_panel(dc, bar_dip, 10.0);
    draw_grip_dots(dc, bar_dip.left + 8.0, (bar_dip.top + bar_dip.bottom) * 0.5);

    let sep_color = rgba(15, 23, 42, 0.12);
    let sep_brush = dc.CreateSolidColorBrush(&sep_color, None).ok();
    for (slot, (x, y)) in slots.iter().zip(positions) {
        let cx = bar_dip.left + x;
        let by = bar_dip.top + y;
        match *slot {
            BarSlot::Sep => {
                if let Some(ref sb) = sep_brush {
                    let sx = cx + sep_w * 0.5;
                    dc.DrawLine(
                        D2D_POINT_2F { x: sx, y: by + 6.0 },
                        D2D_POINT_2F {
                            x: sx,
                            y: by + btn_h - 6.0,
                        },
                        sb,
                        1.0,
                        None,
                    );
                }
            }
            BarSlot::Btn(btn, icon, active) => {
                let rc = RectDip::new(cx, by, cx + btn_w, by + btn_h);
                let enabled = match btn {
                    ToolbarBtn::Undo => annotations.can_undo(),
                    ToolbarBtn::Redo => annotations.can_redo(),
                    _ => true,
                };
                let hovered = hovered_kind == Some(btn) && enabled;
                let is_primary = btn == ToolbarBtn::ConfirmCopy;
                draw_icon_toolbar_button(
                    dc,
                    d2d_factory,
                    dwrite,
                    rc,
                    icon,
                    active,
                    hovered,
                    is_primary,
                    enabled,
                );
                hit_buttons.push((rc, btn));
            }
        }
    }

    // 判断当前二级属性栏应呈现哪类工具专属控件（放在 Tooltip 之前以避让同侧冲突）
    let selected_item_kind = annotations
        .selected_id
        .and_then(|id| annotations.get_item(id))
        .map(|it| &it.kind);
    let is_text_ctx = active_tool == Some(AnnotationTool::Text)
        || text_editing
        || matches!(selected_item_kind, Some(AnnotationKind::Text { .. }));
    let is_mosaic_ctx = active_tool == Some(AnnotationTool::Mosaic)
        || matches!(
            selected_item_kind,
            Some(AnnotationKind::MosaicRect { .. } | AnnotationKind::MosaicBrush { .. })
        );
    let is_eraser_ctx = active_tool == Some(AnnotationTool::Eraser);
    let is_shape_fill_ctx = matches!(
        active_tool,
        Some(AnnotationTool::Rect | AnnotationTool::Ellipse)
    ) || matches!(
        selected_item_kind,
        Some(AnnotationKind::Rect { .. } | AnnotationKind::Ellipse { .. })
    );
    let show_sub = is_text_ctx
        || is_mosaic_ctx
        || is_eraser_ctx
        || matches!(
            active_tool,
            Some(
                AnnotationTool::Rect
                    | AnnotationTool::Ellipse
                    | AnnotationTool::Arrow
                    | AnnotationTool::Polyline
                    | AnnotationTool::Pen
                    | AnnotationTool::Highlighter
                    | AnnotationTool::StepNumber
            )
        )
        || annotations.selected_id.is_some();

    let sel_dip_for_sub = mon.virtual_rect_to_local_dip(sel_px);
    let mon_h_dip = mon.bounds_px.height() as f32 / scale;
    let bar_is_above_sel = bar_dip.bottom <= sel_dip_for_sub.top + 2.0;

    // 悬停在任意主工具图标上时，弹出精致深墨色悬浮 Tooltip（自动避让二级属性栏方向，永不遮挡）
    if let Some((hrc, hbtn)) = hover_btn {
        if let Some(tip) = hbtn.tooltip() {
            let tw = (tip.chars().count() as f32 * 10.6 + 20.0).max(76.0);
            let th = 26.0_f32;
            let mon_w_dip = mon.bounds_px.width() as f32 / scale;
            let tx =
                ((hrc.left + hrc.right - tw) * 0.5).clamp(6.0, (mon_w_dip - tw - 6.0).max(6.0));
            let ty = if bar_is_above_sel && show_sub {
                (bar_dip.bottom + 6.0).min(mon_h_dip - th - 4.0)
            } else if bar_dip.top - th - 6.0 >= 4.0 {
                bar_dip.top - th - 6.0
            } else {
                bar_dip.bottom + 6.0
            };
            draw_dark_tooltip(dc, dwrite, RectDip::new(tx, ty, tx + tw, ty + th), tip);
        }
    }

    if show_sub {
        let sub_w: f32 = if is_mosaic_ctx {
            504.0
        } else if is_text_ctx {
            396.0
        } else if is_eraser_ctx {
            286.0
        } else if is_shape_fill_ctx {
            356.0
        } else {
            296.0
        };
        let sub_h = 36.0_f32;
        let sub_y = if bar_is_above_sel {
            if bar_dip.top - 6.0 - sub_h >= 4.0 {
                bar_dip.top - 6.0 - sub_h
            } else {
                (bar_dip.bottom + 6.0).min(mon_h_dip - sub_h - 4.0)
            }
        } else if bar_dip.bottom + 6.0 + sub_h <= mon_h_dip - 4.0 {
            bar_dip.bottom + 6.0
        } else {
            (bar_dip.top - 6.0 - sub_h).max(4.0)
        };
        let sub_x = bar_dip.left.clamp(
            6.0,
            (mon.bounds_px.width() as f32 / scale - sub_w - 6.0).max(6.0),
        );
        let sub_rc = RectDip::new(sub_x, sub_y, sub_x + sub_w, sub_y + sub_h);
        draw_lumina_panel(dc, sub_rc, 9.0);

        let mut sx = sub_rc.left + 10.0;
        let cy = (sub_rc.top + sub_rc.bottom) * 0.5;

        if is_eraser_ctx {
            // 局部橡皮擦专属属性：3 档大小圆点 + 简洁提示
            for (lv, rad_vis) in [(0u8, 3.5_f32), (1u8, 5.5_f32), (2u8, 7.5_f32)] {
                let b_rc = RectDip::new(sx, sub_rc.top + 4.0, sx + 28.0, sub_rc.bottom - 4.0);
                let is_cur = match lv {
                    0 => active_style.eraser_radius <= 11.0,
                    2 => active_style.eraser_radius >= 22.0,
                    _ => active_style.eraser_radius > 11.0 && active_style.eraser_radius < 22.0,
                };
                draw_size_dot_button(
                    dc,
                    b_rc,
                    rad_vis,
                    is_cur,
                    hovered_kind == Some(ToolbarBtn::EraserSize(lv)),
                );
                hit_buttons.push((b_rc, ToolbarBtn::EraserSize(lv)));
                sx += 30.0;
            }
            let tip_rc = RectDip::new(
                sx + 6.0,
                sub_rc.top + 4.0,
                sub_rc.right - 8.0,
                sub_rc.bottom - 4.0,
            );
            draw_subbar_hint(
                dc,
                dwrite,
                tip_rc,
                &format!(
                    "局部擦除 {}px · 滚轮可调",
                    active_style.eraser_radius.round() as i32
                ),
            );
        } else {
            // 8 色圆点色板
            for (idx, &(r, g, b)) in PRESET_COLORS.iter().enumerate() {
                let dot_rc = RectDip::new(sx, cy - 9.5, sx + 19.0, cy + 9.5);
                let is_cur = active_style.r == r && active_style.g == g && active_style.b == b;
                let c = rgba(r, g, b, 1.0);
                let ring = if is_cur {
                    rgba(37, 99, 235, 1.0)
                } else {
                    rgba(15, 23, 42, 0.22)
                };
                if let (Ok(cb), Ok(rb)) = (
                    dc.CreateSolidColorBrush(&c, None),
                    dc.CreateSolidColorBrush(&ring, None),
                ) {
                    let ell = D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: sx + 9.5, y: cy },
                        radiusX: 7.0,
                        radiusY: 7.0,
                    };
                    dc.FillEllipse(&ell, &cb);
                    dc.DrawEllipse(&ell, &rb, if is_cur { 2.2 } else { 1.0 }, None);
                }
                hit_buttons.push((dot_rc, ToolbarBtn::ColorPreset(idx)));
                sx += 22.0;
            }
            sx += 6.0;

            if is_text_ctx {
                // 文字专属：A- / 当前字号 / A+ 步进调节 + 底板开关
                let btn_dec = RectDip::new(sx, sub_rc.top + 4.0, sx + 30.0, sub_rc.bottom - 4.0);
                draw_toolbar_button(
                    dc,
                    dwrite,
                    btn_dec,
                    "A-",
                    hovered_kind == Some(ToolbarBtn::FontSizeDelta(-4)),
                    false,
                    true,
                );
                hit_buttons.push((btn_dec, ToolbarBtn::FontSizeDelta(-4)));
                sx += 32.0;

                let size_lbl = format!("{}px", active_style.font_size.round() as i32);
                draw_subbar_hint(
                    dc,
                    dwrite,
                    RectDip::new(sx, sub_rc.top + 4.0, sx + 44.0, sub_rc.bottom - 4.0),
                    &size_lbl,
                );
                sx += 46.0;

                let btn_inc = RectDip::new(sx, sub_rc.top + 4.0, sx + 30.0, sub_rc.bottom - 4.0);
                draw_toolbar_button(
                    dc,
                    dwrite,
                    btn_inc,
                    "A+",
                    hovered_kind == Some(ToolbarBtn::FontSizeDelta(4)),
                    false,
                    true,
                );
                hit_buttons.push((btn_inc, ToolbarBtn::FontSizeDelta(4)));
                sx += 36.0;

                let btn_bg = RectDip::new(sx, sub_rc.top + 4.0, sx + 48.0, sub_rc.bottom - 4.0);
                draw_toolbar_button(
                    dc,
                    dwrite,
                    btn_bg,
                    "底板",
                    active_style.text_backdrop,
                    false,
                    true,
                );
                hit_buttons.push((btn_bg, ToolbarBtn::ToggleTextBackdrop));
            } else if is_mosaic_ctx {
                // 打码专属：像素 / 模糊 / 纯色(安全防破译) + 框选/涂抹 + 3 档块度圆点
                for (mode, lbl, bw) in [
                    (MosaicMode::Pixelate, "像素", 42.0_f32),
                    (MosaicMode::Blur, "模糊", 42.0_f32),
                    (MosaicMode::Solid, "纯色(安全)", 72.0_f32),
                ] {
                    let brc = RectDip::new(sx, sub_rc.top + 4.0, sx + bw, sub_rc.bottom - 4.0);
                    draw_toolbar_button(
                        dc,
                        dwrite,
                        brc,
                        lbl,
                        active_style.mosaic_mode == mode,
                        false,
                        true,
                    );
                    hit_buttons.push((brc, ToolbarBtn::SetMosaicMode(mode)));
                    sx += bw + 4.0;
                }
                let shape_rc =
                    RectDip::new(sx + 2.0, sub_rc.top + 4.0, sx + 48.0, sub_rc.bottom - 4.0);
                draw_toolbar_button(
                    dc,
                    dwrite,
                    shape_rc,
                    if active_style.mosaic_brush {
                        "涂抹"
                    } else {
                        "框选"
                    },
                    active_style.mosaic_brush,
                    false,
                    true,
                );
                hit_buttons.push((shape_rc, ToolbarBtn::ToggleMosaicBrush));
                sx += 54.0;

                for (lv, rad_vis) in [(0u8, 3.0_f32), (1u8, 4.8_f32), (2u8, 6.6_f32)] {
                    let b_rc = RectDip::new(sx, sub_rc.top + 4.0, sx + 26.0, sub_rc.bottom - 4.0);
                    let is_cur = match lv {
                        0 => active_style.mosaic_block <= 8,
                        2 => active_style.mosaic_block >= 15,
                        _ => active_style.mosaic_block > 8 && active_style.mosaic_block < 15,
                    };
                    draw_size_dot_button(
                        dc,
                        b_rc,
                        rad_vis,
                        is_cur,
                        hovered_kind == Some(ToolbarBtn::StrokeLevel(lv)),
                    );
                    hit_buttons.push((b_rc, ToolbarBtn::StrokeLevel(lv)));
                    sx += 28.0;
                }
            } else {
                // 常规绘图：3 个不同直径的精致圆点代表线宽 + 可选实心开关
                for (lv, rad_vis) in [(0u8, 2.8_f32), (1u8, 4.6_f32), (2u8, 6.6_f32)] {
                    let b_rc = RectDip::new(sx, sub_rc.top + 4.0, sx + 28.0, sub_rc.bottom - 4.0);
                    let is_cur = match lv {
                        0 => active_style.stroke_width <= 2.5,
                        2 => active_style.stroke_width >= 5.5,
                        _ => active_style.stroke_width > 2.5 && active_style.stroke_width < 5.5,
                    };
                    draw_size_dot_button(
                        dc,
                        b_rc,
                        rad_vis,
                        is_cur,
                        hovered_kind == Some(ToolbarBtn::StrokeLevel(lv)),
                    );
                    hit_buttons.push((b_rc, ToolbarBtn::StrokeLevel(lv)));
                    sx += 30.0;
                }
                if is_shape_fill_ctx {
                    let t_rc =
                        RectDip::new(sx + 4.0, sub_rc.top + 4.0, sx + 54.0, sub_rc.bottom - 4.0);
                    draw_toolbar_button(
                        dc,
                        dwrite,
                        t_rc,
                        if active_style.filled {
                            "实心"
                        } else {
                            "描边"
                        },
                        active_style.filled,
                        false,
                        true,
                    );
                    hit_buttons.push((t_rc, ToolbarBtn::ToggleFill));
                }
            }
        }
    }

    // 原位翻译或 OCR/二维码 顶部紧凑控制条
    if translate_mode_active || ocr_mode_active {
        let sel_dip = mon.virtual_rect_to_local_dip(sel_px);
        let ctrl_h = 34.0_f32;
        // 靠近屏幕顶部时把译图操作放到主工具条下方，避免遮住正文第一行。
        let above = sel_dip.top.min(bar_dip.top);
        let below = sel_dip.bottom.max(bar_dip.bottom);
        let mut items: Vec<(ToolbarBtn, String, bool)> = Vec::new();
        if translate_mode_active {
            if show_translated {
                items.push((ToolbarBtn::CopyTranslationImage, "复制译图".into(), true));
                items.push((ToolbarBtn::SaveTranslationImage, "保存译图".into(), false));
            }
            if !source_label.is_empty() {
                items.insert(0, (ToolbarBtn::SwitchSource, source_label.into(), true));
            }
            if show_translated {
                items.push((ToolbarBtn::ReadTranslation, "对照".into(), false));
            }
            items.push((
                ToolbarBtn::PickSourceLang,
                format!("{} ▾", lang_display_label(source_lang)),
                false,
            ));
            items.push((
                ToolbarBtn::PickTargetLang,
                format!("→ {} ▾", lang_display_label(target_lang)),
                true,
            ));
            items.push((
                ToolbarBtn::ToggleOrigTrans,
                if show_translated {
                    "看原图(Tab)".to_string()
                } else {
                    "看译图(Tab)".to_string()
                },
                false,
            ));
            if ocr_sel_char_count > 0 {
                items.push((
                    ToolbarBtn::CopySelectedText,
                    format!("复制选中({ocr_sel_char_count}字)"),
                    true,
                ));
            }
            items.push((
                ToolbarBtn::CopyAllText,
                if show_translated {
                    "复制译文"
                } else {
                    "复制原文"
                }
                .to_string(),
                false,
            ));
        } else {
            items.push((
                ToolbarBtn::PickSourceLang,
                format!("识别:{} ▾", lang_display_label(source_lang)),
                false,
            ));
            if ocr_sel_char_count > 0 {
                items.push((
                    ToolbarBtn::CopySelectedText,
                    format!("复制选中({ocr_sel_char_count}字)"),
                    true,
                ));
            }
            items.push((ToolbarBtn::CopyAllText, "复制全文".to_string(), false));
            items.push((ToolbarBtn::TranslateInPlace, "原位翻译".to_string(), false));
            for (qi, qr) in qr_codes.iter().enumerate().take(2) {
                items.push((ToolbarBtn::CopyQr(qi), "复制码内容".to_string(), false));
                if qr.is_url {
                    items.push((ToolbarBtn::OpenQrUrl(qi), "打开链接".to_string(), true));
                }
            }
        }
        let btn_ws: Vec<f32> = items
            .iter()
            .map(|(_, s, _)| (s.chars().count() as f32 * 10.6 + 18.0).max(62.0))
            .collect();
        let max_width = (mon.bounds_px.width() as f32 / scale - 16.).max(120.);
        let mut rows = Vec::new();
        let mut x = 6.;
        let mut line = 0;
        let mut ctrl_w = 0.0f32;
        for ((btn, label, hl), bw) in items.into_iter().zip(btn_ws) {
            if x > 6. && x + bw + 6. > max_width {
                line += 1;
                x = 6.;
            }
            rows.push((btn, label, hl, bw, x, line));
            ctrl_w = ctrl_w.max(x + bw + 6.);
            x += bw + 4.;
        }
        let ctrl_h = ctrl_h * (line + 1) as f32;
        let ctrl_y = if above >= ctrl_h + 52. {
            above - ctrl_h - 6.
        } else if below + ctrl_h + 12. <= mon.bounds_px.height() as f32 / scale {
            below + 6.
        } else if bar_dip.top < ctrl_h + 14. && bar_dip.bottom + ctrl_h + 6. <= mon_h_dip {
            bar_dip.bottom + 6.
        } else {
            (bar_dip.top - ctrl_h - 6.).max(8.)
        };
        let ctrl_x = sel_dip.left.clamp(8., (max_width + 8. - ctrl_w).max(8.));
        draw_lumina_panel(
            dc,
            RectDip::new(ctrl_x, ctrl_y, ctrl_x + ctrl_w, ctrl_y + ctrl_h),
            8.,
        );
        for (btn, label, hl, bw, x, line) in rows {
            let x = x + ctrl_x;
            let top = ctrl_y + line as f32 * 34. + 4.;
            let brc = RectDip::new(x, top, x + bw, top + 26.);
            draw_toolbar_button(dc, dwrite, brc, &label, hl, hovered_kind == Some(btn), true);
            hit_buttons.push((brc, btn));
        }
    }
}

pub(super) unsafe fn draw_size_dot_button(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    rc: RectDip,
    radius: f32,
    active: bool,
    hovered: bool,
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
    if active {
        if let Ok(fb) = dc.CreateSolidColorBrush(&rgba(37, 99, 235, 0.14), None) {
            dc.FillRoundedRectangle(&rr, &fb);
        }
    } else if hovered {
        if let Ok(fb) = dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.07), None) {
            dc.FillRoundedRectangle(&rr, &fb);
        }
    }
    let dot_c = if active {
        rgba(37, 99, 235, 1.0)
    } else {
        rgba(51, 65, 85, 0.85)
    };
    if let Ok(db) = dc.CreateSolidColorBrush(&dot_c, None) {
        let ell = D2D1_ELLIPSE {
            point: D2D_POINT_2F {
                x: (rc.left + rc.right) * 0.5,
                y: (rc.top + rc.bottom) * 0.5,
            },
            radiusX: radius,
            radiusY: radius,
        };
        dc.FillEllipse(&ell, &db);
    }
}

pub(super) unsafe fn draw_subbar_hint(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    rc: RectDip,
    text: &str,
) {
    if let Ok(ib) = dc.CreateSolidColorBrush(&rgba(51, 65, 85, 0.92), None) {
        let fam = to_wide_null("Microsoft YaHei UI");
        let loc = to_wide_null("zh-CN");
        if let Ok(fmt) = dwrite.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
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
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                },
                &ib,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

pub(super) unsafe fn draw_toolbar_button(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    rc: RectDip,
    label: &str,
    active: bool,
    primary_accent: bool,
    enabled: bool,
) {
    let d2d_rc = D2D_RECT_F {
        left: rc.left,
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
    };
    let rr = D2D1_ROUNDED_RECT {
        rect: d2d_rc,
        radiusX: 6.0,
        radiusY: 6.0,
    };
    if primary_accent {
        let fill = rgba(37, 99, 235, 0.95);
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
    }

    let text_c = if primary_accent {
        rgba(255, 255, 255, 1.0)
    } else if !enabled {
        rgba(100, 116, 139, 0.45)
    } else if active {
        rgba(37, 99, 235, 1.0)
    } else {
        rgba(15, 23, 42, 0.92)
    };
    if let Ok(tb) = dc.CreateSolidColorBrush(&text_c, None) {
        let fam = to_wide_null("Microsoft YaHei UI");
        let loc = to_wide_null("zh-CN");
        if let Ok(fmt) = dwrite.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            if active || primary_accent {
                DWRITE_FONT_WEIGHT_BOLD
            } else {
                DWRITE_FONT_WEIGHT_SEMI_BOLD
            },
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.5,
            PCWSTR(loc.as_ptr()),
        ) {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let wide: Vec<u16> = label.encode_utf16().collect();
            dc.DrawText(
                &wide,
                &fmt,
                &d2d_rc,
                &tb,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

pub(super) unsafe fn draw_frosted_pill(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    rc: RectDip,
    text: &str,
    accent_border: bool,
) {
    draw_lumina_panel(dc, rc, 7.0);
    if accent_border {
        let bd = rgba(37, 99, 235, 0.35);
        if let Ok(bb) = dc.CreateSolidColorBrush(&bd, None) {
            dc.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: rc.left,
                        top: rc.top,
                        right: rc.right,
                        bottom: rc.bottom,
                    },
                    radiusX: 7.0,
                    radiusY: 7.0,
                },
                &bb,
                1.0,
                None,
            );
        }
    }
    let ink = rgba(15, 23, 42, 0.94);
    if let Ok(ib) = dc.CreateSolidColorBrush(&ink, None) {
        let fam = to_wide_null("Microsoft YaHei UI");
        let loc = to_wide_null("zh-CN");
        if let Ok(fmt) = dwrite.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.5,
            PCWSTR(loc.as_ptr()),
        ) {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let wide: Vec<u16> = text.encode_utf16().collect();
            dc.DrawText(
                &wide,
                &fmt,
                &D2D_RECT_F {
                    left: rc.left + 4.0,
                    top: rc.top,
                    right: rc.right - 4.0,
                    bottom: rc.bottom,
                },
                &ib,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}
