use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_single_monitor_overlay(
    win: &mut MonitorOverlayWindow,
    gpu: &SharedGpu,
    snapshot: &DesktopSnapshot,
    session: &CaptureSession,
    annotations: &AnnotationDoc,
    guides: alignment::Guides,
    active_tool: Option<AnnotationTool>,
    active_style: AnnotationStyle,
    preview_item: Option<&crate::annotate::AnnotationItem>,
    text_edit: Option<&ActiveTextEdit>,
    mosaiced_sel_img: Option<&BgraImage>,
    live_patch: Option<&LiveMaskPatch>,
    hover_btn: Option<(RectDip, ToolbarBtn)>,
    hover_local_px: Option<(f32, f32)>,
    ocr_mode_active: bool,
    ocr_doc: Option<&OcrDocument>,
    ocr_glyphs: &[OcrSelectableGlyph],
    ocr_sel_range: Option<(usize, usize)>,
    active_sel_char_count: usize,
    qr_codes: &[QrDetection],
    translate_mode_active: bool,
    show_translated: bool,
    overlay_layouts: &[OverlayBlockLayout],
    trans_glyphs: &[OcrSelectableGlyph],
    trans_sel_range: Option<(usize, usize)>,
    source_lang: &str,
    target_lang: &str,
    source_label: &str,
    status_toast: Option<&str>,
    is_toolbar_monitor: bool,
    toolbar_origin: Option<PointPx>,
) -> Result<(), String> {
    let mon = win.monitor;
    let scale = mon.scale_factor();
    let w_dip = mon.bounds_px.width() as f32 / scale;
    let h_dip = mon.bounds_px.height() as f32 / scale;
    let dc = &win.surface.dc;

    unsafe {
        dc.BeginDraw();
        dc.SetTransform(&Matrix3x2::identity());

        // 1. 冻结桌面原图背景
        let full_rc = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: w_dip,
            bottom: h_dip,
        };
        dc.DrawBitmap(
            &win.bg_bitmap,
            Some(&full_rc),
            1.0,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            None,
            None,
        );

        // 2. 四块镂空轻柔暗罩（聚焦选区或智能吸附框）
        let active_rect_px = session
            .selection_px
            .or_else(|| session.current_hover_rect());
        let mask_color = rgba(15, 23, 42, 0.42);
        if let Ok(mask_brush) = dc.CreateSolidColorBrush(&mask_color, None) {
            if let Some(sel_px) = active_rect_px {
                let clipped = sel_px.intersect(mon.bounds_px);
                if clipped.is_empty() {
                    dc.FillRectangle(&full_rc, &mask_brush);
                } else {
                    let s = mon.virtual_rect_to_local_dip(clipped);
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: 0.0,
                            top: 0.0,
                            right: w_dip,
                            bottom: s.top,
                        },
                        &mask_brush,
                    );
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: 0.0,
                            top: s.bottom,
                            right: w_dip,
                            bottom: h_dip,
                        },
                        &mask_brush,
                    );
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: 0.0,
                            top: s.top,
                            right: s.left,
                            bottom: s.bottom,
                        },
                        &mask_brush,
                    );
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: s.right,
                            top: s.top,
                            right: w_dip,
                            bottom: s.bottom,
                        },
                        &mask_brush,
                    );
                }
            } else {
                dc.FillRectangle(&full_rc, &mask_brush);
            }
        }

        // 3. 选区内容层：实时马赛克/安全纯色遮盖 -> 原位译文层 -> OCR 自由划选层 -> 分层矢量标注（含局部橡皮擦）-> 内联文字编辑器
        if let Some(sel_px) = session.selection_px {
            let sel_dip = mon.virtual_rect_to_local_dip(sel_px);
            let m_sel = Matrix3x2 {
                M11: 1.0 / scale,
                M12: 0.0,
                M21: 0.0,
                M22: 1.0 / scale,
                M31: sel_dip.left,
                M32: sel_dip.top,
            };
            dc.SetTransform(&m_sel);

            if let Some(m_img) = mosaiced_sel_img {
                if win.mask_texture.is_none() {
                    win.mask_texture =
                        SharedGpu::create_bitmap_bgra(dc, m_img.width, m_img.height, &m_img.pixels)
                            .ok();
                }
                if win.mask_texture.is_none() {
                    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(0, 0, 0, 1.), None) {
                        dc.FillRectangle(
                            &D2D_RECT_F {
                                left: 0.,
                                top: 0.,
                                right: m_img.width as f32,
                                bottom: m_img.height as f32,
                            },
                            &b,
                        );
                    }
                }
                if let Some(mbmp) = win.mask_texture.as_ref() {
                    dc.DrawBitmap(
                        mbmp,
                        Some(&D2D_RECT_F {
                            left: 0.0,
                            top: 0.0,
                            right: m_img.width as f32,
                            bottom: m_img.height as f32,
                        }),
                        1.0,
                        D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                        None,
                        None,
                    );
                }
            }

            // 矩形马赛克/模糊拖拽时的局部贴片：按需扩容小纹理并只拷贝几十 KB 局部像素，松手立即释放。
            if let Some(patch) = live_patch {
                let pw = patch.image.width;
                let ph = patch.image.height;
                if pw > 0 && ph > 0 {
                    let need_alloc = win
                        .preview_patch_texture
                        .as_ref()
                        .is_none_or(|(cw, ch, _)| *cw < pw || *ch < ph);
                    if need_alloc {
                        let cap_w = pw
                            .div_ceil(64)
                            .saturating_mul(64)
                            .max(64)
                            .min(sel_px.width().max(1) as u32);
                        let cap_h = ph
                            .div_ceil(64)
                            .saturating_mul(64)
                            .max(64)
                            .min(sel_px.height().max(1) as u32);
                        win.preview_patch_texture =
                            SharedGpu::create_empty_bitmap_bgra(dc, cap_w.max(pw), cap_h.max(ph))
                                .ok()
                                .map(|bmp| (cap_w.max(pw), cap_h.max(ph), bmp));
                    }
                    if let Some((_, _, pbmp)) = win.preview_patch_texture.as_ref() {
                        let dst_u = D2D_RECT_U {
                            left: 0,
                            top: 0,
                            right: pw,
                            bottom: ph,
                        };
                        if pbmp
                            .CopyFromMemory(
                                Some(&dst_u),
                                patch.image.pixels.as_ptr().cast(),
                                pw * 4,
                            )
                            .is_ok()
                        {
                            let dst_f = D2D_RECT_F {
                                left: patch.rect.left as f32,
                                top: patch.rect.top as f32,
                                right: patch.rect.right as f32,
                                bottom: patch.rect.bottom as f32,
                            };
                            let src_f = D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: pw as f32,
                                bottom: ph as f32,
                            };
                            dc.DrawBitmap(
                                pbmp,
                                Some(&dst_f),
                                1.0,
                                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                                Some(&src_f),
                                None,
                            );
                        }
                    }
                }
            } else {
                win.preview_patch_texture = None;
            }

            if translate_mode_active
                && show_translated
                && !overlay_layouts.is_empty()
                && !is_key_down(32)
            {
                draw_translation_overlay_d2d(dc, &gpu.dwrite_factory, overlay_layouts, &[]);
                if let Some((a, b)) = trans_sel_range {
                    let hi = rgba(37, 99, 235, 0.34);
                    let bd = rgba(37, 99, 235, 0.88);
                    if let (Ok(hb), Ok(bb)) = (
                        dc.CreateSolidColorBrush(&hi, None),
                        dc.CreateSolidColorBrush(&bd, None),
                    ) {
                        for r in selected_line_rects(trans_glyphs, a, b) {
                            let rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: r.left as f32 - 1.0,
                                    top: r.top as f32 - 1.0,
                                    right: r.right as f32 + 1.0,
                                    bottom: r.bottom as f32 + 1.0,
                                },
                                radiusX: 3.0,
                                radiusY: 3.0,
                            };
                            dc.FillRoundedRectangle(&rr, &hb);
                            dc.DrawRoundedRectangle(&rr, &bb, 1.0, None);
                        }
                    }
                }
            }

            if ocr_mode_active || (translate_mode_active && !show_translated) {
                // 极淡识别行提示底框 + 精准自由划选蓝底高亮（绝不整段硬框）
                if let Some(doc) = ocr_doc {
                    let subtle_fill = rgba(37, 99, 235, 0.06);
                    let subtle_bd = rgba(37, 99, 235, 0.28);
                    if let (Ok(sf), Ok(sb)) = (
                        dc.CreateSolidColorBrush(&subtle_fill, None),
                        dc.CreateSolidColorBrush(&subtle_bd, None),
                    ) {
                        for line in &doc.lines {
                            let r = line.rect_px;
                            let rc = D2D_RECT_F {
                                left: r.left as f32,
                                top: r.top as f32,
                                right: r.right as f32,
                                bottom: r.bottom as f32,
                            };
                            dc.FillRectangle(&rc, &sf);
                            dc.DrawRectangle(&rc, &sb, 0.8, None);
                        }
                    }
                }
                if let Some((a, b)) = ocr_sel_range {
                    let hi = rgba(37, 99, 235, 0.34);
                    let bd = rgba(37, 99, 235, 0.88);
                    if let (Ok(hb), Ok(bb)) = (
                        dc.CreateSolidColorBrush(&hi, None),
                        dc.CreateSolidColorBrush(&bd, None),
                    ) {
                        for r in selected_line_rects(ocr_glyphs, a, b) {
                            let rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: r.left as f32 - 1.0,
                                    top: r.top as f32 - 1.0,
                                    right: r.right as f32 + 1.0,
                                    bottom: r.bottom as f32 + 1.0,
                                },
                                radiusX: 3.0,
                                radiusY: 3.0,
                            };
                            dc.FillRoundedRectangle(&rr, &hb);
                            dc.DrawRoundedRectangle(&rr, &bb, 1.0, None);
                        }
                    }
                }
                if !qr_codes.is_empty() {
                    let g = rgba(34, 197, 94, 0.92);
                    if let Ok(gb) = dc.CreateSolidColorBrush(&g, None) {
                        for qr in qr_codes {
                            let r = qr.rect_px;
                            dc.DrawRectangle(
                                &D2D_RECT_F {
                                    left: r.left as f32,
                                    top: r.top as f32,
                                    right: r.right as f32,
                                    bottom: r.bottom as f32,
                                },
                                &gb,
                                2.4,
                                None,
                            );
                        }
                    }
                }
            }

            draw_annotations_d2d_layered(
                dc,
                gpu,
                annotations,
                preview_item,
                Some((sel_px.width() as u32, sel_px.height() as u32)),
                active_tool.is_some() || annotations.selected_id.is_some(),
            );
            guides.draw(dc, sel_px.width() as f32, sel_px.height() as f32);
            // 激活橡皮擦且鼠标悬停在选区内时，未按下也实时显示清晰的圆形橡皮光标轮廓。
            if active_tool == Some(AnnotationTool::Eraser) && preview_item.is_none() {
                if let Some((hx, hy)) = hover_local_px {
                    if hx >= 0.0
                        && hy >= 0.0
                        && hx <= sel_px.width() as f32
                        && hy <= sel_px.height() as f32
                    {
                        let white = rgba(255, 255, 255, 0.95);
                        let dark = rgba(15, 23, 42, 0.82);
                        if let (Ok(wb), Ok(db)) = (
                            dc.CreateSolidColorBrush(&white, None),
                            dc.CreateSolidColorBrush(&dark, None),
                        ) {
                            let ell = D2D1_ELLIPSE {
                                point: D2D_POINT_2F { x: hx, y: hy },
                                radiusX: active_style.eraser_radius,
                                radiusY: active_style.eraser_radius,
                            };
                            dc.DrawEllipse(&ell, &wb, 2.5, None);
                            dc.DrawEllipse(&ell, &db, 1.2, None);
                        }
                    }
                }
            }
            if let Some(te) = text_edit {
                draw_inline_text_editor(dc, &gpu.dwrite_factory, te, active_style);
            }

            dc.SetTransform(&Matrix3x2::identity());
        }

        // 4. 选区强调蓝边框、8 个控点与顶部尺寸胶囊
        if let Some(active_px) = active_rect_px {
            let clipped = active_px.intersect(mon.bounds_px);
            if !clipped.is_empty() {
                let s = mon.virtual_rect_to_local_dip(clipped);
                let blue = rgba(37, 99, 235, 0.96);
                let white = rgba(255, 255, 255, 1.0);
                if let (Ok(bb), Ok(wb)) = (
                    dc.CreateSolidColorBrush(&blue, None),
                    dc.CreateSolidColorBrush(&white, None),
                ) {
                    dc.DrawRectangle(
                        &D2D_RECT_F {
                            left: s.left,
                            top: s.top,
                            right: s.right,
                            bottom: s.bottom,
                        },
                        &bb,
                        1.8,
                        None,
                    );
                    if session.selection_px.is_some() {
                        let cx = (s.left + s.right) * 0.5;
                        let cy = (s.top + s.bottom) * 0.5;
                        for (hx, hy) in [
                            (s.left, s.top),
                            (cx, s.top),
                            (s.right, s.top),
                            (s.right, cy),
                            (s.right, s.bottom),
                            (cx, s.bottom),
                            (s.left, s.bottom),
                            (s.left, cy),
                        ] {
                            let ell = D2D1_ELLIPSE {
                                point: D2D_POINT_2F { x: hx, y: hy },
                                radiusX: 4.0,
                                radiusY: 4.0,
                            };
                            dc.FillEllipse(&ell, &wb);
                            dc.DrawEllipse(&ell, &bb, 1.5, None);
                        }
                    }
                }
                // 左上尺寸小胶囊
                let dim_text = format!("{} × {}", active_px.width(), active_px.height());
                let badge_y = if s.top >= 28.0 {
                    s.top - 26.0
                } else {
                    s.top + 6.0
                };
                draw_frosted_pill(
                    dc,
                    &gpu.dwrite_factory,
                    RectDip::new(s.left, badge_y, s.left + 92.0, badge_y + 22.0),
                    &dim_text,
                    false,
                );
            }
        }

        // 5. 11×11 物理像素放大镜 + 取色器（悬停态或正在拖拽框选/缩放时显示在光标所在屏）
        let show_mag = matches!(
            session.phase,
            CapturePhase::HoverDetect
                | CapturePhase::DraggingNew
                | CapturePhase::ResizingSelection(_)
        ) && mon.bounds_px.contains(session.cursor_px);
        if show_mag {
            draw_magnifier(
                dc,
                &gpu.dwrite_factory,
                snapshot,
                session,
                mon,
                w_dip,
                h_dip,
            );
        }

        // 6. PixPin 风格高清矢量图标悬浮主工具条、智能动态二级属性条、悬浮 Tooltip 与翻译/OCR 控制条
        if is_toolbar_monitor {
            if let Some(sel_px) = session.selection_px {
                if session.phase == CapturePhase::Selected {
                    draw_toolbar_and_subbars(
                        dc,
                        &gpu.d2d_factory,
                        &gpu.dwrite_factory,
                        mon,
                        sel_px,
                        active_tool,
                        active_style,
                        annotations,
                        text_edit.is_some(),
                        hover_btn,
                        ocr_mode_active,
                        active_sel_char_count,
                        qr_codes,
                        translate_mode_active,
                        show_translated,
                        source_lang,
                        target_lang,
                        source_label,
                        toolbar_origin,
                        &mut win.hit_buttons,
                    );
                }
            }
            if let Some(toast) = status_toast {
                let tw = (toast.chars().count() as f32 * 11.0 + 28.0)
                    .clamp(160.0, (w_dip - 40.0).max(160.0));
                let left = (w_dip - tw) * 0.5;
                let top = if translate_mode_active
                    && session
                        .selection_px
                        .is_some_and(|r| mon.virtual_rect_to_local_dip(r).top < 50.0)
                {
                    (h_dip - 40.0).max(0.0)
                } else {
                    18.0
                };
                draw_frosted_pill(
                    dc,
                    &gpu.dwrite_factory,
                    RectDip::new(left, top, left + tw, top + 28.0),
                    toast,
                    true,
                );
            }
        }

        dc.EndDraw(None, None)
            .map_err(|e| format!("绘制选区失败 {e}"))?;
        win.surface.present(gpu)
    }
}

pub(super) unsafe fn draw_inline_text_editor(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    edit: &ActiveTextEdit,
    style: AnnotationStyle,
) {
    let chars: Vec<char> = edit.input.text.chars().collect();
    let cur = edit.input.cursor.min(chars.len());
    let prefix: String = chars[..cur].iter().collect();
    let suffix: String = chars[cur..].iter().collect();
    let display = if edit.input.ime_composing {
        format!("{prefix}[{}]|{suffix}", edit.input.ime_comp_str)
    } else {
        format!("{prefix}|{suffix}")
    };
    let max_line_units = display
        .split('\n')
        .map(|l| {
            l.chars()
                .map(|c| if c.is_ascii() { 0.62_f32 } else { 1.06_f32 })
                .sum::<f32>()
        })
        .fold(3.0_f32, f32::max);
    let w = (max_line_units * style.font_size + 28.0).clamp(110.0, 960.0);
    let lines = display.split('\n').count().max(1) as f32;
    let h = (lines * style.font_size * 1.42 + 16.0).max(style.font_size + 18.0);
    let rc = D2D_RECT_F {
        left: edit.pos_local_px.0,
        top: edit.pos_local_px.1,
        right: edit.pos_local_px.0 + w,
        bottom: edit.pos_local_px.1 + h,
    };
    let bg = rgba(255, 255, 255, 0.90);
    let bd = rgba(37, 99, 235, 0.92);
    let ink = rgba(style.r, style.g, style.b, 1.0);
    if let (Ok(bg_b), Ok(bd_b), Ok(ink_b)) = (
        dc.CreateSolidColorBrush(&bg, None),
        dc.CreateSolidColorBrush(&bd, None),
        dc.CreateSolidColorBrush(&ink, None),
    ) {
        let rr = D2D1_ROUNDED_RECT {
            rect: rc,
            radiusX: 6.0,
            radiusY: 6.0,
        };
        dc.FillRoundedRectangle(&rr, &bg_b);
        dc.DrawRoundedRectangle(&rr, &bd_b, 1.4, None);

        let fam = to_wide_null("Microsoft YaHei UI");
        let loc = to_wide_null("zh-CN");
        if let Ok(fmt) = dwrite.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            style.font_size,
            PCWSTR(loc.as_ptr()),
        ) {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let wide: Vec<u16> = display.encode_utf16().collect();
            dc.DrawText(
                &wide,
                &fmt,
                &D2D_RECT_F {
                    left: rc.left + 6.0,
                    top: rc.top + 4.0,
                    right: rc.right - 6.0,
                    bottom: rc.bottom - 4.0,
                },
                &ink_b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

pub(super) unsafe fn draw_magnifier(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    snapshot: &DesktopSnapshot,
    session: &CaptureSession,
    mon: MonitorInfo,
    w_dip: f32,
    h_dip: f32,
) {
    let (cx, cy) = mon.virtual_px_to_local_dip(session.cursor_px);
    let card_w = 148.0_f32;
    let card_h = 158.0_f32;
    let left = if cx + 22.0 + card_w <= w_dip - 8.0 {
        cx + 22.0
    } else {
        (cx - 22.0 - card_w).max(8.0)
    };
    let top = if cy + 22.0 + card_h <= h_dip - 8.0 {
        cy + 22.0
    } else {
        (cy - 22.0 - card_h).max(8.0)
    };

    let bg = rgba(255, 255, 255, 0.90);
    let bd = rgba(15, 23, 42, 0.14);
    let grid_c = rgba(15, 23, 42, 0.08);
    let accent = rgba(37, 99, 235, 0.95);
    let ink = rgba(15, 23, 42, 0.95);
    let sub = rgba(71, 85, 105, 0.85);
    let (Ok(bg_b), Ok(bd_b), Ok(gr_b), Ok(ac_b), Ok(ink_b), Ok(sub_b)) = (
        dc.CreateSolidColorBrush(&bg, None),
        dc.CreateSolidColorBrush(&bd, None),
        dc.CreateSolidColorBrush(&grid_c, None),
        dc.CreateSolidColorBrush(&accent, None),
        dc.CreateSolidColorBrush(&ink, None),
        dc.CreateSolidColorBrush(&sub, None),
    ) else {
        return;
    };

    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left,
            top,
            right: left + card_w,
            bottom: top + card_h,
        },
        radiusX: 10.0,
        radiusY: 10.0,
    };
    dc.FillRoundedRectangle(&rr, &bg_b);
    dc.DrawRoundedRectangle(&rr, &bd_b, 1.0, None);

    // 11×11 物理像素放大格（单笔刷 SetColor 复用，杜绝每帧 121 次 Brush 分配开销）
    let cell = 10.0_f32;
    let gx0 = left + 19.0;
    let gy0 = top + 10.0;
    if let Ok(pb) = dc.CreateSolidColorBrush(&rgba(240, 240, 240, 1.0), None) {
        for dy in -5..=5 {
            for dx in -5..=5 {
                let p = PointPx::new(session.cursor_px.x + dx, session.cursor_px.y + dy);
                let (r, g, b) = snapshot.sample_pixel_rgb(p).unwrap_or((240, 240, 240));
                pb.SetColor(&rgba(r, g, b, 1.0));
                let x = gx0 + (dx + 5) as f32 * cell;
                let y = gy0 + (dy + 5) as f32 * cell;
                let cell_rc = D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + cell,
                    bottom: y + cell,
                };
                dc.FillRectangle(&cell_rc, &pb);
                dc.DrawRectangle(&cell_rc, &gr_b, 0.5, None);
            }
        }
    }
    // 中心目标像素高亮框
    let center_rc = D2D_RECT_F {
        left: gx0 + 5.0 * cell,
        top: gy0 + 5.0 * cell,
        right: gx0 + 6.0 * cell,
        bottom: gy0 + 6.0 * cell,
    };
    dc.DrawRectangle(&center_rc, &ac_b, 1.6, None);

    let (r, g, b) = snapshot
        .sample_pixel_rgb(session.cursor_px)
        .unwrap_or((0, 0, 0));
    let color_str = format_color(r, g, b, session.color_format);
    let info1 = format!(
        "({}, {})  {color_str}",
        session.cursor_px.x, session.cursor_px.y
    );
    let fam = to_wide_null("Cascadia Mono");
    let loc = to_wide_null("en-US");
    if let Ok(fmt) = dwrite.CreateTextFormat(
        PCWSTR(fam.as_ptr()),
        None,
        DWRITE_FONT_WEIGHT_SEMI_BOLD,
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        10.5,
        PCWSTR(loc.as_ptr()),
    ) {
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let w1: Vec<u16> = info1.encode_utf16().collect();
        dc.DrawText(
            &w1,
            &fmt,
            &D2D_RECT_F {
                left: left + 4.0,
                top: top + 124.0,
                right: left + card_w - 4.0,
                bottom: top + 140.0,
            },
            &ink_b,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    let fam_cn = to_wide_null("Microsoft YaHei UI");
    let loc_cn = to_wide_null("zh-CN");
    if let Ok(fmt2) = dwrite.CreateTextFormat(
        PCWSTR(fam_cn.as_ptr()),
        None,
        DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        9.5,
        PCWSTR(loc_cn.as_ptr()),
    ) {
        let _ = fmt2.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let hint: Vec<u16> = "C 复制色值 · Shift 切换".encode_utf16().collect();
        dc.DrawText(
            &hint,
            &fmt2,
            &D2D_RECT_F {
                left: left + 4.0,
                top: top + 140.0,
                right: left + card_w - 4.0,
                bottom: top + 155.0,
            },
            &sub_b,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}
