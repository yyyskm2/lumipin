use super::*;

pub(super) fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

pub(super) fn lparam_client_px(lp: LPARAM) -> (i32, i32) {
    (
        (lp.0 & 0xFFFF) as i16 as i32,
        ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
    )
}

pub(super) unsafe fn position_ime_candidate(hwnd: HWND, x_px: i32, y_px: i32) {
    let himc = ImmGetContext(hwnd);
    if !himc.0.is_null() {
        let pt = POINT { x: x_px, y: y_px };
        let comp = COMPOSITIONFORM {
            dwStyle: CFS_POINT,
            ptCurrentPos: pt,
            ..Default::default()
        };
        let _ = ImmSetCompositionWindow(himc, &comp);
        let cand = CANDIDATEFORM {
            dwIndex: 0,
            dwStyle: CFS_CANDIDATEPOS,
            ptCurrentPos: pt,
            ..Default::default()
        };
        let _ = ImmSetCandidateWindow(himc, &cand);
        let _ = ImmReleaseContext(hwnd, himc);
    }
}

pub(super) unsafe fn read_ime_string(
    hwnd: HWND,
    flag: windows::Win32::UI::Input::Ime::IME_COMPOSITION_STRING,
) -> Option<String> {
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return None;
    }
    let bytes = ImmGetCompositionStringW(himc, flag, None, 0);
    let res = if bytes > 0 {
        let mut buf = vec![0u16; (bytes as usize) / 2];
        let copied = ImmGetCompositionStringW(
            himc,
            flag,
            Some(buf.as_mut_ptr() as *mut c_void),
            bytes as u32,
        );
        if copied > 0 {
            Some(String::from_utf16_lossy(&buf[..(copied as usize) / 2]))
        } else {
            None
        }
    } else {
        None
    };
    let _ = ImmReleaseContext(hwnd, himc);
    res
}

pub(super) unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if OVERLAY_IN_MODAL.with(Cell::get) {
        if matches!(
            msg,
            windows::Win32::UI::WindowsAndMessaging::WM_CLOSE
                | windows::Win32::UI::WindowsAndMessaging::WM_DESTROY
        ) {
            CLOSE_PENDING.with(|v| v.set(true));
            return LRESULT(0);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    struct RestorePtr(*mut c_void);
    impl Drop for RestorePtr {
        fn drop(&mut self) {
            OVERLAY_PTR.with(|p| *p.borrow_mut() = self.0)
        }
    }
    let ptr = OVERLAY_PTR.with(|p| p.replace(std::ptr::null_mut()));
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let _restore = RestorePtr(ptr);
    let rt = &mut *(ptr as *mut OverlayRuntime<'_>);

    let find_mon = |rt: &OverlayRuntime<'_>, h: HWND| -> Option<MonitorInfo> {
        rt.windows.iter().find(|w| w.hwnd == h).map(|w| w.monitor)
    };

    match msg {
        WM_PAINT => {
            let _ = ValidateRect(hwnd, None);
            rt.repaint_one(hwnd);
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_CLOSE
        | windows::Win32::UI::WindowsAndMessaging::WM_DESTROY => {
            rt.done = true;
            rt.outcome = OverlayOutcome::Cancelled;
            let _ = PostMessageW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::WM_NULL,
                WPARAM(0),
                LPARAM(0),
            );
            LRESULT(0)
        }
        WM_APP_UIA_HIT => {
            let trees = rt.uia_worker.drain_ready_trees();
            if !trees.is_empty() {
                for t in trees {
                    rt.session.apply_window_uia_tree(t.hwnd_raw, t.rects);
                }
                rt.repaint_all();
            }
            LRESULT(0)
        }
        WM_APP_OCR_READY | WM_APP_TRANSLATE_READY => {
            rt.drain_async_messages();
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let selection_cursor = |h: SelectionHandle| match h {
                SelectionHandle::TopLeft | SelectionHandle::BottomRight => IDC_SIZENWSE,
                SelectionHandle::TopRight | SelectionHandle::BottomLeft => IDC_SIZENESW,
                SelectionHandle::Top | SelectionHandle::Bottom => IDC_SIZENS,
                SelectionHandle::Left | SelectionHandle::Right => IDC_SIZEWE,
            };
            let edit_handle_cursor = |h: EditHandle| match h {
                EditHandle::TopLeft | EditHandle::BottomRight => IDC_SIZENWSE,
                EditHandle::TopRight | EditHandle::BottomLeft => IDC_SIZENESW,
                EditHandle::Top | EditHandle::Bottom => IDC_SIZENS,
                EditHandle::Left | EditHandle::Right => IDC_SIZEWE,
                _ => IDC_SIZEALL,
            };
            let cursor_id = if rt.grip_offset.is_some()
                || matches!(rt.hover_btn, Some((_, ToolbarBtn::Grip)))
            {
                IDC_SIZEALL
            } else if rt.hover_btn.is_some() {
                IDC_HAND
            } else if let CapturePhase::ResizingSelection(h) = rt.session.phase {
                selection_cursor(h)
            } else if rt.session.phase == CapturePhase::MovingSelection {
                IDC_SIZEALL
            } else if let Some(h) = rt.dragging_handle {
                edit_handle_cursor(h)
            } else if rt.dragging_existing_id.is_some() {
                IDC_SIZEALL
            } else if let Some(sel) = rt.session.selection_px {
                let s = find_mon(rt, hwnd).map(|m| m.scale_factor()).unwrap_or(1.0);
                let mut cur_pt = POINT::default();
                let vpt = if GetCursorPos(&mut cur_pt).is_ok() {
                    PointPx::new(cur_pt.x, cur_pt.y)
                } else {
                    rt.session.cursor_px
                };
                let lx = (vpt.x - sel.left) as f32;
                let ly = (vpt.y - sel.top) as f32;
                let handle_r = (8.0 * s).round() as i32;

                if rt.active_tool.is_none() && (rt.ocr_mode_active || rt.translate_mode_active) {
                    let active_glyphs = if rt.translate_mode_active && rt.show_translated {
                        &rt.trans_glyphs
                    } else {
                        &rt.ocr_glyphs
                    };
                    if hit_test_glyph(active_glyphs, PointPx::new(lx as i32, ly as i32)).is_some() {
                        IDC_IBEAM
                    } else if !sel.contains(vpt) {
                        rt.session
                            .hit_test_handle(vpt, handle_r)
                            .map(selection_cursor)
                            .unwrap_or(IDC_CROSS)
                    } else {
                        IDC_CROSS
                    }
                } else if !rt.dragging_new_anno {
                    let allow_anno_interact = rt.active_tool.is_some()
                        || rt.annotations.selected_id.is_some()
                        || !rt.annotations.is_empty();
                    let anno_cursor = if allow_anno_interact
                        && !matches!(
                            rt.active_tool,
                            Some(
                                AnnotationTool::Eraser
                                    | AnnotationTool::Pen
                                    | AnnotationTool::Highlighter
                            )
                        ) {
                        if let Some(h) = rt.annotations.hit_test_selected_handle(lx, ly, 9.0 * s) {
                            Some(edit_handle_cursor(h))
                        } else if rt
                            .annotations
                            .hit_test_for_tool(rt.active_tool, lx, ly, 8.0 * s)
                            .is_some()
                        {
                            Some(IDC_SIZEALL)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(c) = anno_cursor {
                        c
                    } else if rt.active_tool.is_none() {
                        if let Some(h) = rt.session.hit_test_handle(vpt, handle_r) {
                            selection_cursor(h)
                        } else if sel.contains(vpt) {
                            IDC_SIZEALL
                        } else {
                            IDC_CROSS
                        }
                    } else {
                        IDC_CROSS
                    }
                } else {
                    IDC_CROSS
                }
            } else {
                IDC_CROSS
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let s = mon.scale_factor();
            let dx_dip = cx as f32 / s;
            let dy_dip = cy as f32 / s;
            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);

            if let Some(delta) = rt.grip_offset {
                if let Some(m) = rt.snapshot.desktop.monitor_at(vpt) {
                    let b = m.bounds_px;
                    let origin = PointPx::new(
                        (vpt.x - delta.x).clamp(b.left, b.right - 1),
                        (vpt.y - delta.y).clamp(b.top, b.bottom - 1),
                    );
                    if rt.toolbar_origin != Some(origin) {
                        rt.toolbar_origin = Some(origin);
                        rt.repaint_all();
                    }
                }
                return LRESULT(0);
            }
            // 更新工具条悬停高亮与 Tooltip 状态
            let new_hover = if !rt.dragging_new_anno
                && rt.dragging_existing_id.is_none()
                && !rt.ocr_dragging
                && !rt.trans_dragging
            {
                rt.windows.iter().find(|w| w.hwnd == hwnd).and_then(|w| {
                    w.hit_buttons
                        .iter()
                        .rev()
                        .find(|(rc, _)| rc.contains(dx_dip, dy_dip))
                        .copied()
                })
            } else {
                None
            };
            let hover_changed = rt.hover_btn.map(|(_, b)| b) != new_hover.map(|(_, b)| b);
            rt.hover_btn = new_hover;

            if let Some(sel) = rt.session.selection_px {
                let lx = (vpt.x - sel.left) as f32;
                let ly = (vpt.y - sel.top) as f32;
                rt.hover_local_px = Some((lx, ly));

                if rt.trans_dragging && rt.translate_mode_active && rt.show_translated {
                    if let Some(g_idx) =
                        hit_test_glyph(&rt.trans_glyphs, PointPx::new(lx as i32, ly as i32))
                    {
                        if rt.trans_sel_head != Some(g_idx) {
                            rt.trans_sel_head = Some(g_idx);
                            rt.repaint_all();
                        }
                    }
                    return LRESULT(0);
                }

                if rt.ocr_dragging
                    && (rt.ocr_mode_active || (rt.translate_mode_active && !rt.show_translated))
                {
                    if let Some(g_idx) =
                        hit_test_glyph(&rt.ocr_glyphs, PointPx::new(lx as i32, ly as i32))
                    {
                        if rt.ocr_sel_head != Some(g_idx) {
                            rt.ocr_sel_head = Some(g_idx);
                            rt.repaint_all();
                        }
                    }
                    return LRESULT(0);
                }

                if let (Some(id), Some(handle)) = (rt.dragging_existing_id, rt.dragging_handle) {
                    if !rt.edit_snapshot_taken {
                        rt.annotations.begin_edit_snapshot();
                        rt.edit_snapshot_taken = true;
                    }
                    rt.prepare_drag_mask_session(id);
                    rt.annotations.drag_handle(id, handle, lx, ly);
                    if let Some(item) = rt.annotations.get_item(id) {
                        if matches!(item.kind, AnnotationKind::Text { .. }) {
                            rt.active_style.font_size = item.style.font_size;
                        }
                    }
                    rt.update_dragged_mask_or_invalidate(id);
                    rt.repaint_selection();
                    return LRESULT(0);
                }
                if let Some(id) = rt.dragging_existing_id {
                    let dx = lx - rt.drag_prev_local.0;
                    let dy = ly - rt.drag_prev_local.1;
                    if dx.abs() > 0.25 || dy.abs() > 0.25 {
                        if !rt.edit_snapshot_taken {
                            rt.annotations.begin_edit_snapshot();
                            rt.edit_snapshot_taken = true;
                        }
                        rt.prepare_drag_mask_session(id);
                        let (dx, dy) = rt.guides.snap(
                            &rt.annotations,
                            id,
                            (dx, dy),
                            if is_key_down(18) {
                                0.
                            } else {
                                5.0 * mon.scale_factor()
                            },
                        );
                        // 仅消耗实际位移，使缓慢移动也能越过吸附阈值。
                        rt.drag_prev_local.0 += dx;
                        rt.drag_prev_local.1 += dy;
                        rt.annotations.translate_item(id, dx, dy);
                        rt.update_dragged_mask_or_invalidate(id);
                        rt.repaint_selection();
                    }
                    return LRESULT(0);
                }
                if rt.dragging_new_anno {
                    let is_freehand = matches!(
                        rt.active_tool,
                        Some(
                            AnnotationTool::Pen
                                | AnnotationTool::Highlighter
                                | AnnotationTool::Polyline
                                | AnnotationTool::Eraser
                        )
                    ) || (rt.active_tool == Some(AnnotationTool::Mosaic)
                        && rt.active_style.mosaic_brush);
                    if is_freehand {
                        let far_enough = rt
                            .anno_points
                            .last()
                            .is_none_or(|&(px, py)| (lx - px).powi(2) + (ly - py).powi(2) >= 2.25);
                        if !far_enough {
                            return LRESULT(0);
                        }
                        rt.anno_curr_local = (lx, ly);
                        rt.anno_points.push((lx, ly));
                    } else {
                        if (rt.anno_curr_local.0 - lx).abs() < 0.5
                            && (rt.anno_curr_local.1 - ly).abs() < 0.5
                        {
                            return LRESULT(0);
                        }
                        rt.anno_curr_local = (lx, ly);
                    }
                    rt.repaint_selection();
                    return LRESULT(0);
                }
                // 悬停在选区态下：若启用橡皮擦（需跟着移动光标圆圈）或工具条 hover 变化则刷新
                if rt.session.phase == CapturePhase::Selected
                    && (hover_changed || rt.active_tool == Some(AnnotationTool::Eraser))
                {
                    rt.repaint_one(hwnd);
                    return LRESULT(0);
                }
            }

            if rt.session.on_mouse_move(vpt) == CaptureAction::Repaint {
                if rt.session.phase == CapturePhase::HoverDetect {
                    if let Some((h, wb)) = rt.session.current_hover_window() {
                        if rt.session.should_request_uia_drill(h, vpt) {
                            rt.uia_worker.request_drill_at(h, wb, vpt);
                        }
                    }
                }
                rt.repaint_all();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let s = mon.scale_factor();
            let dx_dip = cx as f32 / s;
            let dy_dip = cy as f32 / s;

            // 1. 优先命中悬浮工具条 / 二级属性条 / 翻译或 OCR 控制条按钮
            let hit_btn = rt.windows.iter().find(|w| w.hwnd == hwnd).and_then(|w| {
                w.hit_buttons
                    .iter()
                    .rev()
                    .find(|(rc, _)| rc.contains(dx_dip, dy_dip))
                    .copied()
            });
            if let Some((rc, btn)) = hit_btn {
                if btn == ToolbarBtn::Grip {
                    rt.grip_offset = Some(PointPx::new(
                        cx - (rc.left * s).round() as i32,
                        cy - (rc.top * s).round() as i32,
                    ));
                    let _ = SetCapture(hwnd);
                    return LRESULT(0);
                }
                rt.handle_toolbar_button(btn, hwnd);
                return LRESULT(0);
            }

            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);

            // 2. 若在 OCR 或翻译浮层点击具体文字块，一键复制该块文字
            if let Some(sel) = rt.session.selection_px {
                let lx = (vpt.x - sel.left) as f32;
                let ly = (vpt.y - sel.top) as f32;
                let lpt = PointPx::new(lx as i32, ly as i32);

                if rt.translate_mode_active && rt.show_translated && rt.active_tool.is_none() {
                    if is_key_down(VK_CONTROL.0) {
                        if let Some(id) = rt
                            .overlay_layouts
                            .iter()
                            .find(|l| l.render_rect_px.contains(lpt))
                            .map(|l| l.block_id)
                        {
                            rt.translate_region(Some(id));
                            return LRESULT(0);
                        }
                    }
                    if let Some(g_idx) = hit_test_glyph(&rt.trans_glyphs, lpt) {
                        let _ = SetCapture(hwnd);
                        rt.trans_sel_anchor = Some(g_idx);
                        rt.trans_sel_head = Some(g_idx);
                        rt.trans_dragging = true;
                        rt.repaint_all();
                        return LRESULT(0);
                    } else if sel.contains(vpt) {
                        rt.trans_sel_anchor = None;
                        rt.trans_sel_head = None;
                        rt.trans_dragging = false;
                        rt.repaint_all();
                        return LRESULT(0);
                    }
                }
                if (rt.ocr_mode_active || (rt.translate_mode_active && !rt.show_translated))
                    && rt.active_tool.is_none()
                {
                    if let Some(g_idx) = hit_test_glyph(&rt.ocr_glyphs, lpt) {
                        let _ = SetCapture(hwnd);
                        rt.ocr_sel_anchor = Some(g_idx);
                        rt.ocr_sel_head = Some(g_idx);
                        rt.ocr_dragging = true;
                        rt.repaint_all();
                        return LRESULT(0);
                    } else if sel.contains(vpt) {
                        rt.ocr_sel_anchor = None;
                        rt.ocr_sel_head = None;
                        rt.ocr_dragging = false;
                        rt.repaint_all();
                        return LRESULT(0);
                    }
                }

                // 3. 标注与事后二次编辑交互（只要存在已有标注且未在 OCR/翻译查看模式，即使取消工具也支持直接点选二次编辑）
                let allow_anno_interact = rt.active_tool.is_some()
                    || rt.annotations.selected_id.is_some()
                    || (!rt.annotations.is_empty()
                        && !rt.ocr_mode_active
                        && !rt.translate_mode_active);
                if allow_anno_interact {
                    rt.commit_active_text_edit();
                    let tol = 8.0 * s;

                    if rt.active_tool == Some(AnnotationTool::Eraser) {
                        let _ = SetCapture(hwnd);
                        rt.annotations.selected_id = None;
                        rt.dragging_new_anno = true;
                        rt.anno_start_local = (lx, ly);
                        rt.anno_curr_local = (lx, ly);
                        rt.anno_points.clear();
                        rt.anno_points.push((lx, ly));
                        rt.repaint_all();
                        return LRESULT(0);
                    }

                    // 3a. 先命中选中图元的控制手柄 -> 拖拽变形（自由画笔/荧光笔直接起笔不拦截）
                    let allow_handle_hit = !matches!(
                        rt.active_tool,
                        Some(AnnotationTool::Pen | AnnotationTool::Highlighter)
                    );
                    if allow_handle_hit {
                        if let Some(handle) =
                            rt.annotations.hit_test_selected_handle(lx, ly, 9.0 * s)
                        {
                            let _ = SetCapture(hwnd);
                            if let Some(sel_id) = rt.annotations.selected_id {
                                rt.annotations.normalize_item_geometry(sel_id);
                            }
                            rt.dragging_existing_id = rt.annotations.selected_id;
                            rt.dragging_handle = Some(handle);
                            rt.drag_prev_local = (lx, ly);
                            rt.edit_snapshot_taken = false;
                            rt.repaint_all();
                            return LRESULT(0);
                        }
                    }

                    // 3b. 工具感知命中测试：防止底层马赛克/实心框在切换到序号/文字/画笔等工具后抢占点击
                    if let Some(hit_id) =
                        rt.annotations
                            .hit_test_for_tool(rt.active_tool, lx, ly, tol)
                    {
                        let _ = SetCapture(hwnd);
                        rt.annotations.selected_id = Some(hit_id);
                        if let Some(item) = rt.annotations.get_item(hit_id) {
                            rt.active_style = item.style;
                        }
                        rt.dragging_existing_id = Some(hit_id);
                        rt.dragging_handle = None;
                        rt.drag_prev_local = (lx, ly);
                        rt.edit_snapshot_taken = false;
                        rt.repaint_all();
                        return LRESULT(0);
                    }

                    // 3c. 未命中已有图元：若处于绘图工具则创建新图元；若无绘图工具则取消选中并交回选区拖拽
                    rt.annotations.selected_id = None;
                    if let Some(tool) = rt.active_tool {
                        let _ = SetCapture(hwnd);
                        match tool {
                            AnnotationTool::StepNumber => {
                                let num = rt.annotations.next_step_number();
                                rt.annotations.push_item(
                                    rt.active_style,
                                    AnnotationKind::StepNumber {
                                        cx: lx,
                                        cy: ly,
                                        number: num,
                                        radius: rt.active_style.step_radius,
                                        tail: None,
                                    },
                                );
                                rt.session.has_annotations = true;
                                let _ = ReleaseCapture();
                                rt.repaint_all();
                                return LRESULT(0);
                            }
                            AnnotationTool::Text => {
                                let _ = ReleaseCapture();
                                rt.text_edit = Some(ActiveTextEdit {
                                    editing_existing_id: None,
                                    pos_local_px: (lx, ly),
                                    input: MultilineTextInput::default(),
                                });
                                position_ime_candidate(hwnd, cx, cy + 22);
                                rt.repaint_all();
                                return LRESULT(0);
                            }
                            _ => {
                                rt.dragging_new_anno = true;
                                rt.anno_start_local = (lx, ly);
                                rt.anno_curr_local = (lx, ly);
                                rt.anno_points.clear();
                                rt.anno_points.push((lx, ly));
                                rt.repaint_all();
                                return LRESULT(0);
                            }
                        }
                    }
                }
            }

            let _ = SetCapture(hwnd);
            rt.session.on_left_down(vpt, (8.0 * s).round() as i32);
            rt.repaint_all();
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_CAPTURECHANGED => {
            rt.grip_offset = None;
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if rt.grip_offset.take().is_some() {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            let _ = ReleaseCapture();
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);

            if rt.trans_dragging {
                rt.trans_dragging = false;
                if let Some(sel_txt) = rt.current_trans_selected_text() {
                    let cnt = sel_txt.chars().count();
                    rt.status_toast = Some(format!(
                        "已划选 {cnt} 字译文（按 Ctrl+C 或点上方「复制选中」即可复制）"
                    ));
                }
                rt.repaint_all();
                return LRESULT(0);
            }
            if rt.ocr_dragging {
                rt.ocr_dragging = false;
                if let Some(sel_txt) = rt.current_ocr_selected_text() {
                    let cnt = sel_txt.chars().count();
                    rt.status_toast = Some(format!(
                        "已划选 {cnt} 字（按 Ctrl+C 或点上方「复制选中」即可复制）"
                    ));
                }
                rt.repaint_all();
                return LRESULT(0);
            }
            rt.guides = Default::default();
            if let Some(edit_id) = rt.dragging_existing_id.take() {
                if rt.dragging_handle.take().is_some() {
                    rt.annotations.normalize_item_geometry(edit_id);
                }
                rt.drag_mask = None;
                rt.edit_snapshot_taken = false;
                rt.repaint_all();
                return LRESULT(0);
            }
            if rt.dragging_new_anno {
                rt.dragging_new_anno = false;
                let mut committed_stroke = false;
                if let Some(sel) = rt.session.selection_px {
                    rt.anno_curr_local = ((vpt.x - sel.left) as f32, (vpt.y - sel.top) as f32);
                    let is_freehand = matches!(
                        rt.active_tool,
                        Some(
                            AnnotationTool::Pen
                                | AnnotationTool::Highlighter
                                | AnnotationTool::Polyline
                                | AnnotationTool::Eraser
                        )
                    ) || (rt.active_tool == Some(AnnotationTool::Mosaic)
                        && rt.active_style.mosaic_brush);
                    if is_freehand
                        && rt.anno_points.last().is_some_and(|&(px, py)| {
                            (rt.anno_curr_local.0 - px).powi(2)
                                + (rt.anno_curr_local.1 - py).powi(2)
                                >= 0.25
                        })
                    {
                        rt.anno_points.push(rt.anno_curr_local);
                    }
                    if rt.active_tool == Some(AnnotationTool::Eraser) {
                        if !rt.anno_points.is_empty() {
                            if let Some(prev) = build_preview_item(
                                rt.active_tool,
                                rt.active_style,
                                rt.anno_start_local,
                                rt.anno_curr_local,
                                &rt.anno_points,
                                false,
                            ) {
                                if let Some(area) = rt.update_live_stroke(Some(&prev)) {
                                    if let Some(buf) = &rt.live_stroke {
                                        upload_dirty_rect_to_textures(
                                            &mut rt.windows,
                                            &buf.image,
                                            area,
                                        );
                                    }
                                }
                            }
                            rt.annotations.push_eraser_stroke(
                                rt.anno_points.clone(),
                                rt.active_style.eraser_radius,
                            );
                            rt.session.has_annotations = !rt.annotations.is_empty();
                            committed_stroke = rt.commit_live_stroke_to_cache(sel);
                            if !committed_stroke {
                                rt.invalidate_mosaic_cache();
                            }
                        }
                    } else {
                        let drag_dist = (rt.anno_curr_local.0 - rt.anno_start_local.0)
                            .hypot(rt.anno_curr_local.1 - rt.anno_start_local.1);
                        let valid_size = drag_dist >= 3.0
                            || matches!(
                                rt.active_tool,
                                Some(AnnotationTool::Pen | AnnotationTool::Highlighter)
                            ) && rt.anno_points.len() >= 3
                            || (rt.active_tool == Some(AnnotationTool::Mosaic)
                                && rt.active_style.mosaic_brush
                                && rt.anno_points.len() >= 2);
                        if valid_size {
                            if let Some(item) = build_preview_item(
                                rt.active_tool,
                                rt.active_style,
                                rt.anno_start_local,
                                rt.anno_curr_local,
                                &rt.anno_points,
                                is_key_down(VK_SHIFT.0),
                            ) {
                                if matches!(item.kind, AnnotationKind::MosaicBrush { .. }) {
                                    if let Some(area) = rt.update_live_stroke(Some(&item)) {
                                        if let Some(buf) = &rt.live_stroke {
                                            upload_dirty_rect_to_textures(
                                                &mut rt.windows,
                                                &buf.image,
                                                area,
                                            );
                                        }
                                    }
                                }
                                let is_rect_mask =
                                    matches!(item.kind, AnnotationKind::MosaicRect { .. });
                                let is_brush_mask =
                                    matches!(item.kind, AnnotationKind::MosaicBrush { .. });
                                let item_clone = is_rect_mask.then(|| item.clone());
                                rt.annotations.push_item(item.style, item.kind);
                                rt.session.has_annotations = true;
                                if is_brush_mask {
                                    committed_stroke = rt.commit_live_stroke_to_cache(sel);
                                    if !committed_stroke {
                                        rt.invalidate_mosaic_cache();
                                    }
                                } else if let Some(rect_item) = item_clone {
                                    if !rt.commit_latest_mask_rect_to_cache(sel, &rect_item) {
                                        rt.invalidate_mosaic_cache();
                                    }
                                } else {
                                    rt.invalidate_mosaic_cache();
                                }
                            }
                        }
                    }
                }
                if !committed_stroke && rt.live_stroke.take().is_some() {
                    for win in &mut rt.windows {
                        win.mask_texture = None;
                    }
                }
                rt.anno_points.clear();
                rt.repaint_all();
                return LRESULT(0);
            }

            let new_selection = rt.session.phase == CapturePhase::DraggingNew;
            rt.session.on_left_up(vpt);
            if rt.quick_translate && new_selection && rt.session.phase == CapturePhase::Selected {
                rt.quick_translate = false;
                rt.refresh_mosaic_cache_if_needed();
                rt.trigger_in_place_translate();
            } else {
                rt.repaint_all();
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);
            if let Some(sel) = rt.session.selection_px {
                let lx = (vpt.x - sel.left) as f32;
                let ly = (vpt.y - sel.top) as f32;
                // 翻译模式下双击译文行 -> 快速选中并复制该整行译文
                if rt.translate_mode_active && rt.show_translated && rt.active_tool.is_none() {
                    if let Some(g_idx) =
                        hit_test_glyph(&rt.trans_glyphs, PointPx::new(lx as i32, ly as i32))
                    {
                        if let Some((first, last)) = line_span_for_glyph(&rt.trans_glyphs, g_idx) {
                            rt.trans_sel_anchor = Some(first);
                            rt.trans_sel_head = Some(last);
                            if let Some(txt) = rt.current_trans_selected_text() {
                                rt.status_toast = Some(
                                    copy_text_to_clipboard(rt.primary_hwnd, &txt).map_or_else(
                                        |e| e,
                                        |_| "已双击选中并复制该行译文".to_string(),
                                    ),
                                );
                            }
                            rt.repaint_all();
                            return LRESULT(0);
                        }
                    }
                }
                // OCR 或看原图模式下双击某行文字 -> 快速选中该整行
                if (rt.ocr_mode_active || (rt.translate_mode_active && !rt.show_translated))
                    && rt.active_tool.is_none()
                {
                    if let Some(g_idx) =
                        hit_test_glyph(&rt.ocr_glyphs, PointPx::new(lx as i32, ly as i32))
                    {
                        if let Some((first, last)) = line_span_for_glyph(&rt.ocr_glyphs, g_idx) {
                            rt.ocr_sel_anchor = Some(first);
                            rt.ocr_sel_head = Some(last);
                            if let Some(txt) = rt.current_ocr_selected_text() {
                                rt.status_toast = Some(
                                    copy_text_to_clipboard(rt.primary_hwnd, &txt).map_or_else(
                                        |e| e,
                                        |_| "已双击选中并复制该行文字".to_string(),
                                    ),
                                );
                            }
                            rt.repaint_all();
                            return LRESULT(0);
                        }
                    }
                }
                // 双击已固化文字标注 -> 原地重新进入 IMM32 编辑并同步原样式！
                if let Some(hit_id) = rt.annotations.hit_test(lx, ly, 8.0) {
                    if let Some(item) = rt.annotations.get_item(hit_id).cloned() {
                        if let AnnotationKind::Text {
                            x,
                            y,
                            text,
                            with_backdrop,
                        } = &item.kind
                        {
                            rt.active_style = item.style;
                            rt.active_style.text_backdrop = *with_backdrop;
                            rt.text_edit = Some(ActiveTextEdit {
                                editing_existing_id: Some(hit_id),
                                pos_local_px: (*x, *y),
                                input: MultilineTextInput::from_text(text),
                            });
                            position_ime_candidate(hwnd, cx, cy + 22);
                            rt.repaint_all();
                            return LRESULT(0);
                        }
                    }
                }
                // 选区内双击：对齐 PixPin 快速复制完成！
                if sel.contains(vpt)
                    && rt.active_tool.is_none()
                    && !rt.ocr_mode_active
                    && !rt.translate_mode_active
                {
                    if rt.record_mode {
                        rt.handle_toolbar_button(ToolbarBtn::Record, hwnd);
                    } else {
                        rt.finish_copy();
                    }
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // 右键点「下载 ↓」图标 -> 弹出另存为对话框！
            if let Some(mon) = find_mon(rt, hwnd) {
                let (cx, cy) = lparam_client_px(lparam);
                let s = mon.scale_factor();
                let dx_dip = cx as f32 / s;
                let dy_dip = cy as f32 / s;
                let hit_save = rt.windows.iter().find(|w| w.hwnd == hwnd).and_then(|w| {
                    w.hit_buttons
                        .iter()
                        .rev()
                        .find(|(rc, _)| rc.contains(dx_dip, dy_dip))
                        .map(|(_, b)| *b)
                });
                if hit_save == Some(ToolbarBtn::QuickSave) {
                    rt.request_save_as();
                    return LRESULT(0);
                }
            }
            if rt.text_edit.is_some() {
                rt.commit_active_text_edit();
                rt.repaint_all();
                return LRESULT(0);
            }
            if rt.active_tool.is_some() {
                rt.active_tool = None;
                rt.annotations.selected_id = None;
                rt.repaint_all();
                return LRESULT(0);
            }
            match rt.session.on_right_click() {
                CaptureAction::CancelSession => {
                    rt.outcome = OverlayOutcome::Cancelled;
                    rt.done = true;
                }
                CaptureAction::Repaint => {
                    rt.reset_recognition();
                    rt.repaint_all();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let step = if delta > 0 { 1 } else { -1 };
            if rt.session.phase == CapturePhase::HoverDetect {
                if rt.session.cycle_hover_depth(step) == CaptureAction::Repaint {
                    rt.repaint_all();
                }
            } else if rt.text_edit.is_some() {
                rt.active_style.font_size =
                    (rt.active_style.font_size + step as f32 * 2.).clamp(12., 120.);
                rt.status_toast = Some(format!(
                    "文字字号 {}px",
                    rt.active_style.font_size.round() as i32
                ));
                rt.repaint_all();
            } else if rt
                .annotations
                .wheel_size(rt.active_tool, &mut rt.active_style, step)
            {
                rt.invalidate_mosaic_cache();
                rt.status_toast = rt
                    .annotations
                    .wheel_size_hint(rt.active_tool, rt.active_style);
                rt.repaint_all();
            }
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION => {
            let mon_opt = find_mon(rt, hwnd);
            let sel_opt = rt.session.selection_px;
            if let Some(ref mut te) = rt.text_edit {
                te.input.start_ime();
                if let (Some(sel), Some(mon)) = (sel_opt, mon_opt) {
                    let px = sel.left + te.pos_local_px.0 as i32 - mon.bounds_px.left;
                    let py = sel.top + te.pos_local_px.1 as i32 - mon.bounds_px.top + 24;
                    position_ime_candidate(hwnd, px, py);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_IME_COMPOSITION => {
            if let Some(ref mut te) = rt.text_edit {
                let lp = lparam.0 as u32;
                if (lp & GCS_COMPSTR.0) != 0 {
                    let comp = read_ime_string(hwnd, GCS_COMPSTR).unwrap_or_default();
                    te.input.update_ime(comp);
                }
                if (lp & GCS_RESULTSTR.0) != 0 {
                    if let Some(committed) = read_ime_string(hwnd, GCS_RESULTSTR) {
                        te.input.commit_ime(&committed);
                    }
                }
                rt.repaint_all();
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_IME_ENDCOMPOSITION => {
            if let Some(ref mut te) = rt.text_edit {
                te.input.end_ime();
                rt.repaint_all();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CHAR => {
            if let Some(ref mut te) = rt.text_edit {
                if !te.input.ime_composing {
                    if let Some(ch) = char::from_u32(wparam.0 as u32) {
                        if !ch.is_control() {
                            let mut buf = [0u8; 4];
                            te.input.insert_str(ch.encode_utf8(&mut buf));
                            rt.repaint_all();
                        }
                    }
                }
                return LRESULT(0);
            }
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_KEYUP
            if wparam.0 == 32 && rt.translate_mode_active =>
        {
            rt.repaint_all();
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let ctrl = is_key_down(VK_CONTROL.0);
            let shift = is_key_down(VK_SHIFT.0);

            // 若正在内联文字输入态，优先交由 IMM32 多行状态机处理。
            if let Some(ref mut te) = rt.text_edit {
                match te.input.handle_key(vk, ctrl, shift) {
                    TextEditAction::Commit => {
                        rt.commit_active_text_edit();
                        rt.repaint_all();
                    }
                    TextEditAction::Cancel => {
                        rt.text_edit = None;
                        rt.repaint_all();
                    }
                    TextEditAction::Changed => rt.repaint_all(),
                    TextEditAction::Ignored => {}
                }
                return LRESULT(0);
            }

            if let Some(mut value) = rt.exact_size.take() {
                if vk == 27 {
                    rt.status_toast = None;
                    rt.repaint_all();
                    return LRESULT(0);
                }
                if vk == 13 {
                    if let Some(rect) = rt
                        .session
                        .selection_px
                        .and_then(|r| exact_rect(r, rt.snapshot.desktop.bounds_px, &value))
                    {
                        rt.session.selection_px = Some(rect);
                        rt.status_toast = None;
                        rt.repaint_all();
                        return LRESULT(0);
                    }
                } else if vk == 8 {
                    value.pop();
                } else if matches!(vk, 88 | 9 | 106 | 188) && !value.contains('×') {
                    value.push('×');
                } else if value.len() < 12 {
                    if let Some(digit) = match vk {
                        48..=57 => Some(vk - 48),
                        96..=105 => Some(vk - 96),
                        _ => None,
                    } {
                        value.push((48 + digit as u8) as char);
                    }
                }
                rt.status_toast = Some(format!(
                    "选区 {value} px · X 分隔宽高 · Enter 确认 · Esc 取消"
                ));
                rt.exact_size = Some(value);
                rt.repaint_all();
                return LRESULT(0);
            }
            if ctrl && vk == 82 && rt.session.phase == CapturePhase::HoverDetect {
                rt.session.step_selection_history(-1);
                rt.repaint_all();
                return LRESULT(0);
            }
            if ctrl
                && vk == 69
                && rt.session.phase == CapturePhase::Selected
                && rt.annotations.items.is_empty()
            {
                rt.exact_size = Some(String::new());
                rt.status_toast = Some("输入宽度 X 高度，例如 800 X 600 · Enter 确认".into());
                rt.repaint_all();
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 as u32 {
                if rt.translate_mode_active || rt.ocr_mode_active {
                    rt.reset_recognition();
                    rt.repaint_all();
                } else {
                    rt.outcome = OverlayOutcome::Cancelled;
                    rt.done = true;
                }
                return LRESULT(0);
            }
            if vk == VK_SHIFT.0 as u32 && rt.session.phase == CapturePhase::HoverDetect {
                rt.session.color_format = rt.session.color_format.toggle();
                rt.repaint_all();
                return LRESULT(0);
            }
            if !ctrl && vk == b'C' as u32 && rt.session.phase == CapturePhase::HoverDetect {
                if let Some((r, g, b)) = rt.snapshot.sample_pixel_rgb(rt.session.cursor_px) {
                    let s = format_color(r, g, b, rt.session.color_format);
                    rt.status_toast = Some(
                        copy_text_to_clipboard(rt.primary_hwnd, &s)
                            .map_or_else(|e| e, |_| format!("已复制色值 {s}")),
                    );
                    rt.repaint_all();
                }
                return LRESULT(0);
            }
            if rt.translate_mode_active && !rt.overlay_layouts.is_empty() {
                if vk == 32 {
                    if lparam.0 & (1 << 30) == 0 {
                        rt.repaint_all();
                    }
                    return LRESULT(0);
                }
                if ctrl && matches!(vk, 66 | 76) {
                    rt.pending_modal = Some(PendingOverlayModal::Read(hwnd, vk == 66));
                    return LRESULT(0);
                }
            }
            if vk == VK_TAB.0 as u32 {
                if rt.translate_mode_active && !rt.overlay_layouts.is_empty() {
                    rt.show_translated = !rt.show_translated;
                    rt.repaint_all();
                } else if rt.session.phase == CapturePhase::HoverDetect {
                    rt.session.cycle_hover_depth(1);
                    rt.repaint_all();
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'A' as u32 {
                rt.session.select_current_monitor();
                rt.repaint_all();
                return LRESULT(0);
            }
            if ctrl && vk == b'C' as u32 {
                // OCR 或翻译模式下若有自由划选的文字，Ctrl+C 优先复制选中文字而不关闭截图，方便继续选其他词！
                if let Some(txt) = rt.current_active_selected_text() {
                    let cnt = txt.chars().count();
                    rt.status_toast = Some(
                        copy_text_to_clipboard(rt.primary_hwnd, &txt)
                            .map_or_else(|e| e, |_| format!("已复制划选文字（{cnt} 字）")),
                    );
                    rt.repaint_all();
                    return LRESULT(0);
                }
                rt.finish_copy();
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 as u32 {
                if rt.record_mode {
                    rt.handle_toolbar_button(ToolbarBtn::Record, hwnd);
                } else {
                    rt.finish_copy();
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'T' as u32 {
                rt.finish_pin();
                return LRESULT(0);
            }
            if ctrl && vk == b'S' as u32 {
                rt.request_save_as();
                return LRESULT(0);
            }
            if ctrl && vk == b'Z' as u32 {
                if rt.annotations.undo() {
                    rt.session.has_annotations = !rt.annotations.is_empty();
                    rt.invalidate_mosaic_cache();
                    rt.repaint_all();
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'Y' as u32 {
                if rt.annotations.redo() {
                    rt.session.has_annotations = !rt.annotations.is_empty();
                    rt.invalidate_mosaic_cache();
                    rt.repaint_all();
                }
                return LRESULT(0);
            }
            if (vk == VK_DELETE.0 as u32 || vk == VK_BACK.0 as u32)
                && rt.annotations.delete_selected()
            {
                rt.session.has_annotations = !rt.annotations.is_empty();
                rt.invalidate_mosaic_cache();
                rt.repaint_all();
                return LRESULT(0);
            }
            if !ctrl
                && (b'1' as u32..=b'9' as u32).contains(&vk)
                && rt.session.selection_px.is_some()
            {
                if let Some(t) = AnnotationTool::from_digit_key((vk - b'0' as u32) as u8) {
                    rt.handle_toolbar_button(ToolbarBtn::Tool(t), hwnd);
                }
                return LRESULT(0);
            }
            if vk == VK_OEM_COMMA.0 as u32 {
                rt.session.step_selection_history(-1);
                rt.repaint_all();
                return LRESULT(0);
            }
            if vk == VK_OEM_PERIOD.0 as u32 {
                rt.session.step_selection_history(1);
                rt.repaint_all();
                return LRESULT(0);
            }
            let nudge = if vk == VK_LEFT.0 as u32 {
                Some((-1, 0))
            } else if vk == VK_RIGHT.0 as u32 {
                Some((1, 0))
            } else if vk == VK_UP.0 as u32 {
                Some((0, -1))
            } else if vk == VK_DOWN.0 as u32 {
                Some((0, 1))
            } else {
                None
            };
            if let Some((dx, dy)) = nudge {
                rt.session.nudge_selection(dx, dy, shift);
                rt.repaint_all();
                return LRESULT(0);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
