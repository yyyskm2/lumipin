use super::*;

pub(super) fn show_pin_context_menu(snap: &PinMenuSnapshot) -> i32 {
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return 0;
        };
        let add =
            |id: usize,
             label: &str,
             flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS| {
                let w = to_wide_null(label);
                let _ = AppendMenuW(hmenu, flags, id, PCWSTR(w.as_ptr()));
            };
        if snap.selected_char_count > 0 {
            add(
                200,
                &format!("复制选中文字 ({} 字)\tCtrl+C", snap.selected_char_count),
                MF_STRING,
            );
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        add(201, "复制图像 (Ctrl+C)", MF_STRING);
        add(202, "保存图片... (Ctrl+S)", MF_STRING);
        add(203, snap.copy_label, MF_STRING);
        add(
            214,
            if snap.text_select_mode {
                "退出自由划选文字模式 (T)"
            } else {
                "自由划选文字模式 (T)"
            },
            if snap.text_select_mode {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            },
        );
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add(215, "与最近贴图左右对比", MF_STRING);
        add(216, "与最近贴图上下对比", MF_STRING);
        add(204, "原位翻译当前贴图", MF_STRING);
        if snap.has_layouts {
            add(
                205,
                if snap.show_translated {
                    "切换查看原图 (Tab)"
                } else {
                    "切换查看译图 (Tab)"
                },
                MF_STRING,
            );
        }
        if let Ok(lang_sub) = CreatePopupMenu() {
            for (idx, (code, label)) in TARGET_LANGUAGES.iter().enumerate() {
                let w = to_wide_null(label);
                let fl = if snap.target_lang.eq_ignore_ascii_case(code) {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(lang_sub, fl, 400 + idx, PCWSTR(w.as_ptr()));
            }
            let sub_lbl = to_wide_null("翻译目标语言");
            let _ = AppendMenuW(
                hmenu,
                MF_POPUP,
                lang_sub.0 as usize,
                PCWSTR(sub_lbl.as_ptr()),
            );
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add(
            206,
            if snap.editing_annotations {
                "退出二次标注 (Esc)"
            } else {
                "原地二次标注 (箭头/矩形/马赛克)"
            },
            if snap.editing_annotations {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            },
        );
        add(207, "顺时针旋转 90° (Ctrl+R)", MF_STRING);
        add(208, "水平翻转 (H)", MF_STRING);
        add(209, "垂直翻转 (V)", MF_STRING);
        add(210, "重置 100% 缩放", MF_STRING);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add(
            211,
            "鼠标穿透 (F3)",
            if snap.click_through {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            },
        );
        add(
            212,
            "窗口细边框",
            if snap.shadow_enabled {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            },
        );
        add(213, "关闭贴图 (Esc / 中键)", MF_STRING);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // 调用 TrackPopupMenuEx 前激活贴图窗，确保点击菜单外部自动收起。
        let _ = SetForegroundWindow(snap.hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN).0,
            pt.x,
            pt.y,
            snap.hwnd,
            None,
        )
        .0;
        let _ = DestroyMenu(hmenu);
        cmd
    }
}

pub(super) fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

pub(super) fn read_pin_ime_string(
    hwnd: HWND,
    index: windows::Win32::UI::Input::Ime::IME_COMPOSITION_STRING,
) -> Option<String> {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let byte_len = ImmGetCompositionStringW(himc, index, None, 0);
        let res = if byte_len > 0 {
            let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
            let actual = ImmGetCompositionStringW(
                himc,
                index,
                Some(buf.as_mut_ptr() as *mut c_void),
                byte_len as u32,
            );
            if actual > 0 {
                let u16_len = (actual as usize / 2).min(buf.len());
                Some(String::from_utf16_lossy(&buf[..u16_len]))
            } else {
                None
            }
        } else {
            None
        };
        let _ = ImmReleaseContext(hwnd, himc);
        res
    }
}

pub(super) fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

pub(super) unsafe fn trigger_save_pin_modal(
    hwnd: HWND,
    key: isize,
    mgr_ptr: *mut PinWindowManager,
    gpu: &SharedGpu,
    cfg: &AppConfig,
) {
    // 在进入模态保存对话框前先导出图像并释放所有 &mut 借用，彻底避免嵌套消息循环别名 UB。
    let export_res = {
        let mgr = &*mgr_ptr;
        mgr.pins.get(&key).map(|p| export_pin_final_image(p, gpu))
    };
    let img = match export_res {
        Some(Ok(img)) => img,
        Some(Err(e)) => {
            if let Some(p) = (&mut *mgr_ptr).pins.get_mut(&key) {
                p.status_badge = Some(e);
                render_pin_window(p, gpu);
            }
            return;
        }
        None => return,
    };
    let def_dir = if cfg.last_save_dir.is_empty() {
        None
    } else {
        Some(PathBuf::from(&cfg.last_save_dir))
    };

    let chosen = show_save_image_dialog(hwnd, def_dir.as_deref(), "LumiPin.png");

    if let Some(path) = chosen {
        let result = save_image_wic(&img, &path);
        if let Some(p) = (&mut *mgr_ptr).pins.get_mut(&key) {
            p.status_badge = Some(result.map_or_else(|e| e, |_| "贴图已保存".into()));
            render_pin_window(p, gpu);
        }
    }
}

pub(super) unsafe extern "system" fn pin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLOSE
        && (PIN_IN_MODAL.with(Cell::get) || ACTIVE_MANAGER_PTR.with(|p| p.borrow().is_null()))
    {
        DEFERRED_CLOSE.with(|q| {
            let mut q = q.borrow_mut();
            let key = hwnd.0 as isize;
            if !q.contains(&key) {
                q.push(key);
            }
        });
        return LRESULT(0);
    }
    if PIN_IN_MODAL.with(Cell::get) {
        if msg == WM_ACTIVATE {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(hwnd, None, false);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    struct CallbackGuard;
    impl Drop for CallbackGuard {
        fn drop(&mut self) {
            PIN_IN_MODAL.with(|f| f.set(false));
        }
    }
    PIN_IN_MODAL.with(|f| f.set(true));
    let _guard = CallbackGuard;
    let mgr_ptr = ACTIVE_MANAGER_PTR.with(|p| *p.borrow());
    let gpu_ptr = ACTIVE_GPU_PTR.with(|p| *p.borrow());
    let cfg_ptr = ACTIVE_CONFIG_PTR.with(|p| *p.borrow());
    if mgr_ptr.is_null() || gpu_ptr.is_null() || cfg_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let gpu = &*gpu_ptr;
    let cfg = &*cfg_ptr;
    let key = hwnd.0 as isize;

    if msg == WM_PAINT {
        let _ = ValidateRect(hwnd, None);
        let mgr = &mut *mgr_ptr;
        if let Some(pin) = mgr.pins.get_mut(&key) {
            pin.focused = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() == hwnd;
            render_pin_window(pin, gpu);
        }
        return LRESULT(0);
    }

    match msg {
        WM_CLOSE | WM_DESTROY => {
            let mgr = &mut *mgr_ptr;
            if msg == WM_DESTROY {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    pin.hwnd = HWND::default();
                }
            }
            mgr.close_pin(key, gpu);
            LRESULT(0)
        }
        REBUILD_SURFACE => {
            let mgr = &mut *mgr_ptr;
            if mgr
                .pins
                .get(&key)
                .is_some_and(|p| !p.repair_attempted.replace(true))
            {
                mgr.repair_requested = true;
            }
            LRESULT(0)
        }
        WM_ACTIVATE | WM_DPICHANGED => {
            if let Some(pin) = (&mut *mgr_ptr).pins.get_mut(&key) {
                if msg == WM_DPICHANGED {
                    let dpi = (wparam.0 & 0xffff) as f32;
                    if let Err(e) =
                        pin.surface
                            .resize(pin.surface.width_px, pin.surface.height_px, dpi)
                    {
                        pin.status_badge = Some(e);
                    }
                } else {
                    pin.focused = (wparam.0 & 0xffff) != 0;
                }
                render_pin_window(pin, gpu);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CHAR | WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION => {
            if let Some(pin) = (&mut *mgr_ptr).pins.get_mut(&key) {
                if let Some(te) = pin.text_input.as_mut() {
                    if msg == WM_CHAR {
                        if !te.ime_composing {
                            if let Some(ch) =
                                char::from_u32(wparam.0 as u32).filter(|c| !c.is_control())
                            {
                                te.insert_str(ch.encode_utf8(&mut [0; 4]));
                                render_pin_window(pin, gpu);
                            }
                        }
                        return LRESULT(0);
                    }
                    if msg == WM_IME_COMPOSITION {
                        let lp = lparam.0 as u32;
                        if (lp & GCS_COMPSTR.0) != 0 {
                            let comp = read_pin_ime_string(hwnd, GCS_COMPSTR).unwrap_or_default();
                            te.update_ime(comp);
                        }
                        if (lp & GCS_RESULTSTR.0) != 0 {
                            if let Some(committed) = read_pin_ime_string(hwnd, GCS_RESULTSTR) {
                                te.commit_ime(&committed);
                            }
                        }
                        render_pin_window(pin, gpu);
                        return LRESULT(0);
                    }
                    if msg == WM_IME_STARTCOMPOSITION {
                        te.start_ime();
                    } else {
                        te.end_ime();
                        render_pin_window(pin, gpu);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_RBUTTONUP => {
            if let Some(pin) = (&mut *mgr_ptr).pins.get_mut(&key) {
                commit_pin_text(pin);
            }
            let snap_opt = {
                let mgr = &*mgr_ptr;
                mgr.pins.get(&key).map(|pin| PinMenuSnapshot {
                    hwnd: pin.hwnd,
                    has_layouts: !pin.overlay_layouts.is_empty(),
                    selected_char_count: pin.doc.selected_char_count(),
                    text_select_mode: pin.doc.text_select_mode,
                    copy_label: if pin.doc.show_translated && !pin.doc.translated_blocks.is_empty()
                    {
                        "复制全部译文"
                    } else if pin
                        .doc
                        .ocr_doc
                        .as_ref()
                        .is_some_and(|d| d.lines.iter().any(|l| !l.text.trim().is_empty()))
                    {
                        "复制全部原文"
                    } else if matches!(
                        cfg.ocr_engine,
                        crate::config::OcrEngineKind::WinRt
                            | crate::config::OcrEngineKind::RapidOcr
                    ) {
                        "本机识别并复制文字"
                    } else {
                        "发送至自定义 OCR 并复制文字"
                    },
                    show_translated: pin.doc.show_translated,
                    target_lang: pin.target_lang.clone(),
                    editing_annotations: pin.doc.editing_annotations,
                    click_through: pin.doc.transform.click_through,
                    shadow_enabled: pin.doc.transform.shadow_enabled,
                })
            };
            let Some(snap) = snap_opt else {
                return LRESULT(0);
            };

            let cmd = show_pin_context_menu(&snap);

            if cmd == 202 {
                trigger_save_pin_modal(hwnd, key, mgr_ptr, gpu, cfg);
                return LRESULT(0);
            }

            let mgr = &mut *mgr_ptr;
            match cmd {
                200 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        if let Some(sel) = pin.doc.selected_text() {
                            let cnt = sel.chars().count();
                            pin.status_badge = Some(
                                copy_text_to_clipboard(hwnd, &sel)
                                    .map_or_else(|e| e, |_| format!("已复制选中文字（{cnt} 字）")),
                            );
                            render_pin_window(pin, gpu);
                        }
                    }
                }
                201 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.status_badge = Some(
                            export_pin_final_image(pin, gpu)
                                .and_then(|img| copy_owned_image(hwnd, img))
                                .map_or_else(|e| e, |_| "已复制贴图".into()),
                        );
                        render_pin_window(pin, gpu);
                    }
                }
                203 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        let text =
                            if pin.doc.show_translated && !pin.doc.translated_blocks.is_empty() {
                                pin.doc
                                    .translated_blocks
                                    .iter()
                                    .map(|b| b.translated_text.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            } else if let Some(ref ocr) = pin.doc.ocr_doc {
                                ocr.full_text()
                            } else {
                                String::new()
                            };
                        if !text.is_empty() {
                            pin.status_badge = Some(
                                copy_text_to_clipboard(hwnd, &text)
                                    .map_or_else(|e| e, |_| "已复制文字".into()),
                            );
                        } else {
                            mgr.trigger_pin_ocr_or_translate(key, cfg, PinOcrAction::OcrAndCopy);
                        }
                        if let Some(p) = mgr.pins.get(&key) {
                            render_pin_window(p, gpu);
                        }
                    }
                }
                204 => {
                    if let Some(p) = mgr.pins.get_mut(&key) {
                        p.source = Default::default();
                        p.source_lang = cfg.source_lang.clone();
                    }
                    let lang = mgr
                        .pins
                        .get(&key)
                        .map(|p| p.target_lang.clone())
                        .unwrap_or_else(|| cfg.target_lang.clone());
                    mgr.trigger_pin_ocr_or_translate(key, cfg, PinOcrAction::Translate(lang));
                    if let Some(pin) = mgr.pins.get(&key) {
                        render_pin_window(pin, gpu);
                    }
                }
                205 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.toggle_translated_layer();
                        pin.status_badge = Some(if pin.doc.show_translated {
                            "译图".to_string()
                        } else {
                            "原图".to_string()
                        });
                        render_pin_window(pin, gpu);
                    }
                }
                206 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.editing_annotations = !pin.doc.editing_annotations;
                        if pin.doc.editing_annotations {
                            pin.doc.text_select_mode = false;
                            pin.doc.clear_text_selection();
                        }
                        pin.status_badge = if pin.doc.editing_annotations {
                            Some("二次标注 · 1–9 选工具 · 滚轮调大小 · Esc 退出".to_string())
                        } else {
                            None
                        };
                        render_pin_window(pin, gpu);
                    }
                }
                214 => {
                    mgr.toggle_text_select_mode(key, gpu, cfg);
                }
                207 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.rotate_cw_90();
                        sync_pin_window_geometry(pin, None);
                        render_pin_window(pin, gpu);
                    }
                }
                208 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.toggle_flip_h();
                        render_pin_window(pin, gpu);
                    }
                }
                209 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.toggle_flip_v();
                        render_pin_window(pin, gpu);
                    }
                }
                210 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.scale = 1.0;
                        sync_pin_window_geometry(pin, None);
                        pin.status_badge = Some(format!("{:.1}%", pin.doc.transform.scale * 100.));
                        render_pin_window(pin, gpu);
                    }
                }
                211 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.click_through = !pin.doc.transform.click_through;
                        apply_click_through_style(hwnd, pin.doc.transform.click_through);
                        pin.status_badge = Some(if pin.doc.transform.click_through {
                            "鼠标穿透已开启（托盘可取消）".to_string()
                        } else {
                            "已关闭穿透".to_string()
                        });
                        render_pin_window(pin, gpu);
                    }
                }
                212 => {
                    if let Some(pin) = mgr.pins.get_mut(&key) {
                        pin.doc.transform.shadow_enabled = !pin.doc.transform.shadow_enabled;
                        render_pin_window(pin, gpu);
                    }
                }
                action @ (215 | 216) => compare_pins(mgr, key, gpu, action == 216),
                213 => mgr.close_pin(key, gpu),
                c if c >= 400 && (c - 400) < TARGET_LANGUAGES.len() as i32 => {
                    let (code, _) = TARGET_LANGUAGES[(c - 400) as usize];
                    mgr.trigger_pin_ocr_or_translate(
                        key,
                        cfg,
                        PinOcrAction::Translate(code.to_string()),
                    );
                    if let Some(pin) = mgr.pins.get(&key) {
                        render_pin_window(pin, gpu);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let edge_cursor = |edge: PinResizeEdge| match edge {
                PinResizeEdge::TopLeft | PinResizeEdge::BottomRight => IDC_SIZENWSE,
                PinResizeEdge::TopRight | PinResizeEdge::BottomLeft => IDC_SIZENESW,
                PinResizeEdge::Top | PinResizeEdge::Bottom => IDC_SIZENS,
                PinResizeEdge::Left | PinResizeEdge::Right => IDC_SIZEWE,
            };
            let mgr = &*mgr_ptr;
            if let Some(pin) = mgr.pins.get(&key) {
                let cursor_id = if let Some(edge) = pin.resizing_edge {
                    edge_cursor(edge)
                } else {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let mut rc = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut rc);
                    let vx = (pt.x - rc.left) as f32;
                    let vy = (pt.y - rc.top) as f32;
                    let edge_px = 7.0 * (pin.surface.dpi / 96.0).max(1.0);
                    match pin
                        .doc
                        .hit_zone_with_edge(vx, vy, is_key_down(VK_MENU.0), edge_px)
                    {
                        PinHitZone::ResizeWindow(edge) => edge_cursor(edge),
                        PinHitZone::SelectText => IDC_IBEAM,
                        PinHitZone::EditAnnotation => IDC_CROSS,
                        PinHitZone::DragWindow => IDC_SIZEALL,
                    }
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDBLCLK => {
            let (vx, vy) = lparam_xy(lparam);
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                if !pin.doc.transform.collapsed
                    && !pin.doc.editing_annotations
                    && !is_key_down(VK_MENU.0)
                {
                    if let Some(line_txt) = pin.doc.select_line_at_view_point(vx, vy) {
                        let cnt = line_txt.chars().count();
                        pin.status_badge = Some(
                            copy_text_to_clipboard(hwnd, &line_txt)
                                .map_or_else(|e| e, |_| format!("已复制该行文字（{cnt} 字）")),
                        );
                        render_pin_window(pin, gpu);
                        return LRESULT(0);
                    }
                }
                pin.doc.transform.collapsed = !pin.doc.transform.collapsed;
                pin.doc.clear_text_selection();
                pin.status_badge = None;
                sync_pin_window_geometry(pin, None);
                render_pin_window(pin, gpu);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (vx, vy) = lparam_xy(lparam);
            let mgr = &mut *mgr_ptr;
            let guides = mgr
                .pins
                .iter()
                .filter(|(id, _)| **id != key)
                .map(|(_, p)| {
                    let pos = p.doc.screen_pos_px;
                    let (w, h) = p.doc.window_pixel_size();
                    RectPx::new(pos.x, pos.y, pos.x + w as i32, pos.y + h as i32)
                })
                .collect::<Vec<_>>();
            if let Some(pin) = mgr.pins.get_mut(&key) {
                let scale = pin.surface.dpi / 96.;
                if show_source_button(pin)
                    && (6.0..=94.).contains(&(vx / scale))
                    && (6.0..=28.).contains(&(vy / scale))
                {
                    pin.source.toggle(cfg);
                    let lang = pin.target_lang.clone();
                    mgr.trigger_pin_ocr_or_translate(key, cfg, PinOcrAction::Translate(lang));
                    if let Some(p) = mgr.pins.get(&key) {
                        render_pin_window(p, gpu);
                    }
                    return LRESULT(0);
                }
                commit_pin_text(pin);
                pin.focused = true;
                let edge_px = 7.0 * (pin.surface.dpi / 96.0).max(1.0);
                let zone = pin
                    .doc
                    .hit_zone_with_edge(vx, vy, is_key_down(VK_MENU.0), edge_px);
                let _ = SetCapture(hwnd);
                match zone {
                    PinHitZone::ResizeWindow(edge) => {
                        if pin.doc.clear_text_selection() {
                            pin.status_badge = None;
                        }
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let mut rc = RECT::default();
                        let _ = GetWindowRect(hwnd, &mut rc);
                        pin.resizing_edge = Some(edge);
                        pin.resize_start_screen = pt;
                        pin.resize_start_rect = RectPx::new(rc.left, rc.top, rc.right, rc.bottom);
                        pin.resize_start_scale = pin.doc.transform.scale;
                        pin.resize_start_viewport_h = pin.doc.scroll_viewport_h;
                        render_pin_window(pin, gpu);
                    }
                    PinHitZone::DragWindow => {
                        if pin.doc.clear_text_selection() {
                            pin.status_badge = None;
                        }
                        render_pin_window(pin, gpu);
                        pin.dragging_window = true;
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        pin.drag_start_screen = pt;
                        pin.guides = guides;
                        pin.guides.extend(
                            crate::win::enumerate_virtual_desktop()
                                .monitors
                                .into_iter()
                                .map(|m| m.work_area_px),
                        );
                        pin.drag_start_win_pos = pin.doc.screen_pos_px;
                    }
                    PinHitZone::SelectText => {
                        pin.selecting_text = true;
                        pin.sel_start_view = (vx, vy);
                        pin.sel_curr_view = (vx, vy);
                        pin.doc.begin_glyph_selection(vx, vy);
                        render_pin_window(pin, gpu);
                    }
                    PinHitZone::EditAnnotation => {
                        render_pin_window(pin, gpu);
                        let (bx, by) = pin.doc.doc_view_to_base_px(vx, vy);
                        if pin.active_tool == AnnotationTool::Text {
                            pin.draw_start_base = (bx, by);
                            pin.doc.annotations.selected_id = None;
                            pin.text_input = Some(MultilineTextInput::default());
                            pin.status_badge = Some("Ctrl+Enter 确认 · Esc 取消".into());
                            let _ = ReleaseCapture();
                            render_pin_window(pin, gpu);
                        } else if pin.active_tool == AnnotationTool::StepNumber {
                            let num = pin.doc.annotations.next_step_number();
                            pin.doc.annotations.push_item(
                                pin.active_style,
                                AnnotationKind::StepNumber {
                                    cx: bx,
                                    cy: by,
                                    number: num,
                                    radius: pin.active_style.step_radius,
                                    tail: None,
                                },
                            );
                            let _ = ReleaseCapture();
                            render_pin_window(pin, gpu);
                        } else if pin.active_tool == AnnotationTool::Eraser {
                            pin.drawing_annotation = true;
                            pin.draw_start_base = (bx, by);
                            pin.draw_curr_base = (bx, by);
                            pin.draw_points.clear();
                            pin.draw_points.push((bx, by));
                            render_pin_window(pin, gpu);
                        } else {
                            pin.drawing_annotation = true;
                            pin.draw_start_base = (bx, by);
                            pin.draw_curr_base = (bx, by);
                            pin.draw_points.clear();
                            pin.draw_points.push((bx, by));
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (vx, vy) = lparam_xy(lparam);
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                if let Some(edge) = pin.resizing_edge {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let dx = pt.x - pin.resize_start_screen.x;
                    let dy = pt.y - pin.resize_start_screen.y;
                    let prev_transform = pin.doc.transform;
                    let prev_pos = pin.doc.screen_pos_px;
                    let prev_vh = pin.doc.scroll_viewport_h;
                    let (new_pos, new_w, new_h) = pin.doc.resize_from_edge(
                        edge,
                        pin.resize_start_rect,
                        pin.resize_start_scale,
                        pin.resize_start_viewport_h,
                        dx,
                        dy,
                    );
                    let dpi = GetDpiForWindow(hwnd).max(96) as f32;
                    if let Err(e) = pin.surface.resize(new_w, new_h, dpi) {
                        pin.doc.transform = prev_transform;
                        pin.doc.screen_pos_px = prev_pos;
                        pin.doc.scroll_viewport_h = prev_vh;
                        let (w, h) = pin.doc.window_pixel_size();
                        let _ = pin.surface.resize(w, h, dpi);
                        pin.status_badge = Some(e);
                    } else {
                        let z = if pin.doc.transform.topmost {
                            HWND_TOPMOST
                        } else {
                            HWND_NOTOPMOST
                        };
                        let _ = SetWindowPos(
                            hwnd,
                            z,
                            new_pos.x,
                            new_pos.y,
                            new_w as i32,
                            new_h as i32,
                            SWP_NOACTIVATE,
                        );
                        pin.last_transform = pin.doc.transform;
                        pin.status_badge = Some(format!("{:.0}%", pin.doc.transform.scale * 100.0));
                    }
                    render_pin_window(pin, gpu);
                } else if pin.dragging_window {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let nx = pin.drag_start_win_pos.x + (pt.x - pin.drag_start_screen.x);
                    let ny = pin.drag_start_win_pos.y + (pt.y - pin.drag_start_screen.y);
                    let raw = PointPx::new(nx, ny);
                    let PointPx { x: nx, y: ny } = if is_key_down(VK_MENU.0) {
                        raw
                    } else {
                        snap_origin(
                            raw,
                            pin.doc.window_pixel_size(),
                            &pin.guides,
                            (6. * pin.surface.dpi / 96.) as i32,
                        )
                    };
                    pin.doc.screen_pos_px = PointPx::new(nx, ny);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND::default(),
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    let dpi = GetDpiForWindow(hwnd) as f32;
                    if pin.surface.dpi != dpi {
                        let _ =
                            pin.surface
                                .resize(pin.surface.width_px, pin.surface.height_px, dpi);
                        render_pin_window(pin, gpu);
                    }
                } else if pin.selecting_text {
                    pin.sel_curr_view = (vx, vy);
                    if pin.doc.update_glyph_selection(vx, vy) {
                        render_pin_window(pin, gpu);
                    }
                } else if pin.drawing_annotation {
                    let (bx, by) = pin.doc.doc_view_to_base_px(vx, vy);
                    pin.draw_curr_base = (bx, by);
                    pin.draw_points.push((bx, by));
                    render_pin_window(pin, gpu);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (vx, vy) = lparam_xy(lparam);
            let _ = ReleaseCapture();
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                pin.dragging_window = false;
                if pin.resizing_edge.take().is_some() {
                    render_pin_window(pin, gpu);
                }
                if pin.selecting_text {
                    pin.selecting_text = false;
                    pin.doc.update_glyph_selection(vx, vy);
                    let drag_dist = (vx - pin.sel_start_view.0).hypot(vy - pin.sel_start_view.1);
                    let single_click_only = drag_dist < 3.0
                        && pin.doc.ocr_sel_range.is_none_or(|(a, b)| a == b)
                        && pin.doc.trans_sel_range.is_none_or(|(a, b)| a == b);
                    if single_click_only {
                        pin.doc.clear_text_selection();
                        if !pin.doc.text_select_mode {
                            pin.status_badge = None;
                        }
                    } else {
                        let cnt = pin.doc.selected_char_count();
                        if cnt > 0 {
                            pin.status_badge = Some(format!("已选 {cnt} 字 · Ctrl+C 复制"));
                        }
                    }
                    render_pin_window(pin, gpu);
                }
                if pin.drawing_annotation {
                    let (bx, by) = pin.doc.doc_view_to_base_px(vx, vy);
                    pin.draw_curr_base = (bx, by);
                    let moved_enough =
                        (bx - pin.draw_start_base.0).hypot(by - pin.draw_start_base.1) >= 3.0
                            || pin.draw_points.len() >= 3
                            || pin.active_tool == AnnotationTool::Eraser;
                    if moved_enough {
                        if pin.active_tool == AnnotationTool::Eraser {
                            pin.doc.annotations.push_eraser_stroke(
                                pin.draw_points.clone(),
                                pin.active_style.eraser_radius,
                            );
                            rebuild_mosaiced_bitmap(pin);
                        } else if let Some(item) = build_pin_preview_annotation(pin) {
                            pin.doc.annotations.push_item(item.style, item.kind);
                            rebuild_mosaiced_bitmap(pin);
                        }
                    }
                    pin.drawing_annotation = false;
                    pin.draw_points.clear();
                    render_pin_window(pin, gpu);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            let mgr = &mut *mgr_ptr;
            if is_key_down(VK_SHIFT.0) && is_key_down(VK_CONTROL.0) {
                for pin in mgr.pins.values_mut().filter(|p| !p.doc.transform.collapsed) {
                    pin.doc.transform.scale *= if delta > 0. { 1.1 } else { 1. / 1.1 };
                    sync_pin_window_geometry(pin, None);
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if let Some(pin) = mgr.pins.get_mut(&key) {
                if is_key_down(VK_CONTROL.0) {
                    pin.doc.transform.adjust_opacity(delta * 0.08);
                    apply_window_opacity(hwnd, pin.doc.transform.opacity);
                    pin.status_badge = Some(format!(
                        "透明度 {}%",
                        (pin.doc.transform.opacity * 100.0).round() as i32
                    ));
                    render_pin_window(pin, gpu);
                } else if pin.doc.editing_annotations && !pin.doc.transform.collapsed {
                    if pin.doc.annotations.wheel_size(
                        Some(pin.active_tool),
                        &mut pin.active_style,
                        delta.signum() as i32,
                    ) {
                        rebuild_mosaiced_bitmap(pin);
                        pin.status_badge = pin
                            .doc
                            .annotations
                            .wheel_size_hint(Some(pin.active_tool), pin.active_style);
                        render_pin_window(pin, gpu);
                    }
                } else if !pin.doc.transform.collapsed {
                    if pin.doc.is_scroll_reading() && !is_key_down(VK_SHIFT.0) {
                        let vh = pin.doc.window_pixel_size().1.max(1) as f32;
                        let step = (vh * 0.18).max(96.0);
                        pin.doc.scroll_by(-delta * step);
                        let max_s = pin.doc.max_scroll_y().max(1.0);
                        let pct = ((pin.doc.scroll_offset_y / max_s) * 100.0).round() as i32;
                        pin.status_badge = Some(format!("浏览 {pct}% · Shift+滚轮缩放"));
                        render_pin_window(pin, gpu);
                    } else {
                        let factor = if delta > 0.0 { 1.1 } else { 1.0 / 1.1 };
                        let next = pin.doc.transform.scale * factor;
                        pin.doc.transform.scale = [0.5f32, 1., 1.5, 2.]
                            .into_iter()
                            .find(|v| (next / v - 1.).abs() < 0.035)
                            .unwrap_or(next);
                        let mut cur = POINT::default();
                        let _ = GetCursorPos(&mut cur);
                        sync_pin_window_geometry(pin, Some(cur));
                        pin.status_badge = Some(format!(
                            "{}% · {} × {}",
                            (pin.doc.transform.scale * 100.0).round() as i32,
                            pin.surface.width_px,
                            pin.surface.height_px
                        ));
                        render_pin_window(pin, gpu);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let mgr = &mut *mgr_ptr;
            mgr.close_pin(key, gpu);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            let ctrl = is_key_down(VK_CONTROL.0);
            if let Some(pin) = (&mut *mgr_ptr).pins.get_mut(&key) {
                if let Some(te) = pin.text_input.as_mut() {
                    match te.handle_key(
                        vk,
                        ctrl,
                        is_key_down(windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT.0),
                    ) {
                        TextEditAction::Commit => commit_pin_text(pin),
                        TextEditAction::Cancel => {
                            pin.text_input = None;
                            pin.status_badge = None;
                        }
                        TextEditAction::Ignored => {
                            return DefWindowProcW(hwnd, msg, wparam, lparam)
                        }
                        TextEditAction::Changed => {}
                    }
                    render_pin_window(pin, gpu);
                    return LRESULT(0);
                }
            }
            if ctrl && vk == b'S' as u32 {
                trigger_save_pin_modal(hwnd, key, mgr_ptr, gpu, cfg);
                return LRESULT(0);
            }
            let mgr = &mut *mgr_ptr;
            if vk == VK_ESCAPE.0 as u32 {
                let handled = mgr.pins.get_mut(&key).is_some_and(|p| {
                    if p.translating {
                        p.requests.cancel();
                        p.translating = false;
                        p.status_badge = Some("翻译已取消".into());
                        render_pin_window(p, gpu);
                        true
                    } else if p.doc.editing_annotations {
                        p.doc.editing_annotations = false;
                        p.status_badge = None;
                        render_pin_window(p, gpu);
                        true
                    } else if p.doc.clear_text_selection() {
                        p.status_badge = if p.doc.text_select_mode {
                            Some("自由划选模式 · 拖拽选字 · Esc 退出".into())
                        } else {
                            None
                        };
                        render_pin_window(p, gpu);
                        true
                    } else if p.doc.text_select_mode {
                        p.doc.text_select_mode = false;
                        p.status_badge = None;
                        render_pin_window(p, gpu);
                        true
                    } else {
                        false
                    }
                });
                if !handled {
                    mgr.close_pin(key, gpu);
                }
                return LRESULT(0);
            }
            if vk == VK_TAB.0 as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if pin.doc.toggle_translated_layer() {
                        pin.status_badge = Some(if pin.doc.show_translated {
                            "译图".to_string()
                        } else {
                            "原图".to_string()
                        });
                        render_pin_window(pin, gpu);
                    }
                }
                return LRESULT(0);
            }
            if vk == VK_F3.0 as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    pin.doc.transform.click_through = !pin.doc.transform.click_through;
                    apply_click_through_style(hwnd, pin.doc.transform.click_through);
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'A' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if !pin.doc.transform.collapsed && !pin.doc.editing_annotations {
                        if let Some(all) = pin.doc.select_all_text() {
                            let cnt = all.chars().count();
                            pin.status_badge = Some(format!("已全选 {cnt} 字 · Ctrl+C 复制"));
                            render_pin_window(pin, gpu);
                        }
                    }
                }
                return LRESULT(0);
            }
            if !ctrl && vk == b'T' as u32 {
                if mgr
                    .pins
                    .get(&key)
                    .is_some_and(|p| !p.doc.transform.collapsed && !p.doc.editing_annotations)
                {
                    mgr.toggle_text_select_mode(key, gpu, cfg);
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'C' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if let Some(sel) = pin.doc.selected_text() {
                        let cnt = sel.chars().count();
                        pin.status_badge = Some(
                            copy_text_to_clipboard(hwnd, &sel)
                                .map_or_else(|e| e, |_| format!("已复制选中文字（{cnt} 字）")),
                        );
                    } else {
                        pin.status_badge = Some(
                            export_pin_final_image(pin, gpu)
                                .and_then(|img| copy_owned_image(hwnd, img))
                                .map_or_else(|e| e, |_| "已复制贴图".into()),
                        );
                    }
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'R' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    pin.doc.transform.rotate_cw_90();
                    sync_pin_window_geometry(pin, None);
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'Z' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if pin.doc.annotations.undo() {
                        rebuild_mosaiced_bitmap(pin);
                        render_pin_window(pin, gpu);
                    }
                }
                return LRESULT(0);
            }
            if ctrl && vk == b'Y' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if pin.doc.annotations.redo() {
                        rebuild_mosaiced_bitmap(pin);
                        render_pin_window(pin, gpu);
                    }
                }
                return LRESULT(0);
            }
            if !ctrl && vk == b'H' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    pin.doc.transform.toggle_flip_h();
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if !ctrl && vk == b'V' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    pin.doc.transform.toggle_flip_v();
                    render_pin_window(pin, gpu);
                }
                return LRESULT(0);
            }
            if !ctrl && (b'1' as u32..=b'9' as u32).contains(&vk) {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if pin.doc.editing_annotations {
                        if let Some(t) = AnnotationTool::from_digit_key((vk - b'0' as u32) as u8) {
                            pin.doc.annotations.selected_id = None;
                            pin.active_tool = t;
                            pin.status_badge = Some(format!("工具: {t:?}"));
                            render_pin_window(pin, gpu);
                        }
                    }
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
