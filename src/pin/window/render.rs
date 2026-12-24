use super::*;

pub(super) unsafe fn draw_selection_highlight_rects(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    rects: &[RectPx],
) {
    if rects.is_empty() {
        return;
    }
    let hi = rgba(37, 99, 235, 0.34);
    let bd = rgba(37, 99, 235, 0.88);
    if let (Ok(hb), Ok(bb)) = (
        dc.CreateSolidColorBrush(&hi, None),
        dc.CreateSolidColorBrush(&bd, None),
    ) {
        for &r in rects {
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

pub(super) fn draw_pin_translation(
    pin: &LivePinWindow,
    gpu: &SharedGpu,
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    selected: &[usize],
    draw_interactive_selection: bool,
) {
    let tf = pin.orientation;
    let (w, h) = (pin.doc.base_image.width, pin.doc.base_image.height);
    let (ox, oy) = tf.view_to_base_px(0., 0., w, h);
    let (ax, ay) = tf.view_to_base_px(1., 0., w, h);
    let (bx, by) = tf.view_to_base_px(0., 1., w, h);
    let inv = Matrix3x2 {
        M11: ax - ox,
        M12: ay - oy,
        M21: bx - ox,
        M22: by - oy,
        M31: ox,
        M32: oy,
    };
    unsafe {
        let mut old = Matrix3x2::identity();
        dc.GetTransform(&mut old);
        dc.SetTransform(&(inv * old));
        draw_translation_overlay_d2d(dc, &gpu.dwrite_factory, &pin.overlay_layouts, selected);
        if draw_interactive_selection {
            if pin.doc.text_select_mode {
                let hint_bd = rgba(37, 99, 235, 0.28);
                if let Ok(sb) = dc.CreateSolidColorBrush(&hint_bd, None) {
                    for l in &pin.overlay_layouts {
                        let r = l.render_rect_px;
                        dc.DrawRectangle(
                            &D2D_RECT_F {
                                left: r.left as f32,
                                top: r.top as f32,
                                right: r.right as f32,
                                bottom: r.bottom as f32,
                            },
                            &sb,
                            0.8,
                            None,
                        );
                    }
                }
            }
            let rects = pin.doc.active_trans_selected_rects();
            draw_selection_highlight_rects(dc, &rects);
        }
        dc.SetTransform(&old);
    }
}
pub(super) fn export_pin_final_image(
    pin: &LivePinWindow,
    gpu: &SharedGpu,
) -> Result<Arc<BgraImage>, String> {
    let trans = pin.doc.show_translated && !pin.overlay_layouts.is_empty();
    let img = if !trans && pin.doc.annotations.is_empty() {
        pin.doc.base_image.clone()
    } else if !trans {
        Arc::new(bake_annotations_only(
            gpu,
            &pin.doc.base_image,
            &pin.doc.annotations,
        )?)
    } else {
        Arc::new(bake_document_to_bgra(
            gpu,
            &pin.doc.base_image,
            &pin.doc.annotations,
            |dc| {
                draw_pin_translation(pin, gpu, dc, &[], false);
            },
        )?)
    };
    Ok(orient(img, pin.doc.transform))
}

pub(super) fn commit_pin_text(pin: &mut LivePinWindow) {
    if let Some(te) = pin.text_input.take() {
        if !te.text.trim().is_empty() {
            pin.doc.annotations.push_item(
                pin.active_style,
                AnnotationKind::Text {
                    x: pin.draw_start_base.0,
                    y: pin.draw_start_base.1,
                    text: te.text,
                    with_backdrop: pin.active_style.text_backdrop,
                },
            );
        }
        pin.status_badge = None;
    }
}

pub(super) fn build_pin_preview_annotation(pin: &LivePinWindow) -> Option<AnnotationItem> {
    if let Some(te) = &pin.text_input {
        let mut text = te.text.clone();
        let ix = text
            .char_indices()
            .nth(te.cursor)
            .map_or(text.len(), |(ix, _)| ix);
        if te.ime_composing && !te.ime_comp_str.is_empty() {
            text.insert_str(ix, &format!("{}│", te.ime_comp_str));
        } else {
            text.insert(ix, '│');
        }
        return Some(AnnotationItem {
            id: 0,
            style: pin.active_style,
            kind: AnnotationKind::Text {
                x: pin.draw_start_base.0,
                y: pin.draw_start_base.1,
                text,
                with_backdrop: pin.active_style.text_backdrop,
            },
        });
    }
    if !pin.drawing_annotation {
        return None;
    }
    let (sx, sy) = pin.draw_start_base;
    let (bx, by) = pin.draw_curr_base;
    let kind = match pin.active_tool {
        AnnotationTool::Rect => AnnotationKind::Rect {
            x0: sx,
            y0: sy,
            x1: bx,
            y1: by,
        },
        AnnotationTool::Ellipse => AnnotationKind::Ellipse {
            x0: sx,
            y0: sy,
            x1: bx,
            y1: by,
        },
        AnnotationTool::Mosaic => AnnotationKind::MosaicRect {
            x0: sx,
            y0: sy,
            x1: bx,
            y1: by,
        },
        AnnotationTool::Pen => AnnotationKind::Pen {
            points: pin.draw_points.clone(),
        },
        AnnotationTool::Highlighter => AnnotationKind::Highlighter {
            points: pin.draw_points.clone(),
        },
        AnnotationTool::Eraser => AnnotationKind::EraserStroke {
            points: pin.draw_points.clone(),
            radius: pin.active_style.eraser_radius,
        },
        AnnotationTool::Select | AnnotationTool::StepNumber | AnnotationTool::Text => return None,
        AnnotationTool::Polyline => AnnotationKind::Polyline {
            points: pin.draw_points.clone(),
        },
        AnnotationTool::Arrow => AnnotationKind::Arrow {
            x0: sx,
            y0: sy,
            x1: bx,
            y1: by,
        },
    };
    Some(AnnotationItem {
        id: 0,
        style: pin.active_style,
        kind,
    })
}

pub(super) fn render_pin_window(pin: &LivePinWindow, gpu: &SharedGpu) {
    let dc = &pin.surface.dc;
    let w_px = pin.surface.width_px as f32;
    let h_px = pin.surface.height_px as f32;
    let scale_dpi = pin.surface.dpi / 96.0;
    let w_dip = w_px / scale_dpi;
    let h_dip = h_px / scale_dpi;

    unsafe {
        dc.BeginDraw();
        dc.SetTransform(&Matrix3x2::identity());
        dc.Clear(Some(&rgba(248, 250, 252, 1.0)));

        let bmp_ref = match pin.mosaiced_bitmap.as_ref() {
            Some(b) => b,
            None if !pin.doc.annotations.has_masks() => &pin.base_bitmap,
            None => {
                dc.Clear(Some(&rgba(0, 0, 0, 1.)));
                draw_pin_status_pill(dc, &gpu.dwrite_factory, w_dip, "打码预览失败，已隐藏原图");
                let _ = dc.EndDraw(None, None);
                let _ = pin.surface.present(gpu);
                return;
            }
        };
        // 统一以 base_image 物理尺寸为文档坐标系（即使超长图降采样为 display_image 也 100% 对齐标注/划词/译文）。
        let bw = pin.doc.base_image.width.max(1) as f32;
        let bh = pin.doc.base_image.height.max(1) as f32;
        let tf = pin.doc.transform;
        let (ow, oh) = tf.oriented_size(pin.doc.base_image.width, pin.doc.base_image.height);
        let eff_scale = if tf.collapsed {
            ((w_dip - 4.) / ow.max(1) as f32).min((h_dip - 4.) / oh.max(1) as f32)
        } else {
            tf.scale / scale_dpi
        };
        let mut m = build_pin_d2d_transform(bw, bh, ow as f32, oh as f32, tf, eff_scale);
        if tf.collapsed {
            m.M31 += (w_dip - ow as f32 * eff_scale) * 0.5;
            m.M32 += (h_dip - oh as f32 * eff_scale) * 0.5;
        } else if pin.doc.scroll_offset_y > 0.0 {
            m.M32 -= pin.doc.scroll_offset_y / scale_dpi;
        }
        dc.SetTransform(&m);

        let interp = if tf.scale >= 2.0 {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        };
        let img_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: bw,
            bottom: bh,
        };

        dc.DrawBitmap(bmp_ref, Some(&img_rect), 1.0, interp, None, None);

        if pin.doc.show_translated && !pin.overlay_layouts.is_empty() {
            draw_pin_translation(
                pin,
                gpu,
                dc,
                &pin.doc.selected_translated_blocks,
                !tf.collapsed,
            );
        } else if !tf.collapsed {
            if pin.doc.text_select_mode {
                if let Some(ref ocr) = pin.doc.ocr_doc {
                    let subtle_fill = rgba(37, 99, 235, 0.06);
                    let subtle_bd = rgba(37, 99, 235, 0.28);
                    if let (Ok(sf), Ok(sb)) = (
                        dc.CreateSolidColorBrush(&subtle_fill, None),
                        dc.CreateSolidColorBrush(&subtle_bd, None),
                    ) {
                        for line in &ocr.lines {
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
            }
            let rects = pin.doc.active_ocr_selected_rects();
            draw_selection_highlight_rects(dc, &rects);
        }

        let preview = build_pin_preview_annotation(pin);
        draw_annotations_d2d_layered(
            dc,
            gpu,
            &pin.doc.annotations,
            preview.as_ref(),
            Some((pin.doc.base_image.width, pin.doc.base_image.height)),
            pin.doc.editing_annotations && !tf.collapsed,
        );

        dc.SetTransform(&Matrix3x2::identity());
        if pin.focused {
            // 激活聚焦态：原生 Direct2D 青蓝 → 强调蓝 → 淡靛紫对角线渐变边框 + 内侧柔白高光，清晰区分当前选中钉图。
            let b_w = 2.5_f32;
            let outer = D2D_RECT_F {
                left: b_w * 0.5,
                top: b_w * 0.5,
                right: (w_dip - b_w * 0.5).max(b_w),
                bottom: (h_dip - b_w * 0.5).max(b_w),
            };
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: rgba(56, 189, 248, 1.0),
                },
                D2D1_GRADIENT_STOP {
                    position: 0.5,
                    color: rgba(37, 99, 235, 1.0),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: rgba(129, 140, 248, 1.0),
                },
            ];
            let grad_props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
                endPoint: D2D_POINT_2F { x: w_dip, y: h_dip },
            };
            if let Ok(collection) = ID2D1RenderTarget::CreateGradientStopCollection(
                dc,
                &stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            ) {
                if let Ok(grad) = dc.CreateLinearGradientBrush(&grad_props, None, &collection) {
                    dc.DrawRectangle(&outer, &grad, b_w, None);
                }
            } else if let Ok(fb) = dc.CreateSolidColorBrush(&rgba(37, 99, 235, 1.0), None) {
                dc.DrawRectangle(&outer, &fb, b_w, None);
            }
            if w_dip > 8.0 && h_dip > 8.0 {
                if let Ok(hi) = dc.CreateSolidColorBrush(&rgba(255, 255, 255, 0.52), None) {
                    dc.DrawRectangle(
                        &D2D_RECT_F {
                            left: b_w + 0.5,
                            top: b_w + 0.5,
                            right: w_dip - b_w - 0.5,
                            bottom: h_dip - b_w - 0.5,
                        },
                        &hi,
                        0.75,
                        None,
                    );
                }
            }
        } else {
            let border_c = if pin.doc.editing_annotations {
                rgba(37, 99, 235, 0.85)
            } else if pin.doc.transform.shadow_enabled {
                rgba(15, 23, 42, 0.22)
            } else {
                rgba(0, 0, 0, 0.0)
            };
            if border_c.a > 0.01 {
                if let Ok(bb) = dc.CreateSolidColorBrush(&border_c, None) {
                    let b_w = if pin.doc.editing_annotations {
                        2.0
                    } else {
                        1.0
                    };
                    dc.DrawRectangle(
                        &D2D_RECT_F {
                            left: b_w * 0.5,
                            top: b_w * 0.5,
                            right: w_dip - b_w * 0.5,
                            bottom: h_dip - b_w * 0.5,
                        },
                        &bb,
                        b_w,
                        None,
                    );
                }
            }
        }

        if pin.doc.is_scroll_reading() && w_dip > 24.0 && h_dip > 40.0 {
            let max_s = pin.doc.max_scroll_y().max(1.0);
            let content_h = pin.doc.content_pixel_size().1.max(1) as f32;
            let view_h = pin.doc.window_pixel_size().1.max(1) as f32;
            let track_top = 8.0_f32;
            let track_h = (h_dip - 16.0).max(20.0);
            let thumb_h = ((view_h / content_h) * track_h).clamp(24.0, track_h);
            let thumb_y = track_top + (pin.doc.scroll_offset_y / max_s) * (track_h - thumb_h);
            if let (Ok(tr), Ok(th)) = (
                dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.14), None),
                dc.CreateSolidColorBrush(&rgba(37, 99, 235, 0.62), None),
            ) {
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: w_dip - 7.5,
                            top: track_top,
                            right: w_dip - 3.5,
                            bottom: track_top + track_h,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    },
                    &tr,
                );
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: w_dip - 7.5,
                            top: thumb_y,
                            right: w_dip - 3.5,
                            bottom: thumb_y + thumb_h,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    },
                    &th,
                );
            }
        }

        let switch = show_source_button(pin);
        if switch {
            draw_pin_status_pill(dc, &gpu.dwrite_factory, 100., pin.source_label);
        }
        if let Some(badge) = pin
            .status_badge
            .as_ref()
            .filter(|_| !tf.collapsed && (!switch || w_dip > 260.))
        {
            if switch {
                dc.SetTransform(&Matrix3x2::translation(100., 0.));
            }
            draw_pin_status_pill(
                dc,
                &gpu.dwrite_factory,
                if switch { w_dip - 100. } else { w_dip },
                badge,
            );
            dc.SetTransform(&Matrix3x2::identity());
        }

        if dc.EndDraw(None, None).is_err() || pin.surface.present(gpu).is_err() {
            let _ = PostMessageW(pin.hwnd, REBUILD_SURFACE, WPARAM(0), LPARAM(0));
        } else {
            pin.repair_attempted.set(false);
        }
    }
}

pub(super) fn build_pin_d2d_transform(
    bw: f32,
    bh: f32,
    ow: f32,
    oh: f32,
    tf: PinTransform,
    scale: f32,
) -> Matrix3x2 {
    let PinTransform {
        rotation_quarter_turns: turns,
        flip_h,
        flip_v,
        ..
    } = tf;
    let (cos_a, sin_a) = match turns % 4 {
        1 => (0.0_f32, 1.0_f32),
        2 => (-1.0_f32, 0.0_f32),
        3 => (0.0_f32, -1.0_f32),
        _ => (1.0_f32, 0.0_f32),
    };
    let sx = if flip_h { -scale } else { scale };
    let sy = if flip_v { -scale } else { scale };
    let m11 = cos_a * sx;
    let m12 = sin_a * sy;
    let m21 = -sin_a * sx;
    let m22 = cos_a * sy;
    let cx = bw * 0.5;
    let cy = bh * 0.5;
    let tx = (ow * 0.5) * scale - (cx * m11 + cy * m21);
    let ty = (oh * 0.5) * scale - (cx * m12 + cy * m22);
    Matrix3x2 {
        M11: m11,
        M12: m12,
        M21: m21,
        M22: m22,
        M31: tx,
        M32: ty,
    }
}

pub(super) fn show_source_button(pin: &LivePinWindow) -> bool {
    !pin.source_label.is_empty()
        && !pin.doc.transform.collapsed
        && !pin.doc.editing_annotations
        && (pin.translating || !pin.overlay_layouts.is_empty())
        && pin.surface.width_px as f32 >= 100. * pin.surface.dpi / 96.
}

pub(super) unsafe fn draw_pin_status_pill(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    win_w_dip: f32,
    text: &str,
) {
    let pill_w =
        (text.chars().count() as f32 * 9.5 + 18.0).clamp(64.0, (win_w_dip - 12.0).max(64.0));
    let pill_h = 22.0;
    let left = (win_w_dip - pill_w - 6.0).max(6.0);
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left,
            top: 6.0,
            right: left + pill_w,
            bottom: 6.0 + pill_h,
        },
        radiusX: 6.0,
        radiusY: 6.0,
    };
    let bg = rgba(255, 255, 255, 0.88);
    let bd = rgba(37, 99, 235, 0.35);
    let ink = rgba(15, 23, 42, 0.95);
    if let (Ok(bg_b), Ok(bd_b), Ok(ink_b)) = (
        dc.CreateSolidColorBrush(&bg, None),
        dc.CreateSolidColorBrush(&bd, None),
        dc.CreateSolidColorBrush(&ink, None),
    ) {
        dc.FillRoundedRectangle(&rr, &bg_b);
        dc.DrawRoundedRectangle(&rr, &bd_b, 1.0, None);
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
                &rr.rect,
                &ink_b,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}
