use super::*;

pub(super) unsafe fn draw_text_str(
    hdc: HDC,
    text: &str,
    rect: &mut RECT,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut w = to_wide_null(text);
    let len = w.len().saturating_sub(1);
    let _ = DrawTextW(hdc, &mut w[..len], rect, flags);
}

pub(super) unsafe fn draw_card(
    hdc: HDC,
    theme: &ThemeGdi,
    dpi_scale: f32,
    bounds: RECT,
    title: &str,
) {
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let r = s(10);
    let old_br = SelectObject(hdc, HGDIOBJ(theme.br_card.0));
    let old_pen = SelectObject(hdc, HGDIOBJ(theme.pen_card_border.0));
    let _ = RoundRect(
        hdc,
        s(bounds.left),
        s(bounds.top),
        s(bounds.right),
        s(bounds.bottom),
        r,
        r,
    );
    SelectObject(hdc, old_br);
    SelectObject(hdc, old_pen);

    let old_font = SelectObject(hdc, HGDIOBJ(theme.font_section.0));
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut tr = RECT {
        left: s(bounds.left + 16),
        top: s(bounds.top + 10),
        right: s(bounds.right - 16),
        bottom: s(bounds.top + 32),
    };
    draw_text_str(hdc, title, &mut tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
    SelectObject(hdc, old_font);
}

pub(super) unsafe fn paint_settings_window(hwnd: HWND, st: &DialogState) {
    let mut ps = PAINTSTRUCT::default();
    let screen_dc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    // GDI 离屏内存双缓冲：整帧在内存中绘制完毕再一次性 BitBlt，彻底零闪烁
    let mem_dc = CreateCompatibleDC(screen_dc);
    let mem_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
    let hdc = if !mem_dc.0.is_null() && !mem_bmp.0.is_null() {
        mem_dc
    } else {
        screen_dc
    };

    let s = |v: i32| ((v as f32) * st.dpi_scale).round() as i32;

    // 1. 主内容背景与左侧导航背景
    FillRect(hdc, &rc, st.theme.br_bg);
    let sb_rect = RECT {
        left: 0,
        top: 0,
        right: s(SIDEBAR_W),
        bottom: rc.bottom,
    };
    FillRect(hdc, &sb_rect, st.theme.br_sidebar);

    // 侧边栏右分割线与底部分割线
    let div_v = RECT {
        left: s(SIDEBAR_W),
        top: 0,
        right: s(SIDEBAR_W) + 1,
        bottom: rc.bottom - s(FOOTER_H),
    };
    FillRect(hdc, &div_v, st.theme.br_divider);
    let div_h = RECT {
        left: 0,
        top: rc.bottom - s(FOOTER_H),
        right: rc.right,
        bottom: rc.bottom - s(FOOTER_H) + 1,
    };
    FillRect(hdc, &div_h, st.theme.br_divider);

    // 2. 侧边栏品牌区
    SetBkMode(hdc, TRANSPARENT);
    let old_font = SelectObject(hdc, HGDIOBJ(st.theme.font_title.0));
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut brand_r = RECT {
        left: s(20),
        top: s(20),
        right: s(SIDEBAR_W - 12),
        bottom: s(48),
    };
    draw_text_str(
        hdc,
        "LumiPin",
        &mut brand_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    SelectObject(hdc, HGDIOBJ(st.theme.font_small.0));
    SetTextColor(hdc, COL_TEXT_MUTED);
    let mut mode_r = RECT {
        left: s(20),
        top: s(46),
        right: s(SIDEBAR_W - 12),
        bottom: s(66),
    };
    let mode_txt = if st.portable {
        "Lumina · 便携模式"
    } else {
        "Lumina · 标准模式"
    };
    draw_text_str(
        hdc,
        mode_txt,
        &mut mode_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    // 3. 侧边栏导航项
    let nav_items = [
        (NavTab::General, "常规设置"),
        (NavTab::Keys, "快捷键"),
        (NavTab::Record, "录屏设置"),
        (NavTab::Ocr, "OCR 文字识别"),
        (NavTab::Translate, "原位翻译引擎"),
    ];
    for (tab, label) in nav_items {
        let nr = nav_item_rect(tab, st.dpi_scale);
        let active = st.active_tab == tab;
        let hovered = st.hover_tab == Some(tab);
        if active || hovered {
            let br = if active {
                st.theme.br_nav_active
            } else {
                st.theme.br_nav_hover
            };
            let old_b = SelectObject(hdc, HGDIOBJ(br.0));
            let old_p = SelectObject(
                hdc,
                HGDIOBJ(if active {
                    st.theme.pen_card_border.0
                } else {
                    st.theme.pen_divider.0
                }),
            );
            let rr = s(8);
            let _ = RoundRect(hdc, nr.left, nr.top, nr.right, nr.bottom, rr, rr);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
        }
        if active {
            let bar = RECT {
                left: nr.left + s(3),
                top: nr.top + s(8),
                right: nr.left + s(6),
                bottom: nr.bottom - s(8),
            };
            FillRect(hdc, &bar, st.theme.br_accent);
        }
        SelectObject(
            hdc,
            HGDIOBJ(if active {
                st.theme.font_section.0
            } else {
                st.theme.font_body.0
            }),
        );
        SetTextColor(
            hdc,
            if active {
                COL_TEXT_PRIMARY
            } else {
                COL_TEXT_MUTED
            },
        );
        let mut tr = RECT {
            left: nr.left + s(16),
            top: nr.top,
            right: nr.right - s(8),
            bottom: nr.bottom,
        };
        draw_text_str(hdc, label, &mut tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
    }

    // 4. 右侧页面头部标题与副标题
    let cx = SIDEBAR_W + 24;
    let card_r = 726;
    let (page_title, page_sub) = match st.active_tab {
        NavTab::General => ("常规设置", "启动、贴图与文件保存"),
        NavTab::Keys => ("全局快捷键", "点击后直接按组合键，保存时检查冲突"),
        NavTab::Record => ("录屏设置", "管理录制完成后的保存行为"),
        NavTab::Ocr => (
            "OCR 文字识别",
            "推荐使用 RapidOCR (PP-OCRv5) 本地高精度引擎，兼顾中英混排与离线隐私",
        ),
        NavTab::Translate => (
            "原位翻译引擎",
            "这里选择默认服务。翻译时单击 AI 与免费源切换按钮，仅当次生效",
        ),
    };
    SelectObject(hdc, HGDIOBJ(st.theme.font_title.0));
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut pt_r = RECT {
        left: s(cx),
        top: s(18),
        right: s(card_r),
        bottom: s(44),
    };
    draw_text_str(
        hdc,
        page_title,
        &mut pt_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    SelectObject(hdc, HGDIOBJ(st.theme.font_small.0));
    SetTextColor(hdc, COL_TEXT_MUTED);
    let mut ps_r = RECT {
        left: s(cx),
        top: s(44),
        right: s(card_r),
        bottom: s(64),
    };
    draw_text_str(
        hdc,
        page_sub,
        &mut ps_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    // 5. 按当前 Tab 绘制卡片容器
    let mk_r = |l: i32, t: i32, r: i32, b: i32| RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    match st.active_tab {
        NavTab::General => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 192),
                "启动与后台识别",
            );
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 218, card_r, 320),
                "保存位置",
            );
        }
        NavTab::Record => draw_card(
            hdc,
            &st.theme,
            st.dpi_scale,
            mk_r(cx, 76, card_r, 380),
            "录制与保存",
        ),
        NavTab::Keys => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 232),
                "全局快捷键",
            );
        }
        NavTab::Ocr => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 190),
                "引擎与语种",
            );
            let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
            match ocr_idx {
                0 => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 374),
                        "RapidOCR 本地模型与硬件加速（空闲 60 秒自动释放内存）",
                    );
                    // 状态指示小圆点
                    let ready = st.rapid_ready;
                    let dot_br = CreateSolidBrush(if ready { COL_OK } else { COL_WARN });
                    let old_dot_br = SelectObject(hdc, HGDIOBJ(dot_br.0));
                    let old_dot_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
                    let _ = Ellipse(hdc, s(cx + 84), s(293), s(cx + 93), s(302));
                    SelectObject(hdc, old_dot_br);
                    SelectObject(hdc, old_dot_pen);
                    let _ = DeleteObject(HGDIOBJ(dot_br.0));
                }
                1 => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 310),
                        "Windows 11 原生离线引擎说明",
                    );
                }
                _ => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 370),
                        "自定义视觉 / HTTP OCR 接口配置",
                    );
                }
            }
        }
        NavTab::Translate => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 224),
                "翻译引擎与目标语言",
            );
            let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
            if tr_idx == 0 {
                draw_card(
                    hdc,
                    &st.theme,
                    st.dpi_scale,
                    mk_r(cx, 240, card_r, 340),
                    "免费多源引擎说明",
                );
            } else {
                draw_card(
                    hdc,
                    &st.theme,
                    st.dpi_scale,
                    mk_r(cx, 240, card_r, 406),
                    "OpenAI 兼容接口配置（密钥经 Windows DPAPI 加密存储）",
                );
            }
        }
    }

    // 6. 统一绘制当前页可见输入框的圆角浅灰外壳（聚焦时高亮为主题蓝）
    let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
    let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
    let input_radius = s(7).max(4);
    for c in &st.controls {
        if !c.is_edit || !is_ctrl_visible(c.group, st.active_tab, ocr_idx, tr_idx) {
            continue;
        }
        let focused = st.focused_edit == Some(c.hwnd);
        let br = if focused {
            st.theme.br_input_focus
        } else {
            st.theme.br_input
        };
        let pen = if focused {
            st.theme.pen_input_focus
        } else {
            st.theme.pen_input_border
        };
        let old_br = SelectObject(hdc, HGDIOBJ(br.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let [bx, by, bw, bh] = c.bounds;
        let _ = RoundRect(
            hdc,
            s(bx),
            s(by),
            s(bx + bw),
            s(by + bh),
            input_radius,
            input_radius,
        );
        SelectObject(hdc, old_br);
        SelectObject(hdc, old_pen);
    }

    SelectObject(hdc, old_font);
    if hdc == mem_dc {
        let _ = BitBlt(screen_dc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
    }
    if !mem_dc.0.is_null() {
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteDC(mem_dc);
    }
    if !mem_bmp.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
    }
    let _ = EndPaint(hwnd, &ps);
}

pub(super) unsafe fn draw_owner_button(dis: &DRAWITEMSTRUCT, st: &DialogState) {
    let id = dis.CtlID as i32;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;
    let r = dis.rcItem;
    let radius = ((7.0 * st.dpi_scale).round() as i32).max(4);

    // 先用周边背景抹平圆角外区域
    let outer_br = if matches!(id, ID_BTN_SAVE | ID_BTN_CANCEL) {
        st.theme.br_bg
    } else if id == ID_BTN_EXIT_APP {
        st.theme.br_sidebar
    } else {
        st.theme.br_card
    };
    FillRect(dis.hDC, &r, outer_br);

    let (bg_br, border_pen, txt_col) = match id {
        ID_BTN_SAVE | ID_BTN_DOWNLOAD_RAPID => {
            if disabled {
                (
                    st.theme.br_divider,
                    st.theme.pen_card_border,
                    COL_TEXT_MUTED,
                )
            } else if pressed {
                (
                    st.theme.br_accent_pressed,
                    st.theme.pen_accent,
                    COL_TEXT_ON_ACCENT,
                )
            } else {
                (st.theme.br_accent, st.theme.pen_accent, COL_TEXT_ON_ACCENT)
            }
        }
        ID_BTN_EXIT_APP => (st.theme.br_danger, st.theme.pen_danger, COL_DANGER_TEXT),
        _ => {
            if disabled {
                (st.theme.br_bg, st.theme.pen_divider, COL_TEXT_MUTED)
            } else if pressed {
                (
                    st.theme.br_btn_sec_pressed,
                    st.theme.pen_card_border,
                    COL_TEXT_PRIMARY,
                )
            } else {
                (
                    st.theme.br_btn_sec,
                    st.theme.pen_card_border,
                    COL_TEXT_PRIMARY,
                )
            }
        }
    };

    let old_br = SelectObject(dis.hDC, HGDIOBJ(bg_br.0));
    let old_pen = SelectObject(dis.hDC, HGDIOBJ(border_pen.0));
    let _ = RoundRect(dis.hDC, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(dis.hDC, old_br);
    SelectObject(dis.hDC, old_pen);

    // 绘制按钮文字
    let len = GetWindowTextLengthW(dis.hwndItem);
    if len > 0 {
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(dis.hwndItem, &mut buf);
        SetBkMode(dis.hDC, TRANSPARENT);
        SetTextColor(dis.hDC, txt_col);
        let old_f = SelectObject(
            dis.hDC,
            HGDIOBJ(if id == ID_BTN_SAVE {
                st.theme.font_section.0
            } else {
                st.theme.font_body.0
            }),
        );
        let mut tr = r;
        let _ = DrawTextW(
            dis.hDC,
            &mut buf[..n as usize],
            &mut tr,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER,
        );
        SelectObject(dis.hDC, old_f);
    }
}
