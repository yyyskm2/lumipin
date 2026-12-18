//! 滚动长截图交互窗口：选区穿透式动态录制框 + 侧边 Lumina 磨砂控制小窗（自动/手动滚动 + 完成后复制/保存/贴图/分块 OCR）。

use crate::capture::capture_region_px;
use crate::capture::scroll::{
    merge_chunked_ocr_text, send_wheel_scroll_at, split_long_image_chunks, ScrollStitchConfig,
    ScrollStitcher, StitchFrameOutcome,
};
use crate::config::{AppConfig, OcrEngineKind};
use crate::coords::{PointPx, RectPx};
use crate::ocr::custom_vision::CustomVisionOcrBackend;
use crate::ocr::winrt_ocr::WinRtOcrBackend;
use crate::ocr::OcrBackend;
use crate::translate::http::WinHttpTransport;
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, save_image_wic, show_save_image_dialog,
    BgraImage,
};
use crate::win::to_wide_null;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, HBRUSH, HFONT, HGDIOBJ, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    KillTimer, LoadCursorW, MessageBoxW, RegisterClassW, SendMessageW, SetTimer, SetWindowTextW,
    ShowWindow, TranslateMessage, BS_PUSHBUTTON, HMENU, IDC_ARROW, MB_ICONINFORMATION, MB_OK, MSG,
    SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_KEYDOWN, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const SCROLL_CTRL_CLASS: &str = "LumiPin_ScrollCtrlClass";
const TIMER_CAPTURE_TICK: usize = 1;
const ID_LBL_STATUS: i32 = 2001;
const ID_BTN_AUTO: i32 = 2002;
const ID_BTN_FINISH: i32 = 2003;
const ID_BTN_CANCEL: i32 = 2004;
const ID_BTN_COPY_IMG: i32 = 2005;
const ID_BTN_SAVE_IMG: i32 = 2006;
const ID_BTN_PIN_IMG: i32 = 2007;
const ID_BTN_OCR_LONG: i32 = 2008;

/// 滚动长截图完成后返回给主控制器的结果。
pub enum ScrollSessionResult {
    Cancelled,
    CompletedCopied,
    CompletedSaved(PathBuf),
    PinLongImage { image: BgraImage, pos: PointPx },
}

struct ScrollSessionState {
    region_px: RectPx,
    stitcher: ScrollStitcher,
    auto_scroll: bool,
    recording: bool,
    no_change_streak: u32,
    too_fast_alert: bool,
    final_image: Option<BgraImage>,
    result: ScrollSessionResult,
    done: bool,
    cfg: AppConfig,
    ctrls: Vec<(i32, HWND)>,
}

thread_local! {
    static SCROLL_STATE: RefCell<Option<ScrollSessionState>> = const { RefCell::new(None) };
}

/// 启动滚动长截图控制浮窗（自动 + 手动双模兼容，完成后支持一键复制/保存/转贴图/分块提取全文）。
pub fn run_scroll_capture_session(
    region_px: RectPx,
    cfg: &AppConfig,
) -> ScrollSessionResult {
    let mut stitcher = ScrollStitcher::new(ScrollStitchConfig {
        max_height_px: cfg.max_scroll_height_px.clamp(2_000, 30_000),
        ignore_right_scrollbar_px: 20,
    });
    if let Ok(first) = capture_region_px(region_px) {
        stitcher.push_frame(first);
    }

    let class_w = to_wide_null(SCROLL_CTRL_CLASS);
    let title_w = to_wide_null("LumiPin 滚动长截图");
    let panel_w = 276;
    let panel_h = 266;
    let panel_x = (region_px.right + 12).max(20);
    let panel_y = region_px.top.max(20);

    unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else {
            return ScrollSessionResult::Cancelled;
        };
        let hinst: HINSTANCE = hmod.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(scroll_ctrl_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            panel_x,
            panel_y,
            panel_w,
            panel_h,
            None,
            None,
            hinst,
            None,
        ) else {
            return ScrollSessionResult::Cancelled;
        };

        let font_name = to_wide_null("Microsoft YaHei UI");
        let hfont: HFONT = CreateFontW(
            -14, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0,
            PCWSTR(font_name.as_ptr()),
        );

        let mut ctrls = Vec::new();
        let mut add = |cls: &str, txt: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: i32| {
            let cw = to_wide_null(cls);
            let tw = to_wide_null(txt);
            let ctrl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(cw.as_ptr()),
                PCWSTR(tw.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                x, y, w, h,
                hwnd,
                HMENU(id as isize as *mut _),
                hinst,
                None,
            )
            .unwrap_or_default();
            let _ = SendMessageW(ctrl, WM_SETFONT, WPARAM(hfont.0 as usize), LPARAM(1));
            ctrls.push((id, ctrl));
            ctrl
        };

        add(
            "STATIC",
            &format!(
                "正在采集选区 ({}×{} px)\n请向下滚动页面或点击「自动滚动」\n已拼接高度：{} px",
                region_px.width(),
                region_px.height(),
                stitcher.total_height()
            ),
            WINDOW_STYLE(0),
            14, 12, 236, 62,
            ID_LBL_STATUS,
        );
        add(
            "BUTTON", "开启自动滚动",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14, 82, 114, 30, ID_BTN_AUTO,
        );
        add(
            "BUTTON", "停止并预览",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            136, 82, 114, 30, ID_BTN_FINISH,
        );

        let b_copy = add(
            "BUTTON", "复制长图",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14, 124, 114, 30, ID_BTN_COPY_IMG,
        );
        let b_save = add(
            "BUTTON", "保存长图...",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            136, 124, 114, 30, ID_BTN_SAVE_IMG,
        );
        let b_pin = add(
            "BUTTON", "转缩放贴图",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14, 162, 114, 30, ID_BTN_PIN_IMG,
        );
        let b_ocr = add(
            "BUTTON", "分块提取全文",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            136, 162, 114, 30, ID_BTN_OCR_LONG,
        );
        add(
            "BUTTON", "取消 (Esc)",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14, 198, 236, 28, ID_BTN_CANCEL,
        );

        for b in [b_copy, b_save, b_pin, b_ocr] {
            let _ = EnableWindow(b, false);
        }

        SCROLL_STATE.with(|s| {
            *s.borrow_mut() = Some(ScrollSessionState {
                region_px,
                stitcher,
                auto_scroll: false,
                recording: true,
                no_change_streak: 0,
                too_fast_alert: false,
                final_image: None,
                result: ScrollSessionResult::Cancelled,
                done: false,
                cfg: cfg.clone(),
                ctrls,
            });
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(hwnd, TIMER_CAPTURE_TICK, 210, None);

        let mut msg = MSG::default();
        loop {
            let done = SCROLL_STATE.with(|s| s.borrow().as_ref().is_none_or(|st| st.done));
            if done {
                break;
            }
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_CAPTURE_TICK);
        let res = SCROLL_STATE.with(|s| {
            s.borrow_mut()
                .take()
                .map(|st| st.result)
                .unwrap_or(ScrollSessionResult::Cancelled)
        });
        let _ = DestroyWindow(hwnd);
        if !hfont.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(hfont.0));
        }
        res
    }
}

unsafe fn find_scroll_ctrl(ctrls: &[(i32, HWND)], id: i32) -> HWND {
    ctrls
        .iter()
        .find(|(cid, _)| *cid == id)
        .map(|(_, h)| *h)
        .unwrap_or_default()
}

unsafe fn update_status_label(st: &ScrollSessionState, text: &str) {
    let lbl = find_scroll_ctrl(&st.ctrls, ID_LBL_STATUS);
    let w = to_wide_null(text);
    let _ = SetWindowTextW(lbl, PCWSTR(w.as_ptr()));
}

unsafe fn finish_recording(hwnd: HWND, st: &mut ScrollSessionState) {
    st.recording = false;
    st.auto_scroll = false;
    let _ = KillTimer(hwnd, TIMER_CAPTURE_TICK);
    st.final_image = st.stitcher.finalize();
    let total_h = st.final_image.as_ref().map_or(0, |i| i.height);
    let total_w = st.final_image.as_ref().map_or(0, |i| i.width);
    update_status_label(
        st,
        &format!("拼接完成！总尺寸：{total_w} × {total_h} px\n请选择复制、保存、转贴图或分块提取文字"),
    );
    let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, ID_BTN_AUTO), false);
    let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, ID_BTN_FINISH), false);
    for id in [ID_BTN_COPY_IMG, ID_BTN_SAVE_IMG, ID_BTN_PIN_IMG, ID_BTN_OCR_LONG] {
        let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, id), st.final_image.is_some());
    }
}

unsafe extern "system" fn scroll_ctrl_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_CAPTURE_TICK => {
            SCROLL_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                let Some(st) = guard.as_mut() else {
                    return;
                };
                if !st.recording {
                    return;
                }
                if st.auto_scroll {
                    let center = PointPx::new(
                        (st.region_px.left + st.region_px.right) / 2,
                        (st.region_px.top + st.region_px.bottom) / 2,
                    );
                    send_wheel_scroll_at(center, -240);
                }
                if let Ok(frame) = capture_region_px(st.region_px) {
                    match st.stitcher.push_frame(frame) {
                        StitchFrameOutcome::Appended { total_height, .. } => {
                            st.no_change_streak = 0;
                            st.too_fast_alert = false;
                            update_status_label(
                                st,
                                &format!(
                                    "正在拼接（第 {} 帧）\n已拼接总高度：{total_height} px\n随时可点「停止并预览」",
                                    st.stitcher.frame_count
                                ),
                            );
                        }
                        StitchFrameOutcome::NoChange => {
                            if st.auto_scroll {
                                st.no_change_streak += 1;
                                if st.no_change_streak >= 4 {
                                    // 自动滚动连续无变化：触底或受提权窗口 UIPI 限制，自动停止滚动。
                                    st.auto_scroll = false;
                                    let btn = find_scroll_ctrl(&st.ctrls, ID_BTN_AUTO);
                                    let w = to_wide_null("开启自动滚动");
                                    let _ = SetWindowTextW(btn, PCWSTR(w.as_ptr()));
                                    update_status_label(
                                        st,
                                        &format!(
                                            "自动滚动已停（可能已触底或受权限保护）\n可手动继续滚屏或点「停止并预览」\n当前高度：{} px",
                                            st.stitcher.total_height()
                                        ),
                                    );
                                }
                            }
                        }
                        StitchFrameOutcome::ScrolledTooFast => {
                            st.too_fast_alert = true;
                            update_status_label(
                                st,
                                &format!(
                                    "⚠ 滚动过快无重叠，请稍微往回滚一点！\n当前有效高度：{} px",
                                    st.stitcher.total_height()
                                ),
                            );
                        }
                        StitchFrameOutcome::ReachedHeightLimit { total_height } => {
                            update_status_label(
                                st,
                                &format!("已达安全最大高度 {total_height} px，自动完成"),
                            );
                            finish_recording(hwnd, st);
                        }
                        StitchFrameOutcome::Initialized => {}
                    }
                }
            });
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as i32;
            SCROLL_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                let Some(st) = guard.as_mut() else {
                    return;
                };
                match cmd {
                    ID_BTN_AUTO => {
                        st.auto_scroll = !st.auto_scroll;
                        st.no_change_streak = 0;
                        let btn = find_scroll_ctrl(&st.ctrls, ID_BTN_AUTO);
                        let label = to_wide_null(if st.auto_scroll {
                            "暂停自动滚动"
                        } else {
                            "开启自动滚动"
                        });
                        let _ = SetWindowTextW(btn, PCWSTR(label.as_ptr()));
                    }
                    ID_BTN_FINISH => {
                        finish_recording(hwnd, st);
                    }
                    ID_BTN_COPY_IMG => {
                        if let Some(ref img) = st.final_image {
                            let _ = copy_image_to_clipboard(img);
                            st.result = ScrollSessionResult::CompletedCopied;
                            st.done = true;
                        }
                    }
                    ID_BTN_SAVE_IMG => {
                        if let Some(ref img) = st.final_image {
                            let def_dir = if st.cfg.last_save_dir.is_empty() {
                                None
                            } else {
                                Some(PathBuf::from(&st.cfg.last_save_dir))
                            };
                            if let Some(path) = show_save_image_dialog(
                                hwnd,
                                def_dir.as_deref(),
                                "LumiPin_Long.png",
                            ) {
                                if save_image_wic(img, &path).is_ok() {
                                    st.result = ScrollSessionResult::CompletedSaved(path);
                                    st.done = true;
                                }
                            }
                        }
                    }
                    ID_BTN_PIN_IMG => {
                        if let Some(img) = st.final_image.take() {
                            st.result = ScrollSessionResult::PinLongImage {
                                image: img,
                                pos: PointPx::new(st.region_px.left, st.region_px.top),
                            };
                            st.done = true;
                        }
                    }
                    ID_BTN_OCR_LONG => {
                        if let Some(ref img) = st.final_image {
                            let chunks = split_long_image_chunks(img, 2400, 140);
                            let mut pieces = Vec::new();
                            for part in &chunks {
                                let res = match st.cfg.ocr_engine {
                                    OcrEngineKind::WinRt => {
                                        WinRtOcrBackend.recognize(part, &st.cfg.source_lang)
                                    }
                                    kind => CustomVisionOcrBackend::new(
                                        kind,
                                        st.cfg.vision_ocr_api.clone(),
                                        Arc::new(WinHttpTransport),
                                    )
                                    .recognize(part, &st.cfg.source_lang),
                                };
                                if let Ok(doc) = res {
                                    pieces.push(doc.full_text());
                                }
                            }
                            let merged = merge_chunked_ocr_text(&pieces);
                            let _ = copy_text_to_clipboard(&merged);
                            let title = to_wide_null("长图分块 OCR 完成");
                            let msg = to_wide_null(&format!(
                                "已分 {} 块识别并去重合并（共 {} 字符），全文已复制到剪贴板！",
                                chunks.len(),
                                merged.chars().count()
                            ));
                            let _ = MessageBoxW(
                                hwnd,
                                PCWSTR(msg.as_ptr()),
                                PCWSTR(title.as_ptr()),
                                MB_OK | MB_ICONINFORMATION,
                            );
                        }
                    }
                    ID_BTN_CANCEL => {
                        st.result = ScrollSessionResult::Cancelled;
                        st.done = true;
                    }
                    _ => {}
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u32 == windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0 as u32 {
                SCROLL_STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.result = ScrollSessionResult::Cancelled;
                        st.done = true;
                    }
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            SCROLL_STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    st.result = ScrollSessionResult::Cancelled;
                    st.done = true;
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
