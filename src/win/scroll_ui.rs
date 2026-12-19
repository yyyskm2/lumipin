//! 滚动长截图交互窗口：高 DPI 原生控窗（WDA_EXCLUDEFROMCAPTURE 防录屏）、不劫持鼠标自动/手动滚屏与异步分块 OCR。

use crate::capture::capture_region_px;
use crate::capture::scroll::{
    long_image_chunks, merge_chunked_ocr_text, ScrollStitchConfig,
    ScrollStitcher, StitchFrameOutcome,
};
use crate::config::{AppConfig, OcrEngineKind};
use crate::coords::{clamp_floating_rect, PointPx, RectPx};
use crate::ocr::custom_vision::CustomVisionOcrBackend;
use crate::ocr::winrt_ocr::WinRtOcrBackend;
use crate::ocr::OcrBackend;
use crate::translate::http::CurrentTransport;
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, save_image_wic, show_save_image_dialog,
    BgraImage,
};
use crate::win::jobs::{Generation, OCR};
use crate::win::{enumerate_virtual_desktop, to_wide_null, WM_APP_OCR_READY};
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, HBRUSH, HFONT, HGDIOBJ, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, VK_ESCAPE, VK_SPACE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor, GetMessageW,
    KillTimer, LoadCursorW, MessageBoxW, PostMessageW, RegisterClassW, SendMessageW, SetTimer,
    SetWindowDisplayAffinity, SetWindowTextW, ShowWindow, TranslateMessage, WindowFromPoint,
    BS_PUSHBUTTON, GA_ROOT, HMENU, IDC_ARROW, MB_ICONINFORMATION, MB_OK, MSG, SW_SHOW, WM_MOUSEWHEEL,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_KEYDOWN,
    WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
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
    PinLongImage { image: Arc<BgraImage>, pos: PointPx },
}

enum ScrollPendingModal {
    SaveDialog,
    InfoBox { title: String, body: String },
}

struct ScrollSessionState {
    region_px: RectPx,
    stitcher: ScrollStitcher,
    auto_scroll: bool,
    recording: bool,
    no_change_streak: u32,
    ocr_busy: bool,
    final_image: Option<Arc<BgraImage>>,
    jobs: Generation,
    result: ScrollSessionResult,
    pending_modal: Option<ScrollPendingModal>,
    ocr_rx: Option<mpsc::Receiver<Vec<Option<String>>>>,
    retry: Vec<Option<String>>,
    done: bool,
    cfg: AppConfig,
    ctrls: Vec<(i32, HWND)>,
}

thread_local! {
    static SCROLL_STATE: RefCell<Option<ScrollSessionState>> = const { RefCell::new(None) };
}

/// 启动滚动长截图控制浮窗（自动 + 手动双模兼容，支持负坐标副屏夹紧、高 DPI 缩放与异步分块 OCR）。
pub fn run_scroll_capture_session(region_px: RectPx, cfg: &AppConfig) -> ScrollSessionResult {
    let mut stitcher = ScrollStitcher::new(ScrollStitchConfig {
        max_height_px: cfg.max_scroll_height_px.clamp(2_000, 30_000),
        ignore_right_scrollbar_px: 20,
    });
    if let Ok(first) = capture_region_px(region_px) {
        stitcher.push_frame(first);
    }

    let desktop = enumerate_virtual_desktop();
    let center = PointPx::new(
        (region_px.left + region_px.right) / 2,
        (region_px.top + region_px.bottom) / 2,
    );
    let mon_opt = desktop.monitor_at(center).copied();
    let dpi_scale = mon_opt.map_or(1.0, |m| m.scale_factor());
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;

    let panel_w = s(286);
    let panel_h = s(278);
    let mon_bounds = mon_opt
        .map(|m| m.work_area_px)
        .unwrap_or_else(|| RectPx::new(0, 0, 1920, 1080));
    // 优先放在选区右侧；若贴近右缘则安全夹紧在当前显示器（含负坐标副屏）工作区内。
    let preferred_x = region_px.right + s(12);
    let panel_rc = if preferred_x + panel_w <= mon_bounds.right {
        let top = region_px.top.clamp(
            mon_bounds.top + 8,
            (mon_bounds.bottom - panel_h - 8).max(mon_bounds.top),
        );
        RectPx::new(preferred_x, top, preferred_x + panel_w, top + panel_h)
    } else {
        clamp_floating_rect(region_px, panel_w, panel_h, s(10), mon_bounds)
    };

    let class_w = to_wide_null(SCROLL_CTRL_CLASS);
    let title_w = to_wide_null("LumiPin 滚动长截图");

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
            panel_rc.left,
            panel_rc.top,
            panel_w,
            panel_h,
            None,
            None,
            hinst,
            None,
        ) else {
            return ScrollSessionResult::Cancelled;
        };

        // 防止控制窗本身叠在选区上时被误录进长图。
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let font_name = to_wide_null("Microsoft YaHei UI");
        let hfont: HFONT = CreateFontW(
            -s(14),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            PCWSTR(font_name.as_ptr()),
        );

        let mut ctrls = Vec::new();
        let mut add =
            |cls: &str, txt: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: i32| {
                let cw = to_wide_null(cls);
                let tw = to_wide_null(txt);
                let ctrl = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(cw.as_ptr()),
                    PCWSTR(tw.as_ptr()),
                    WS_CHILD | WS_VISIBLE | style,
                    s(x),
                    s(y),
                    s(w),
                    s(h),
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
                "正在采集选区 ({}×{} px)\n手动滚轮或点「自动滚动」(Space停止)\n已拼接高度：{} px",
                region_px.width(),
                region_px.height(),
                stitcher.total_height()
            ),
            WINDOW_STYLE(0),
            14,
            12,
            244,
            62,
            ID_LBL_STATUS,
        );
        add(
            "BUTTON",
            "开启自动滚动",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14,
            82,
            118,
            30,
            ID_BTN_AUTO,
        );
        add(
            "BUTTON",
            "停止并预览",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            140,
            82,
            118,
            30,
            ID_BTN_FINISH,
        );

        let b_copy = add(
            "BUTTON",
            "复制长图",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14,
            124,
            118,
            30,
            ID_BTN_COPY_IMG,
        );
        let b_save = add(
            "BUTTON",
            "保存长图...",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            140,
            124,
            118,
            30,
            ID_BTN_SAVE_IMG,
        );
        let b_pin = add(
            "BUTTON",
            "转缩放贴图",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14,
            162,
            118,
            30,
            ID_BTN_PIN_IMG,
        );
        let b_ocr = add(
            "BUTTON",
            ocr_button(cfg),
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            140,
            162,
            118,
            30,
            ID_BTN_OCR_LONG,
        );
        add(
            "BUTTON",
            "取消 (Esc)",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            14,
            200,
            244,
            28,
            ID_BTN_CANCEL,
        );

        for b in [b_copy, b_save, b_pin, b_ocr] {
            let _ = EnableWindow(b, false);
        }

        SCROLL_STATE.with(|s_cell| {
            *s_cell.borrow_mut() = Some(ScrollSessionState {
                region_px,
                stitcher,
                auto_scroll: false,
                recording: true,
                no_change_streak: 0,
                ocr_busy: false,
                final_image: None,
                jobs: Generation::default(),
                result: ScrollSessionResult::Cancelled,
                pending_modal: None,
                ocr_rx: None,
                retry: Vec::new(),
                done: false,
                cfg: cfg.clone(),
                ctrls,
            });
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(hwnd, TIMER_CAPTURE_TICK, 220, None);

        let mut msg = MSG::default();
        loop {
            // 在外层消息循环无活跃 RefCell 借用时安全执行模态保存框/提示框，彻底杜绝 RefCell 重入 panic。
            let modal = SCROLL_STATE.with(|c| {
                c.borrow_mut()
                    .as_mut()
                    .and_then(|st| st.pending_modal.take())
            });
            if let Some(m) = modal {
                match m {
                    ScrollPendingModal::SaveDialog => {
                        let (img_opt, def_dir) = SCROLL_STATE.with(|c| {
                            let g = c.borrow();
                            let Some(st) = g.as_ref() else {
                                return (None, None);
                            };
                            let d = if st.cfg.last_save_dir.is_empty() {
                                None
                            } else {
                                Some(PathBuf::from(&st.cfg.last_save_dir))
                            };
                            (st.final_image.clone(), d)
                        });
                        if let Some(img) = img_opt {
                            if let Some(path) =
                                show_save_image_dialog(hwnd, def_dir.as_deref(), "LumiPin_Long.png")
                            {
                                match save_image_wic(&img, &path) {
                                    Ok(()) => {
                                        SCROLL_STATE.with(|c| {
                                            if let Some(st) = c.borrow_mut().as_mut() {
                                                st.result =
                                                    ScrollSessionResult::CompletedSaved(path);
                                                st.done = true;
                                            }
                                        });
                                    }
                                    Err(e) => {
                                        SCROLL_STATE.with(|c| {
                                            if let Some(st) = c.borrow_mut().as_mut() {
                                                update_status_label(st, &format!("保存失败：{e}"));
                                                st.pending_modal = Some(ScrollPendingModal::InfoBox {
                                                    title: "长图保存失败".into(),
                                                    body: format!("{e}\n已保留当前长图，请更换目录或重试。"),
                                                });
                                            }
                                        });
                                    }
                                }
                            }
                        }
                    }
                    ScrollPendingModal::InfoBox { title, body } => {
                        let tw = to_wide_null(&title);
                        let bw = to_wide_null(&body);
                        let _ = MessageBoxW(
                            hwnd,
                            PCWSTR(bw.as_ptr()),
                            PCWSTR(tw.as_ptr()),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                }
            }

            let done = SCROLL_STATE.with(|c| c.borrow().as_ref().is_none_or(|st| st.done));
            if done {
                break;
            }
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                if r.0 == 0 {
                    windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            // 全局拦截本控制窗内任意子控件的 Esc / Space，解决焦点在按钮上无法按键盘停止滚屏的问题。
            if msg.message == WM_KEYDOWN {
                let vk = msg.wParam.0 as u32;
                if vk == VK_ESCAPE.0 as u32 {
                    SCROLL_STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            st.result = ScrollSessionResult::Cancelled;
                            st.done = true;
                        }
                    });
                    continue;
                }
                if vk == VK_SPACE.0 as u32 {
                    SCROLL_STATE.with(|c| {
                        if let Some(st) = c.borrow_mut().as_mut() {
                            if st.recording {
                                finish_recording(hwnd, st);
                            }
                        }
                    });
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_CAPTURE_TICK);
        let res = SCROLL_STATE.with(|c| {
            c.borrow_mut()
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
    if !st.recording {
        return;
    }
    st.recording = false;
    st.auto_scroll = false;
    let _ = KillTimer(hwnd, TIMER_CAPTURE_TICK);
    st.final_image = st.stitcher.take_final().map(Arc::new);
    let total_h = st.final_image.as_ref().map_or(0, |i| i.height);
    let total_w = st.final_image.as_ref().map_or(0, |i| i.width);
    update_status_label(
        st,
        &format!(
            "拼接完成！总尺寸：{total_w} × {total_h} px\n请选择复制、保存、转贴图或分块提取文字"
        ),
    );
    let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, ID_BTN_AUTO), false);
    let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, ID_BTN_FINISH), false);
    for id in [
        ID_BTN_COPY_IMG,
        ID_BTN_SAVE_IMG,
        ID_BTN_PIN_IMG,
        ID_BTN_OCR_LONG,
    ] {
        let _ = EnableWindow(find_scroll_ctrl(&st.ctrls, id), st.final_image.is_some());
    }
}

fn wheel_params(pt: POINT) -> (WPARAM, LPARAM) {
    let xy = pt.x as u16 as u32 | ((pt.y as u16 as u32) << 16);
    (WPARAM((-120i16 as u16 as usize) << 16), LPARAM(xy as isize))
}

#[test]
fn wheel_coordinates_preserve_negative_monitor_offsets() {
    let (w, l) = wheel_params(POINT { x: -1234, y: -55 });
    assert_eq!((w.0 >> 16) as i16, -120);
    assert_eq!(w.0 as u16, 0);
    assert_eq!(l.0 as i16, -1234);
    assert_eq!((l.0 >> 16) as i16, -55);
}

unsafe fn send_non_hijacking_auto_scroll(ctrl_hwnd: HWND, region_px: RectPx) {
    // 直接投递给选区下的窗口，不移动系统光标，也不把滚轮发给控制窗或其子控件。
    let center = POINT {
        x: (region_px.left + region_px.right) / 2,
        y: (region_px.top + region_px.bottom) / 2,
    };
    let target = WindowFromPoint(center);
    if target.is_invalid() || GetAncestor(target, GA_ROOT) == ctrl_hwnd {
        return;
    }
    let (w, l) = wheel_params(center);
    let _ = PostMessageW(target, WM_MOUSEWHEEL, w, l);
}

unsafe fn pause_auto_scroll(st: &mut ScrollSessionState) {
    st.auto_scroll = false;
    let btn = find_scroll_ctrl(&st.ctrls, ID_BTN_AUTO);
    let label = to_wide_null("开启自动滚动");
    let _ = SetWindowTextW(btn, PCWSTR(label.as_ptr()));
}

fn ocr_button(cfg: &AppConfig) -> &'static str {
    if cfg.ocr_engine == OcrEngineKind::WinRt {
        "本机分块提取"
    } else {
        "自定义 OCR 提取"
    }
}
fn complete_ocr(
    n: usize,
    failed: usize,
    text: &str,
    copy: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    if failed != 0 {
        return Err(format!(
            "共 {n} 块，{failed} 块识别失败。剪贴板保持不变，请重试。"
        ));
    }
    if text.trim().is_empty() {
        return Err("未检测到文字".into());
    }
    copy(text)?;
    Ok(format!(
        "已合并 {n} 块并复制全文，共 {} 字",
        text.chars().count()
    ))
}
#[test]
fn incomplete_ocr_never_reports_success() {
    assert!(complete_ocr(3, 1, "partial", |_| panic!()).is_err());
    assert!(complete_ocr(2, 0, " ", |_| panic!()).is_err());
    assert!(complete_ocr(1, 0, "ok", |_| Err("busy".into())).is_err());
    assert!(complete_ocr(1, 0, "ok", |_| Ok(())).is_ok());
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
                let Ok(mut guard)=cell.try_borrow_mut() else{return};
                let Some(st) = guard.as_mut() else {
                    return;
                };
                if !st.recording {
                    return;
                }
                // 先抓帧并拼接上一轮滚动结果，再发下一轮滚轮脉冲，留足完整 220ms 渲染间隔防误判触底。
                if let Ok(frame) = capture_region_px(st.region_px) {
                    match st.stitcher.push_frame(frame) {
                        StitchFrameOutcome::Appended { total_height, .. } => {
                            st.no_change_streak = 0;
                            update_status_label(
                                st,
                                &format!(
                                    "正在拼接（第 {} 帧）\n已拼接总高度：{total_height} px\n按 Space 或点「停止并预览」完成",
                                    st.stitcher.frame_count
                                ),
                            );
                        }
                        StitchFrameOutcome::NoChange => {
                            if st.auto_scroll {
                                st.no_change_streak += 1;
                                if st.no_change_streak >= 4 {
                                    pause_auto_scroll(st);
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
                            if st.auto_scroll {
                                pause_auto_scroll(st);
                            }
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
                            return;
                        }
                        StitchFrameOutcome::Initialized => {}
                    }
                } else {
                    if st.auto_scroll {
                        pause_auto_scroll(st);
                    }
                    update_status_label(st, "抓取失败，已保留上次结果，请手动重试");
                    return;
                }
                if st.recording && st.auto_scroll {
                    send_non_hijacking_auto_scroll(hwnd, st.region_px);
                }
            });
            LRESULT(0)
        }
        WM_APP_OCR_READY => {
            SCROLL_STATE.with(|cell| {
                let Ok(mut guard) = cell.try_borrow_mut() else {
                    return;
                };
                let Some(st) = guard.as_mut() else {
                    return;
                };
                if st.done {
                    return;
                }
                st.ocr_busy = false;
                let btn = find_scroll_ctrl(&st.ctrls, ID_BTN_OCR_LONG);
                let w = to_wide_null(ocr_button(&st.cfg));
                let _ = SetWindowTextW(btn, PCWSTR(w.as_ptr()));
                let _ = EnableWindow(btn, true);
                if let Some(rx) = st.ocr_rx.take() {
                    if let Ok(parts) = rx.try_recv() {
                        let n = parts.len();
                        let failed = parts.iter().filter(|p| p.is_none()).count();
                        let merged = if failed == 0 {
                            st.retry.clear();
                            merge_chunked_ocr_text(&parts.into_iter().flatten().collect::<Vec<_>>())
                        } else {
                            st.retry = parts;
                            let _ =
                                SetWindowTextW(btn, PCWSTR(to_wide_null("重试失败分块").as_ptr()));
                            String::new()
                        };
                        let result =
                            complete_ocr(n, failed, &merged, |s| copy_text_to_clipboard(hwnd, s));
                        st.pending_modal = Some(ScrollPendingModal::InfoBox {
                            title: if result.is_ok() {
                                "长图识别完成"
                            } else {
                                "未复制长图文字"
                            }
                            .into(),
                            body: result.unwrap_or_else(|e| e),
                        });
                    }
                }
            });
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as i32;
            SCROLL_STATE.with(|cell| {
                let Ok(mut guard) = cell.try_borrow_mut() else {
                    return;
                };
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
                        if st.auto_scroll {
                            // 首次点击立刻发出一次滚动脉冲。
                            send_non_hijacking_auto_scroll(hwnd, st.region_px);
                        }
                    }
                    ID_BTN_FINISH => {
                        finish_recording(hwnd, st);
                    }
                    ID_BTN_COPY_IMG => {
                        if let Some(ref img) = st.final_image {
                            if let Err(e) = copy_image_to_clipboard(hwnd, img) {
                                update_status_label(st, &e);
                                return;
                            }
                            st.result = ScrollSessionResult::CompletedCopied;
                            st.done = true;
                        }
                    }
                    ID_BTN_SAVE_IMG => {
                        if st.final_image.is_some() {
                            st.pending_modal = Some(ScrollPendingModal::SaveDialog);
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
                        if st.ocr_busy {
                            return;
                        }
                        if let Some(img) = st.final_image.clone() {
                            st.ocr_busy = true;
                            let btn = find_scroll_ctrl(&st.ctrls, ID_BTN_OCR_LONG);
                            let w = to_wide_null("识别中...");
                            let _ = SetWindowTextW(btn, PCWSTR(w.as_ptr()));
                            let _ = EnableWindow(btn, false);
                            let cfg = st.cfg.clone();
                            let (tx, rx) = mpsc::channel();
                            st.ocr_rx = Some(rx);
                            let notify = hwnd.0 as isize;
                            // 后台线程执行分块 OCR（避开 UI 线程 STA 阻塞与网络卡顿）。
                            let ticket = st.jobs.next();
                            let prior = st.retry.clone();
                            if let Err(e) = OCR.latest(&ticket.clone(), move || {
                                let chunks = long_image_chunks(&img, 2400, 140);
                                let mut pieces = Vec::new();
                                for (index, part) in chunks.enumerate() {
                                    if !ticket.valid() {
                                        return;
                                    }
                                    if let Some(Some(s)) = prior.get(index) {
                                        pieces.push(Some(s.clone()));
                                        continue;
                                    }
                                    let Ok(part) = part else {
                                        pieces.push(None);
                                        continue;
                                    };
                                    let res = match cfg.ocr_engine {
                                        OcrEngineKind::WinRt => {
                                            WinRtOcrBackend.recognize(&part, &cfg.source_lang)
                                        }
                                        kind => CustomVisionOcrBackend::new(
                                            kind,
                                            cfg.vision_ocr_api.clone(),
                                            Arc::new(CurrentTransport(ticket.clone())),
                                        )
                                        .recognize(&part, &cfg.source_lang),
                                    };
                                    pieces.push(res.ok().map(|doc| doc.full_text()));
                                }
                                if !ticket.valid() {
                                    return;
                                }
                                let _ = tx.send(pieces);
                                let _ = PostMessageW(
                                    HWND(notify as *mut c_void),
                                    WM_APP_OCR_READY,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }) {
                                st.ocr_busy = false;
                                st.ocr_rx = None;
                                let _ = EnableWindow(btn, true);
                                let _ = SetWindowTextW(
                                    btn,
                                    PCWSTR(to_wide_null(ocr_button(&st.cfg)).as_ptr()),
                                );
                                update_status_label(st, &e);
                            }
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
        WM_CLOSE => {
            SCROLL_STATE.with(|cell| {
                let Ok(mut guard) = cell.try_borrow_mut() else {
                    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                    return;
                };
                if let Some(st) = guard.as_mut() {
                    st.result = ScrollSessionResult::Cancelled;
                    st.done = true;
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
