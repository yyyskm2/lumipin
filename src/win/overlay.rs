//! 多屏 Per-Monitor V2 DPI 截屏覆盖层、11×11 放大镜取色、Lumina 通透浅色磨砂悬浮工具条、
//! 二级属性条、9 类非破坏性矢量标注 + 事后二次编辑、IMM32 中文文字输入、OCR/二维码层与原位覆盖翻译 UI。

use crate::annotate::render::{bake_document_to_bgra, draw_annotations_d2d};
use crate::annotate::{
    AnnotationDoc, AnnotationKind, AnnotationStyle, AnnotationTool, EditHandle, MosaicMode,
    PRESET_COLORS,
};
use crate::capture::detect::{UiaProbeWorker, WindowRect};
use crate::capture::session::{CaptureAction, CapturePhase, CaptureSession};
use crate::capture::{format_color, DesktopSnapshot};
use crate::config::{AppConfig, OcrEngineKind};
use crate::coords::{clamp_floating_rect, MonitorInfo, PointPx, RectDip, RectPx};
use crate::ocr::custom_vision::CustomVisionOcrBackend;
use crate::ocr::qrcode::{detect_qr_codes, QrDetection};
use crate::ocr::winrt_ocr::WinRtOcrBackend;
use crate::ocr::{OcrBackend, OcrDocument};
use crate::translate::http::WinHttpTransport;
use crate::translate::overlay_layout::{
    draw_translation_overlay_d2d, layout_translation_overlay, OverlayBlockLayout,
};
use crate::translate::{
    lang_display_label, TranslateDispatcher, SOURCE_LANGUAGES, TARGET_LANGUAGES,
};
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, save_image_wic, show_save_image_dialog,
    BgraImage,
};
use crate::win::gpu::{rgba, SharedGpu, WindowRenderSurface};
use crate::win::text_input::{MultilineTextInput, TextEditAction};
use crate::win::{to_wide_null, WM_APP_OCR_READY, WM_APP_TRANSLATE_READY, WM_APP_UIA_HIT};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use windows::core::PCWSTR;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
    ImmSetCompositionWindow, CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM,
    GCS_COMPSTR, GCS_RESULTSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_ESCAPE,
    VK_LEFT, VK_OEM_COMMA, VK_OEM_PERIOD, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadCursorW, PostMessageW, RegisterClassW,
    SetForegroundWindow, ShowWindow, TrackPopupMenuEx, TranslateMessage, CS_DBLCLKS, CS_HREDRAW,
    CS_VREDRAW, IDC_CROSS, MF_CHECKED, MF_STRING, MSG, SW_SHOW, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_PAINT, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const OVERLAY_WINDOW_CLASS: &str = "LumiPin_CaptureOverlayClass";

/// 截屏会话结束后的语义产出。
pub enum OverlayOutcome {
    Cancelled,
    CopiedImage {
        last_selection: RectPx,
    },
    SavedImage {
        last_selection: RectPx,
        saved_dir: Option<PathBuf>,
    },
    PinSelection {
        last_selection: RectPx,
        image: BgraImage,
        screen_pos_px: PointPx,
        annotations: AnnotationDoc,
        layouts: Vec<OverlayBlockLayout>,
        show_translated: bool,
        ocr_doc: Option<OcrDocument>,
    },
    StartScrollCapture {
        region_px: RectPx,
    },
}

/// 悬浮工具条按钮动作标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarBtn {
    Tool(AnnotationTool),
    ScrollCapture,
    ExtractOcr,
    TranslateInPlace,
    Undo,
    Redo,
    Pin,
    Save,
    Cancel,
    ConfirmCopy,
    // 二级属性栏按钮
    ColorPreset(usize),
    StrokeLevel(u8),
    ToggleFillOrBlur,
    // 翻译/OCR 控制条按钮
    PickSourceLang,
    PickTargetLang,
    ToggleOrigTrans,
    CopyAllText,
    CopyQr(usize),
    OpenQrUrl(usize),
}

enum OverlayAsyncMsg {
    OcrQrReady {
        request_id: u64,
        ocr: Result<OcrDocument, String>,
        qrs: Vec<QrDetection>,
    },
    TranslateReady {
        request_id: u64,
        ocr: OcrDocument,
        layouts: Vec<OverlayBlockLayout>,
        provider: String,
    },
    TranslateFailed {
        request_id: u64,
        error: String,
    },
}

struct MonitorOverlayWindow {
    hwnd: HWND,
    monitor: MonitorInfo,
    surface: WindowRenderSurface,
    bg_bitmap: ID2D1Bitmap1,
    hit_buttons: Vec<(RectDip, ToolbarBtn)>,
}

struct ActiveTextEdit {
    editing_existing_id: Option<u64>,
    pos_local_px: (f32, f32),
    input: MultilineTextInput,
}

enum PendingOverlayModal {
    Save,
    PickSourceLang(HWND),
    PickTargetLang(HWND),
}

struct OverlayRuntime<'a> {
    gpu: &'a SharedGpu,
    cfg: &'a AppConfig,
    snapshot: DesktopSnapshot,
    session: CaptureSession,
    windows: Vec<MonitorOverlayWindow>,
    primary_hwnd: HWND,
    uia_worker: UiaProbeWorker,
    uia_version: u64,

    // 标注与二次编辑状态
    annotations: AnnotationDoc,
    active_tool: Option<AnnotationTool>,
    active_style: AnnotationStyle,
    dragging_new_anno: bool,
    anno_start_local: (f32, f32),
    anno_curr_local: (f32, f32),
    anno_points: Vec<(f32, f32)>,
    dragging_existing_id: Option<u64>,
    dragging_handle: Option<EditHandle>,
    drag_prev_local: (f32, f32),
    edit_snapshot_taken: bool,
    text_edit: Option<ActiveTextEdit>,
    cached_mosaiced_sel: Option<(RectPx, BgraImage)>,

    // OCR、二维码与原位翻译状态
    source_lang: String,
    target_lang: String,
    ocr_mode_active: bool,
    ocr_doc: Option<OcrDocument>,
    qr_codes: Vec<QrDetection>,
    selected_ocr_indices: Vec<usize>,
    translate_mode_active: bool,
    show_translated: bool,
    overlay_layouts: Vec<OverlayBlockLayout>,
    selected_trans_indices: Vec<usize>,
    latest_async_id: Arc<AtomicU64>,
    async_tx: mpsc::Sender<OverlayAsyncMsg>,
    async_rx: mpsc::Receiver<OverlayAsyncMsg>,
    status_toast: Option<String>,
    pending_modal: Option<PendingOverlayModal>,

    done: bool,
    outcome: OverlayOutcome,
}

thread_local! {
    static OVERLAY_PTR: RefCell<*mut c_void> = const { RefCell::new(std::ptr::null_mut()) };
    static OVERLAY_IN_MODAL: Cell<bool> = const { Cell::new(false) };
}

/// 启动多屏 Per-Monitor V2 DPI 截屏交互会话并阻塞至用户完成复制/保存/贴图/长截图或取消。
pub fn run_capture_overlay(
    gpu: &SharedGpu,
    cfg: &AppConfig,
    snapshot: DesktopSnapshot,
    window_rects: Vec<WindowRect>,
    recent_selections: Vec<RectPx>,
) -> Result<OverlayOutcome, String> {
    if snapshot.desktop.monitors.is_empty() {
        return Err("没有可用显示器".to_string());
    }
    let class_w = to_wide_null(OVERLAY_WINDOW_CLASS);
    let hinst: HINSTANCE = unsafe {
        GetModuleHandleW(None)
            .map_err(|e| format!("GetModuleHandleW 失败: {e}"))?
            .into()
    };
    unsafe {
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }

    let mut windows_vec = Vec::with_capacity(snapshot.desktop.monitors.len());
    for mon in &snapshot.desktop.monitors {
        let b = mon.bounds_px;
        let title_w = to_wide_null("LumiPin Overlay");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                b.left,
                b.top,
                b.width(),
                b.height(),
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("创建遮罩窗口失败: {e}"))?
        };
        let surface = gpu.create_surface(hwnd, b.width() as u32, b.height() as u32, mon.dpi as f32)?;
        let cropped = snapshot.crop_virtual_rect(b)?;
        let bg_bitmap =
            SharedGpu::create_bitmap_bgra(&surface.dc, cropped.width, cropped.height, &cropped.pixels)?;
        windows_vec.push(MonitorOverlayWindow {
            hwnd,
            monitor: *mon,
            surface,
            bg_bitmap,
            hit_buttons: Vec::new(),
        });
    }

    let mut cur = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cur);
    }
    let cur_pt = PointPx::new(cur.x, cur.y);
    let primary_hwnd = windows_vec
        .iter()
        .find(|w| w.monitor.bounds_px.contains(cur_pt))
        .or_else(|| windows_vec.first())
        .map(|w| w.hwnd)
        .unwrap_or_default();

    let mut session = CaptureSession::new(snapshot.desktop.clone(), window_rects);
    session.recent_selections = recent_selections;
    session.on_mouse_move(cur_pt);

    let uia_worker = UiaProbeWorker::spawn(primary_hwnd.0 as isize, snapshot.desktop.bounds_px);
    uia_worker.request_probe(1, cur_pt);

    let (async_tx, async_rx) = mpsc::channel();
    let mut style = AnnotationStyle::default();
    style.stroke_width = match cfg.default_stroke_level {
        0 => 2.0,
        2 => 6.5,
        _ => 3.5,
    };
    style.mosaic_block = cfg.default_mosaic_block.clamp(4, 32);

    let mut rt = OverlayRuntime {
        gpu,
        cfg,
        snapshot,
        session,
        windows: windows_vec,
        primary_hwnd,
        uia_worker,
        uia_version: 1,
        annotations: AnnotationDoc::new(),
        active_tool: None,
        active_style: style,
        dragging_new_anno: false,
        anno_start_local: (0.0, 0.0),
        anno_curr_local: (0.0, 0.0),
        anno_points: Vec::new(),
        dragging_existing_id: None,
        dragging_handle: None,
        drag_prev_local: (0.0, 0.0),
        edit_snapshot_taken: false,
        text_edit: None,
        cached_mosaiced_sel: None,
        source_lang: cfg.source_lang.clone(),
        target_lang: cfg.target_lang.clone(),
        ocr_mode_active: false,
        ocr_doc: None,
        qr_codes: Vec::new(),
        selected_ocr_indices: Vec::new(),
        translate_mode_active: false,
        show_translated: false,
        overlay_layouts: Vec::new(),
        selected_trans_indices: Vec::new(),
        latest_async_id: Arc::new(AtomicU64::new(0)),
        async_tx,
        async_rx,
        status_toast: None,
        pending_modal: None,
        done: false,
        outcome: OverlayOutcome::Cancelled,
    };

    OVERLAY_PTR.with(|p| *p.borrow_mut() = (&mut rt as *mut OverlayRuntime<'_>) as *mut c_void);

    rt.repaint_all();
    unsafe {
        for w in &rt.windows {
            let _ = ShowWindow(w.hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(rt.primary_hwnd);

        let mut msg = MSG::default();
        while !rt.done {
            // 在外层循环无 WndProc 活跃借用时安全执行模态保存/语种菜单，彻底避免嵌套 &mut 别名 UB。
            if let Some(modal) = rt.pending_modal.take() {
                OVERLAY_IN_MODAL.with(|f| f.set(true));
                match modal {
                    PendingOverlayModal::Save => rt.finish_save_modal(),
                    PendingOverlayModal::PickSourceLang(h) => {
                        if let Some(code) = show_lang_popup(h, SOURCE_LANGUAGES, &rt.source_lang) {
                            rt.source_lang = code;
                            if rt.translate_mode_active {
                                rt.trigger_in_place_translate();
                            } else if rt.ocr_mode_active {
                                rt.trigger_ocr_and_qr();
                            }
                        }
                    }
                    PendingOverlayModal::PickTargetLang(h) => {
                        if let Some(code) = show_lang_popup(h, TARGET_LANGUAGES, &rt.target_lang) {
                            rt.target_lang = code;
                            rt.trigger_in_place_translate();
                        }
                    }
                }
                OVERLAY_IN_MODAL.with(|f| f.set(false));
                if rt.done {
                    break;
                }
            }
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    OVERLAY_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
    for w in &rt.windows {
        unsafe {
            let _ = DestroyWindow(w.hwnd);
        }
    }
    drop(rt.windows);
    drop(rt.uia_worker);
    gpu.trim_memory();

    Ok(rt.outcome)
}

impl<'a> OverlayRuntime<'a> {
    fn refresh_mosaic_cache_if_needed(&mut self) {
        let sel_opt = self.session.selection_px;
        let has_mosaic = self.annotations.items.iter().any(|it| {
            matches!(
                it.kind,
                AnnotationKind::MosaicRect { .. } | AnnotationKind::MosaicBrush { .. }
            )
        });
        if has_mosaic {
            if let Some(sel) = sel_opt {
                if self.cached_mosaiced_sel.as_ref().is_none_or(|(r, _)| *r != sel) {
                    if let Ok(cropped) = self.snapshot.crop_virtual_rect(sel) {
                        let m = self.annotations.apply_mosaics_to_image(&cropped);
                        self.cached_mosaiced_sel = Some((sel, m));
                    }
                }
            }
        } else {
            self.cached_mosaiced_sel = None;
        }
    }

    fn toolbar_host_bounds(&self) -> Option<RectPx> {
        let focus_mon = self
            .session
            .selection_px
            .map(|s| PointPx::new((s.left + s.right) / 2, (s.top + s.bottom) / 2))
            .unwrap_or(self.session.cursor_px);
        // 使用 monitor_at 唯一确定工具条宿主屏，即使异形多屏跨屏选区中心落入空洞也不会丢失工具条。
        self.snapshot
            .desktop
            .monitor_at(focus_mon)
            .map(|m| m.bounds_px)
    }

    fn repaint_one(&mut self, target_hwnd: HWND) {
        self.refresh_mosaic_cache_if_needed();
        let host_bounds = self.toolbar_host_bounds();
        let preview = self
            .dragging_new_anno
            .then(|| {
                build_preview_item(
                    self.active_tool,
                    self.active_style,
                    self.anno_start_local,
                    self.anno_curr_local,
                    &self.anno_points,
                    is_key_down(VK_SHIFT.0),
                )
            })
            .flatten();
        if let Some(win) = self.windows.iter_mut().find(|w| w.hwnd == target_hwnd) {
            win.hit_buttons.clear();
            let is_host = host_bounds.is_some_and(|b| b == win.monitor.bounds_px);
            render_single_monitor_overlay(
                win,
                self.gpu,
                &self.snapshot,
                &self.session,
                &self.annotations,
                self.active_tool,
                self.active_style,
                preview.as_ref(),
                self.text_edit.as_ref(),
                self.cached_mosaiced_sel.as_ref(),
                self.ocr_mode_active,
                self.ocr_doc.as_ref(),
                &self.qr_codes,
                &self.selected_ocr_indices,
                self.translate_mode_active,
                self.show_translated,
                &self.overlay_layouts,
                &self.selected_trans_indices,
                &self.source_lang,
                &self.target_lang,
                self.status_toast.as_deref(),
                is_host,
            );
        }
    }

    fn repaint_all(&mut self) {
        self.refresh_mosaic_cache_if_needed();
        let host_bounds = self.toolbar_host_bounds();
        let preview = self
            .dragging_new_anno
            .then(|| {
                build_preview_item(
                    self.active_tool,
                    self.active_style,
                    self.anno_start_local,
                    self.anno_curr_local,
                    &self.anno_points,
                    is_key_down(VK_SHIFT.0),
                )
            })
            .flatten();

        for win in &mut self.windows {
            win.hit_buttons.clear();
            let is_host = host_bounds.is_some_and(|b| b == win.monitor.bounds_px);
            render_single_monitor_overlay(
                win,
                self.gpu,
                &self.snapshot,
                &self.session,
                &self.annotations,
                self.active_tool,
                self.active_style,
                preview.as_ref(),
                self.text_edit.as_ref(),
                self.cached_mosaiced_sel.as_ref(),
                self.ocr_mode_active,
                self.ocr_doc.as_ref(),
                &self.qr_codes,
                &self.selected_ocr_indices,
                self.translate_mode_active,
                self.show_translated,
                &self.overlay_layouts,
                &self.selected_trans_indices,
                &self.source_lang,
                &self.target_lang,
                self.status_toast.as_deref(),
                is_host,
            );
        }
    }

    fn invalidate_mosaic_cache(&mut self) {
        self.cached_mosaiced_sel = None;
    }

    fn selection_base_image(&self) -> Result<(RectPx, BgraImage), String> {
        let sel = self
            .session
            .selection_px
            .ok_or_else(|| "请先框选区域".to_string())?;
        let img = self.snapshot.crop_virtual_rect(sel)?;
        Ok((sel, img))
    }

    fn bake_final_selection_image(&self) -> Result<(RectPx, BgraImage), String> {
        let (sel, base) = self.selection_base_image()?;
        let show_trans = self.show_translated && !self.overlay_layouts.is_empty();
        let baked = bake_document_to_bgra(self.gpu, &base, &self.annotations, |dc| {
            if show_trans {
                draw_translation_overlay_d2d(
                    dc,
                    &self.gpu.dwrite_factory,
                    &self.overlay_layouts,
                    &[],
                );
            }
        })?;
        Ok((sel, baked))
    }

    fn commit_active_text_edit(&mut self) {
        let Some(edit) = self.text_edit.take() else {
            return;
        };
        let txt = edit.input.text.trim().to_string();
        if let Some(existing_id) = edit.editing_existing_id {
            self.annotations.update_text_item(existing_id, txt);
        } else if !txt.is_empty() {
            self.annotations.push_item(
                self.active_style,
                AnnotationKind::Text {
                    x: edit.pos_local_px.0,
                    y: edit.pos_local_px.1,
                    text: txt,
                    with_backdrop: false,
                },
            );
        }
        self.session.has_annotations = !self.annotations.is_empty();
    }

    fn trigger_ocr_and_qr(&mut self) {
        let Ok((_, img)) = self.selection_base_image() else {
            return;
        };
        self.commit_active_text_edit();
        self.active_tool = None;
        self.ocr_mode_active = true;
        self.translate_mode_active = false;
        self.show_translated = false;
        self.selected_ocr_indices.clear();
        self.status_toast = Some("正在识别文字与二维码...".to_string());
        self.repaint_all();

        let rid = self.latest_async_id.fetch_add(1, Ordering::SeqCst) + 1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.cfg.clone();
        let src_lang = self.source_lang.clone();

        thread::spawn(move || {
            let qrs = detect_qr_codes(&img);
            let ocr = run_configured_ocr(&img, &src_lang, &cfg);
            let _ = tx.send(OverlayAsyncMsg::OcrQrReady {
                request_id: rid,
                ocr,
                qrs,
            });
            unsafe {
                let _ = PostMessageW(
                    HWND(notify as *mut c_void),
                    WM_APP_OCR_READY,
                    WPARAM(rid as usize),
                    LPARAM(0),
                );
            }
        });
    }

    fn trigger_in_place_translate(&mut self) {
        let Ok((_, img)) = self.selection_base_image() else {
            return;
        };
        self.commit_active_text_edit();
        self.active_tool = None;
        self.translate_mode_active = true;
        self.ocr_mode_active = false;
        self.selected_trans_indices.clear();
        self.status_toast = Some(format!(
            "正在原位翻译 ({} → {})...",
            lang_display_label(&self.source_lang),
            lang_display_label(&self.target_lang)
        ));
        self.repaint_all();

        let rid = self.latest_async_id.fetch_add(1, Ordering::SeqCst) + 1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.cfg.clone();
        let src_lang = self.source_lang.clone();
        let dst_lang = self.target_lang.clone();

        thread::spawn(move || {
            match run_configured_ocr(&img, &src_lang, &cfg) {
                Ok(ocr_doc) if !ocr_doc.blocks.is_empty() => {
                    let texts: Vec<String> =
                        ocr_doc.blocks.iter().map(|b| b.text.clone()).collect();
                    let mut disp = TranslateDispatcher::new_shared(Arc::new(WinHttpTransport));
                    let tr_id = disp.next_request_id();
                    match disp.translate_blocks(tr_id, &texts, &src_lang, &dst_lang, &cfg) {
                        Ok(out) => {
                            let layouts =
                                layout_translation_overlay(&img, &ocr_doc.blocks, &out.translations);
                            let _ = tx.send(OverlayAsyncMsg::TranslateReady {
                                request_id: rid,
                                ocr: ocr_doc,
                                layouts,
                                provider: out.provider,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                                request_id: rid,
                                error: e,
                            });
                        }
                    }
                }
                Ok(_) => {
                    let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                        request_id: rid,
                        error: "选区内未识别到可翻译文字".to_string(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                        request_id: rid,
                        error: e,
                    });
                }
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(notify as *mut c_void),
                    WM_APP_TRANSLATE_READY,
                    WPARAM(rid as usize),
                    LPARAM(0),
                );
            }
        });
    }

    fn drain_async_messages(&mut self) {
        let latest = self.latest_async_id.load(Ordering::SeqCst);
        let mut dirty = false;
        while let Ok(msg) = self.async_rx.try_recv() {
            match msg {
                OverlayAsyncMsg::OcrQrReady {
                    request_id,
                    ocr,
                    qrs,
                } => {
                    if request_id != latest {
                        continue;
                    }
                    self.qr_codes = qrs;
                    match ocr {
                        Ok(doc) => {
                            let n = doc.blocks.len();
                            let qr_n = self.qr_codes.len();
                            self.ocr_doc = Some(doc);
                            self.status_toast = Some(if qr_n > 0 {
                                format!("识别到 {n} 段文字与 {qr_n} 个二维码（点击文字块可复制）")
                            } else if n > 0 {
                                format!("识别到 {n} 段文字（点击文字块复制或点「复制全文」）")
                            } else {
                                "未检测到文字或二维码".to_string()
                            });
                        }
                        Err(e) => {
                            self.status_toast = Some(e);
                        }
                    }
                    dirty = true;
                }
                OverlayAsyncMsg::TranslateReady {
                    request_id,
                    ocr,
                    layouts,
                    provider,
                } => {
                    if request_id != latest {
                        continue;
                    }
                    self.ocr_doc = Some(ocr);
                    self.overlay_layouts = layouts;
                    self.show_translated = true;
                    self.status_toast =
                        Some(format!("原位翻译完成 [{provider}]（按 Tab 对比原图）"));
                    dirty = true;
                }
                OverlayAsyncMsg::TranslateFailed { request_id, error } => {
                    if request_id != latest {
                        continue;
                    }
                    self.status_toast = Some(format!("翻译失败：{error}"));
                    dirty = true;
                }
            }
        }
        if dirty {
            self.repaint_all();
        }
    }

    fn finish_copy(&mut self) {
        self.commit_active_text_edit();
        if let Ok((sel, baked)) = self.bake_final_selection_image() {
            let _ = copy_image_to_clipboard(&baked);
            self.outcome = OverlayOutcome::CopiedImage {
                last_selection: sel,
            };
            self.done = true;
        }
    }

    fn finish_save_modal(&mut self) {
        self.commit_active_text_edit();
        if let Ok((sel, baked)) = self.bake_final_selection_image() {
            let def_dir = if self.cfg.last_save_dir.is_empty() {
                None
            } else {
                Some(PathBuf::from(&self.cfg.last_save_dir))
            };
            if let Some(path) =
                show_save_image_dialog(self.primary_hwnd, def_dir.as_deref(), "LumiPin.png")
            {
                if save_image_wic(&baked, &path).is_ok() {
                    let saved_dir = path.parent().map(|p| p.to_path_buf());
                    self.outcome = OverlayOutcome::SavedImage {
                        last_selection: sel,
                        saved_dir,
                    };
                    self.done = true;
                }
            }
        }
    }

    fn request_save(&mut self) {
        self.pending_modal = Some(PendingOverlayModal::Save);
    }

    fn finish_pin(&mut self) {
        self.commit_active_text_edit();
        if let Ok((sel, base)) = self.selection_base_image() {
            self.outcome = OverlayOutcome::PinSelection {
                last_selection: sel,
                image: base,
                screen_pos_px: PointPx::new(sel.left, sel.top),
                annotations: self.annotations.clone(),
                layouts: self.overlay_layouts.clone(),
                show_translated: self.show_translated && !self.overlay_layouts.is_empty(),
                ocr_doc: self.ocr_doc.clone(),
            };
            self.done = true;
        }
    }

    fn handle_toolbar_button(&mut self, btn: ToolbarBtn, hwnd: HWND) {
        match btn {
            ToolbarBtn::Tool(tool) => {
                self.commit_active_text_edit();
                self.ocr_mode_active = false;
                if self.active_tool == Some(tool) {
                    self.active_tool = None;
                } else {
                    self.active_tool = Some(tool);
                }
                self.repaint_all();
            }
            ToolbarBtn::ScrollCapture => {
                if let Some(sel) = self.session.selection_px {
                    self.outcome = OverlayOutcome::StartScrollCapture { region_px: sel };
                    self.done = true;
                }
            }
            ToolbarBtn::ExtractOcr => self.trigger_ocr_and_qr(),
            ToolbarBtn::TranslateInPlace => self.trigger_in_place_translate(),
            ToolbarBtn::Undo => {
                if self.annotations.undo() {
                    self.session.has_annotations = !self.annotations.is_empty();
                    self.invalidate_mosaic_cache();
                    self.repaint_all();
                }
            }
            ToolbarBtn::Redo => {
                if self.annotations.redo() {
                    self.session.has_annotations = !self.annotations.is_empty();
                    self.invalidate_mosaic_cache();
                    self.repaint_all();
                }
            }
            ToolbarBtn::Pin => self.finish_pin(),
            ToolbarBtn::Save => self.request_save(),
            ToolbarBtn::Cancel => {
                self.outcome = OverlayOutcome::Cancelled;
                self.done = true;
            }
            ToolbarBtn::ConfirmCopy => self.finish_copy(),
            ToolbarBtn::ColorPreset(idx) => {
                if let Some(&(r, g, b)) = PRESET_COLORS.get(idx) {
                    self.active_style.r = r;
                    self.active_style.g = g;
                    self.active_style.b = b;
                    if self.annotations.selected_id.is_some() {
                        self.annotations.update_selected_style(self.active_style);
                    }
                    self.repaint_all();
                }
            }
            ToolbarBtn::StrokeLevel(lv) => {
                self.active_style.stroke_width = match lv {
                    0 => 2.0,
                    2 => 6.5,
                    _ => 3.5,
                };
                self.active_style.font_size = match lv {
                    0 => 15.0,
                    2 => 28.0,
                    _ => 20.0,
                };
                self.active_style.mosaic_block = match lv {
                    0 => 6,
                    2 => 16,
                    _ => 10,
                };
                if self.annotations.selected_id.is_some() {
                    self.annotations.update_selected_style(self.active_style);
                    self.invalidate_mosaic_cache();
                }
                self.repaint_all();
            }
            ToolbarBtn::ToggleFillOrBlur => {
                if self.active_tool == Some(AnnotationTool::Mosaic) {
                    self.active_style.mosaic_mode = match self.active_style.mosaic_mode {
                        MosaicMode::Pixelate => MosaicMode::Blur,
                        MosaicMode::Blur => MosaicMode::Pixelate,
                    };
                } else {
                    self.active_style.filled = !self.active_style.filled;
                }
                if self.annotations.selected_id.is_some() {
                    self.annotations.update_selected_style(self.active_style);
                    self.invalidate_mosaic_cache();
                }
                self.repaint_all();
            }
            ToolbarBtn::PickSourceLang => {
                self.pending_modal = Some(PendingOverlayModal::PickSourceLang(hwnd));
            }
            ToolbarBtn::PickTargetLang => {
                self.pending_modal = Some(PendingOverlayModal::PickTargetLang(hwnd));
            }
            ToolbarBtn::ToggleOrigTrans => {
                if !self.overlay_layouts.is_empty() {
                    self.show_translated = !self.show_translated;
                    self.repaint_all();
                }
            }
            ToolbarBtn::CopyAllText => {
                let text = if self.translate_mode_active && self.show_translated {
                    self.overlay_layouts
                        .iter()
                        .map(|l| l.translated_text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                } else if let Some(ref doc) = self.ocr_doc {
                    doc.full_text()
                } else {
                    String::new()
                };
                if !text.is_empty() {
                    let _ = copy_text_to_clipboard(&text);
                    self.status_toast = Some("已复制全部文本到剪贴板".to_string());
                    self.repaint_all();
                }
            }
            ToolbarBtn::CopyQr(i) => {
                if let Some(qr) = self.qr_codes.get(i) {
                    let _ = copy_text_to_clipboard(&qr.content);
                    self.status_toast = Some("已复制二维码内容".to_string());
                    self.repaint_all();
                }
            }
            ToolbarBtn::OpenQrUrl(i) => {
                if let Some(qr) = self.qr_codes.get(i) {
                    let op = to_wide_null("open");
                    let url = to_wide_null(&qr.content);
                    unsafe {
                        ShellExecuteW(
                            hwnd,
                            PCWSTR(op.as_ptr()),
                            PCWSTR(url.as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOW,
                        );
                    }
                }
            }
        }
    }
}

fn run_configured_ocr(
    img: &BgraImage,
    source_lang: &str,
    cfg: &AppConfig,
) -> Result<OcrDocument, String> {
    match cfg.ocr_engine {
        OcrEngineKind::WinRt => WinRtOcrBackend.recognize(img, source_lang),
        kind => CustomVisionOcrBackend::new(
            kind,
            cfg.vision_ocr_api.clone(),
            Arc::new(WinHttpTransport),
        )
        .recognize(img, source_lang),
    }
}

fn show_lang_popup(hwnd: HWND, items: &[(&str, &str)], current: &str) -> Option<String> {
    unsafe {
        let hmenu = CreatePopupMenu().ok()?;
        for (i, (code, label)) in items.iter().enumerate() {
            let w = to_wide_null(label);
            let fl = if code.eq_ignore_ascii_case(current) {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(hmenu, fl, 100 + i, PCWSTR(w.as_ptr()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        )
        .0;
        let _ = DestroyMenu(hmenu);
        if cmd >= 100 && ((cmd - 100) as usize) < items.len() {
            Some(items[(cmd - 100) as usize].0.to_string())
        } else {
            None
        }
    }
}

fn build_preview_item(
    tool: Option<AnnotationTool>,
    style: AnnotationStyle,
    start: (f32, f32),
    curr: (f32, f32),
    points: &[(f32, f32)],
    shift: bool,
) -> Option<crate::annotate::AnnotationItem> {
    let tool = tool?;
    let (mut x1, mut y1) = curr;
    if shift {
        match tool {
            AnnotationTool::Rect | AnnotationTool::Ellipse => {
                let side = (x1 - start.0).abs().max((y1 - start.1).abs());
                x1 = start.0 + side * (x1 - start.0).signum();
                y1 = start.1 + side * (y1 - start.1).signum();
            }
            AnnotationTool::Arrow => {
                let dx = x1 - start.0;
                let dy = y1 - start.1;
                let angle = dy.atan2(dx);
                let snapped = (angle / (std::f32::consts::FRAC_PI_4)).round()
                    * std::f32::consts::FRAC_PI_4;
                let len = dx.hypot(dy);
                x1 = start.0 + snapped.cos() * len;
                y1 = start.1 + snapped.sin() * len;
            }
            _ => {}
        }
    }
    let kind = match tool {
        AnnotationTool::Rect => AnnotationKind::Rect {
            x0: start.0,
            y0: start.1,
            x1,
            y1,
        },
        AnnotationTool::Ellipse => AnnotationKind::Ellipse {
            x0: start.0,
            y0: start.1,
            x1,
            y1,
        },
        AnnotationTool::Arrow => AnnotationKind::Arrow {
            x0: start.0,
            y0: start.1,
            x1,
            y1,
        },
        AnnotationTool::Polyline => AnnotationKind::Polyline {
            points: points.to_vec(),
        },
        AnnotationTool::Pen => AnnotationKind::Pen {
            points: points.to_vec(),
        },
        AnnotationTool::Highlighter => AnnotationKind::Highlighter {
            points: if shift && !points.is_empty() {
                vec![points[0], (curr.0, points[0].1)]
            } else {
                points.to_vec()
            },
        },
        AnnotationTool::Mosaic => {
            if style.mosaic_brush {
                AnnotationKind::MosaicBrush {
                    points: points.to_vec(),
                    radius: style.mosaic_block as f32 * 1.4,
                }
            } else {
                AnnotationKind::MosaicRect {
                    x0: start.0,
                    y0: start.1,
                    x1,
                    y1,
                }
            }
        }
        _ => return None,
    };
    Some(crate::annotate::AnnotationItem {
        id: 0,
        style,
        kind,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_single_monitor_overlay(
    win: &mut MonitorOverlayWindow,
    gpu: &SharedGpu,
    snapshot: &DesktopSnapshot,
    session: &CaptureSession,
    annotations: &AnnotationDoc,
    active_tool: Option<AnnotationTool>,
    active_style: AnnotationStyle,
    preview_item: Option<&crate::annotate::AnnotationItem>,
    text_edit: Option<&ActiveTextEdit>,
    cached_mosaiced_sel: Option<&(RectPx, BgraImage)>,
    ocr_mode_active: bool,
    ocr_doc: Option<&OcrDocument>,
    qr_codes: &[QrDetection],
    selected_ocr_indices: &[usize],
    translate_mode_active: bool,
    show_translated: bool,
    overlay_layouts: &[OverlayBlockLayout],
    selected_trans_indices: &[usize],
    source_lang: &str,
    target_lang: &str,
    status_toast: Option<&str>,
    is_toolbar_monitor: bool,
) {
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
        let active_rect_px = session.selection_px.or_else(|| session.current_hover_rect());
        let mask_color = rgba(15, 23, 42, 0.42);
        if let Ok(mask_brush) = dc.CreateSolidColorBrush(&mask_color, None) {
            if let Some(sel_px) = active_rect_px {
                let clipped = sel_px.intersect(mon.bounds_px);
                if clipped.is_empty() {
                    dc.FillRectangle(&full_rc, &mask_brush);
                } else {
                    let s = mon.virtual_rect_to_local_dip(clipped);
                    dc.FillRectangle(&D2D_RECT_F { left: 0.0, top: 0.0, right: w_dip, bottom: s.top }, &mask_brush);
                    dc.FillRectangle(&D2D_RECT_F { left: 0.0, top: s.bottom, right: w_dip, bottom: h_dip }, &mask_brush);
                    dc.FillRectangle(&D2D_RECT_F { left: 0.0, top: s.top, right: s.left, bottom: s.bottom }, &mask_brush);
                    dc.FillRectangle(&D2D_RECT_F { left: s.right, top: s.top, right: w_dip, bottom: s.bottom }, &mask_brush);
                }
            } else {
                dc.FillRectangle(&full_rc, &mask_brush);
            }
        }

        // 3. 选区内容层：马赛克预览 -> 原位译文层 -> OCR/QR 框 -> 矢量标注层 -> 内联文字光标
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

            if let Some((_, m_img)) = cached_mosaiced_sel {
                if let Ok(mbmp) =
                    SharedGpu::create_bitmap_bgra(dc, m_img.width, m_img.height, &m_img.pixels)
                {
                    dc.DrawBitmap(
                        &mbmp,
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

            if translate_mode_active && show_translated && !overlay_layouts.is_empty() {
                draw_translation_overlay_d2d(
                    dc,
                    &gpu.dwrite_factory,
                    overlay_layouts,
                    selected_trans_indices,
                );
            }

            if ocr_mode_active {
                if let Some(doc) = ocr_doc {
                    let hi = rgba(37, 99, 235, 0.24);
                    let bd = rgba(37, 99, 235, 0.72);
                    if let (Ok(hb), Ok(bb)) = (
                        dc.CreateSolidColorBrush(&hi, None),
                        dc.CreateSolidColorBrush(&bd, None),
                    ) {
                        for (i, blk) in doc.blocks.iter().enumerate() {
                            let r = blk.rect_px;
                            let rc = D2D_RECT_F {
                                left: r.left as f32,
                                top: r.top as f32,
                                right: r.right as f32,
                                bottom: r.bottom as f32,
                            };
                            if selected_ocr_indices.contains(&i) {
                                dc.FillRectangle(&rc, &hb);
                            }
                            dc.DrawRectangle(&rc, &bb, 1.2, None);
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

            draw_annotations_d2d(
                dc,
                &gpu.d2d_factory,
                &gpu.dwrite_factory,
                annotations,
                active_tool.is_some() || annotations.selected_id.is_some(),
            );
            if let Some(prev) = preview_item {
                let mut tmp = AnnotationDoc::new();
                tmp.items.push(prev.clone());
                draw_annotations_d2d(dc, &gpu.d2d_factory, &gpu.dwrite_factory, &tmp, false);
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
                let badge_y = if s.top >= 28.0 { s.top - 26.0 } else { s.top + 6.0 };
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
            draw_magnifier(dc, &gpu.dwrite_factory, snapshot, session, mon, w_dip, h_dip);
        }

        // 6. Lumina 通透浅色磨砂悬浮主工具条、二级属性条与翻译/OCR 操作条
        if is_toolbar_monitor {
            if let Some(sel_px) = session.selection_px {
                if session.phase == CapturePhase::Selected {
                    draw_toolbar_and_subbars(
                        dc,
                        &gpu.dwrite_factory,
                        mon,
                        sel_px,
                        active_tool,
                        active_style,
                        annotations,
                        ocr_mode_active,
                        qr_codes,
                        translate_mode_active,
                        show_translated,
                        source_lang,
                        target_lang,
                        &mut win.hit_buttons,
                    );
                }
            }
            if let Some(toast) = status_toast {
                let tw = (toast.chars().count() as f32 * 11.0 + 28.0).clamp(160.0, w_dip - 40.0);
                let left = (w_dip - tw) * 0.5;
                draw_frosted_pill(
                    dc,
                    &gpu.dwrite_factory,
                    RectDip::new(left, 18.0, left + tw, 46.0),
                    toast,
                    true,
                );
            }
        }

        let _ = dc.EndDraw(None, None);
        win.surface.present(gpu);
    }
}

unsafe fn draw_inline_text_editor(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    edit: &ActiveTextEdit,
    style: AnnotationStyle,
) {
    let display = if edit.input.ime_composing {
        format!("{}[{}]|", edit.input.text, edit.input.ime_comp_str)
    } else {
        format!("{}|", edit.input.text)
    };
    let w = (display.chars().count() as f32 * style.font_size * 0.72 + 24.0).clamp(110.0, 520.0);
    let lines = display.lines().count().max(1) as f32;
    let h = (lines * style.font_size * 1.4 + 14.0).max(34.0);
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

unsafe fn draw_magnifier(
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

    // 11×11 物理像素放大格
    let cell = 10.0_f32;
    let gx0 = left + 19.0;
    let gy0 = top + 10.0;
    for dy in -5..=5 {
        for dx in -5..=5 {
            let p = PointPx::new(session.cursor_px.x + dx, session.cursor_px.y + dy);
            let (r, g, b) = snapshot.sample_pixel_rgb(p).unwrap_or((240, 240, 240));
            let c = rgba(r, g, b, 1.0);
            if let Ok(pb) = dc.CreateSolidColorBrush(&c, None) {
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
    let info1 = format!("({}, {})  {color_str}", session.cursor_px.x, session.cursor_px.y);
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_toolbar_and_subbars(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dwrite: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    mon: MonitorInfo,
    sel_px: RectPx,
    active_tool: Option<AnnotationTool>,
    active_style: AnnotationStyle,
    annotations: &AnnotationDoc,
    ocr_mode_active: bool,
    qr_codes: &[QrDetection],
    translate_mode_active: bool,
    show_translated: bool,
    source_lang: &str,
    target_lang: &str,
    hit_buttons: &mut Vec<(RectDip, ToolbarBtn)>,
) {
    let scale = mon.scale_factor();
    // 主悬浮工具条按钮定义（紧凑高辨识中文/符号标签，对齐 PixPin 排列顺序）
    let main_items: &[(ToolbarBtn, &str, bool)] = &[
        (ToolbarBtn::Tool(AnnotationTool::Rect), "矩", active_tool == Some(AnnotationTool::Rect)),
        (ToolbarBtn::Tool(AnnotationTool::Ellipse), "圆", active_tool == Some(AnnotationTool::Ellipse)),
        (ToolbarBtn::Tool(AnnotationTool::Arrow), "↗", active_tool == Some(AnnotationTool::Arrow)),
        (ToolbarBtn::Tool(AnnotationTool::Pen), "笔", active_tool == Some(AnnotationTool::Pen)),
        (ToolbarBtn::Tool(AnnotationTool::Highlighter), "荧", active_tool == Some(AnnotationTool::Highlighter)),
        (ToolbarBtn::Tool(AnnotationTool::Mosaic), "码", active_tool == Some(AnnotationTool::Mosaic)),
        (ToolbarBtn::Tool(AnnotationTool::Text), "T", active_tool == Some(AnnotationTool::Text)),
        (ToolbarBtn::Tool(AnnotationTool::StepNumber), "①", active_tool == Some(AnnotationTool::StepNumber)),
        (ToolbarBtn::Tool(AnnotationTool::Eraser), "擦", active_tool == Some(AnnotationTool::Eraser)),
        (ToolbarBtn::ScrollCapture, "长图", false),
        (ToolbarBtn::ExtractOcr, "取字", ocr_mode_active),
        (ToolbarBtn::TranslateInPlace, "翻译", translate_mode_active),
        (ToolbarBtn::Undo, "↶", false),
        (ToolbarBtn::Redo, "↷", false),
        (ToolbarBtn::Pin, "贴图", false),
        (ToolbarBtn::Save, "保存", false),
        (ToolbarBtn::Cancel, "✕", false),
        (ToolbarBtn::ConfirmCopy, "✓", true),
    ];

    let btn_h = 30.0_f32;
    let pad = 6.0_f32;
    let gap = 3.0_f32;
    let mut total_w_dip = pad * 2.0;
    let widths: Vec<f32> = main_items
        .iter()
        .map(|(_, lbl, _)| if lbl.chars().count() >= 2 { 38.0 } else { 28.0 })
        .collect();
    for (i, &bw) in widths.iter().enumerate() {
        total_w_dip += bw;
        if i + 1 < widths.len() {
            total_w_dip += gap;
        }
    }
    let bar_h_dip = btn_h + pad * 2.0;

    let bar_px = clamp_floating_rect(
        sel_px,
        (total_w_dip * scale).round() as i32,
        (bar_h_dip * scale).round() as i32,
        (8.0 * scale).round() as i32,
        mon.bounds_px,
    );
    let bar_dip = mon.virtual_rect_to_local_dip(bar_px);
    draw_lumina_panel(dc, bar_dip, 10.0);

    let mut cx = bar_dip.left + pad;
    let by = bar_dip.top + pad;
    for ((btn, label, active), bw) in main_items.iter().zip(widths.iter()) {
        let rc = RectDip::new(cx, by, cx + *bw, by + btn_h);
        let enabled = match btn {
            ToolbarBtn::Undo => annotations.can_undo(),
            ToolbarBtn::Redo => annotations.can_redo(),
            _ => true,
        };
        draw_toolbar_button(
            dc,
            dwrite,
            rc,
            label,
            *active,
            *btn == ToolbarBtn::ConfirmCopy,
            enabled,
        );
        hit_buttons.push((rc, *btn));
        cx += *bw + gap;
    }

    // 二级属性栏（选中任意绘图工具或选中已有矢量标注时显示）
    let show_sub = matches!(
        active_tool,
        Some(
            AnnotationTool::Rect
                | AnnotationTool::Ellipse
                | AnnotationTool::Arrow
                | AnnotationTool::Polyline
                | AnnotationTool::Pen
                | AnnotationTool::Highlighter
                | AnnotationTool::Mosaic
                | AnnotationTool::Text
                | AnnotationTool::StepNumber
        )
    ) || annotations.selected_id.is_some();

    if show_sub {
        let sub_w = 342.0_f32;
        let sub_h = 34.0_f32;
        let sel_dip_for_sub = mon.virtual_rect_to_local_dip(sel_px);
        let mon_h_dip = mon.bounds_px.height() as f32 / scale;
        let bar_is_above_sel = bar_dip.bottom <= sel_dip_for_sub.top + 2.0;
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
        let sub_x = bar_dip
            .left
            .clamp(6.0, (mon.bounds_px.width() as f32 / scale - sub_w - 6.0).max(6.0));
        let sub_rc = RectDip::new(sub_x, sub_y, sub_x + sub_w, sub_y + sub_h);
        draw_lumina_panel(dc, sub_rc, 8.0);

        let mut sx = sub_rc.left + 8.0;
        let cy = (sub_rc.top + sub_rc.bottom) * 0.5;
        for (idx, &(r, g, b)) in PRESET_COLORS.iter().enumerate() {
            let dot_rc = RectDip::new(sx, cy - 9.0, sx + 18.0, cy + 9.0);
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
                    point: D2D_POINT_2F {
                        x: sx + 9.0,
                        y: cy,
                    },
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
        for (lv, lbl) in [(0u8, "细"), (1u8, "中"), (2u8, "粗")] {
            let b_rc = RectDip::new(sx, sub_rc.top + 4.0, sx + 26.0, sub_rc.bottom - 4.0);
            let is_cur = match lv {
                0 => active_style.stroke_width <= 2.5,
                2 => active_style.stroke_width >= 5.5,
                _ => active_style.stroke_width > 2.5 && active_style.stroke_width < 5.5,
            };
            draw_toolbar_button(dc, dwrite, b_rc, lbl, is_cur, false, true);
            hit_buttons.push((b_rc, ToolbarBtn::StrokeLevel(lv)));
            sx += 29.0;
        }
        let toggle_lbl = if active_tool == Some(AnnotationTool::Mosaic) {
            match active_style.mosaic_mode {
                MosaicMode::Pixelate => "像素",
                MosaicMode::Blur => "模糊",
            }
        } else if active_style.filled {
            "实心"
        } else {
            "描边"
        };
        let t_rc = RectDip::new(sx + 4.0, sub_rc.top + 4.0, sx + 54.0, sub_rc.bottom - 4.0);
        draw_toolbar_button(dc, dwrite, t_rc, toggle_lbl, active_style.filled, false, true);
        hit_buttons.push((t_rc, ToolbarBtn::ToggleFillOrBlur));
    }

    // 原位翻译或 OCR/二维码 顶部紧凑控制条
    if translate_mode_active || ocr_mode_active {
        let sel_dip = mon.virtual_rect_to_local_dip(sel_px);
        let ctrl_h = 34.0_f32;
        let ctrl_y = if sel_dip.top >= ctrl_h + 34.0 {
            sel_dip.top - ctrl_h - 6.0
        } else {
            (sel_dip.top + 8.0)
                .max(8.0)
                .min((mon.bounds_px.height() as f32 / scale - ctrl_h - 8.0).max(8.0))
        };
        let mut items: Vec<(ToolbarBtn, String, bool)> = Vec::new();
        if translate_mode_active {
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
            items.push((ToolbarBtn::CopyAllText, "复制译文".to_string(), false));
        } else {
            items.push((
                ToolbarBtn::PickSourceLang,
                format!("识别:{} ▾", lang_display_label(source_lang)),
                false,
            ));
            items.push((ToolbarBtn::CopyAllText, "复制全文".to_string(), false));
            items.push((ToolbarBtn::TranslateInPlace, "原位翻译".to_string(), true));
            for (qi, qr) in qr_codes.iter().enumerate().take(2) {
                items.push((ToolbarBtn::CopyQr(qi), "复制码内容".to_string(), false));
                if qr.is_url {
                    items.push((ToolbarBtn::OpenQrUrl(qi), "打开链接".to_string(), true));
                }
            }
        }
        let btn_ws: Vec<f32> = items
            .iter()
            .map(|(_, s, _)| (s.chars().count() as f32 * 11.0 + 18.0).max(62.0))
            .collect();
        let ctrl_w = btn_ws.iter().sum::<f32>() + (items.len().saturating_sub(1) as f32 * 4.0) + 12.0;
        let ctrl_x = sel_dip
            .left
            .clamp(8.0, (mon.bounds_px.width() as f32 / scale - ctrl_w - 8.0).max(8.0));
        let ctrl_rc = RectDip::new(ctrl_x, ctrl_y, ctrl_x + ctrl_w, ctrl_y + ctrl_h);
        draw_lumina_panel(dc, ctrl_rc, 8.0);

        let mut x = ctrl_rc.left + 6.0;
        for ((btn, label, hl), bw) in items.into_iter().zip(btn_ws.into_iter()) {
            let brc = RectDip::new(x, ctrl_rc.top + 4.0, x + bw, ctrl_rc.bottom - 4.0);
            draw_toolbar_button(dc, dwrite, brc, &label, hl, false, true);
            hit_buttons.push((brc, btn));
            x += bw + 4.0;
        }
    }
}

unsafe fn draw_lumina_panel(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    rect: RectDip,
    radius: f32,
) {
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

unsafe fn draw_toolbar_button(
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

unsafe fn draw_frosted_pill(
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

fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn lparam_client_px(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe fn position_ime_candidate(hwnd: HWND, x_px: i32, y_px: i32) {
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

unsafe fn read_ime_string(hwnd: HWND, flag: windows::Win32::UI::Input::Ime::IME_COMPOSITION_STRING) -> Option<String> {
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

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = OVERLAY_PTR.with(|p| *p.borrow());
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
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
        _ if OVERLAY_IN_MODAL.with(|f| f.get()) => DefWindowProcW(hwnd, msg, wparam, lparam),
        WM_APP_UIA_HIT => {
            if let Some(res) = rt.uia_worker.take_latest() {
                if res.version == rt.uia_version {
                    rt.session.apply_uia_candidates(res.rects);
                    rt.repaint_all();
                }
            }
            LRESULT(0)
        }
        WM_APP_OCR_READY | WM_APP_TRANSLATE_READY => {
            rt.drain_async_messages();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);

            if let Some(sel) = rt.session.selection_px {
                let lx = (vpt.x - sel.left) as f32;
                let ly = (vpt.y - sel.top) as f32;

                if let (Some(id), Some(handle)) = (rt.dragging_existing_id, rt.dragging_handle) {
                    if !rt.edit_snapshot_taken {
                        rt.annotations.begin_edit_snapshot();
                        rt.edit_snapshot_taken = true;
                    }
                    rt.annotations.drag_handle(id, handle, lx, ly);
                    rt.invalidate_mosaic_cache();
                    rt.repaint_all();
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
                        rt.drag_prev_local = (lx, ly);
                        rt.annotations.translate_item(id, dx, dy);
                        rt.invalidate_mosaic_cache();
                        rt.repaint_all();
                    }
                    return LRESULT(0);
                }
                if rt.dragging_new_anno {
                    rt.anno_curr_local = (lx, ly);
                    rt.anno_points.push((lx, ly));
                    if rt.active_tool == Some(AnnotationTool::Eraser) {
                        if rt.annotations.erase_at(lx, ly, 10.0) {
                            rt.session.has_annotations = !rt.annotations.is_empty();
                            rt.invalidate_mosaic_cache();
                        }
                    }
                    rt.repaint_all();
                    return LRESULT(0);
                }
            }

            if rt.session.on_mouse_move(vpt) == CaptureAction::Repaint {
                if rt.session.phase == CapturePhase::HoverDetect {
                    rt.uia_version += 1;
                    rt.uia_worker.request_probe(rt.uia_version, vpt);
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
            let hit_btn = rt
                .windows
                .iter()
                .find(|w| w.hwnd == hwnd)
                .and_then(|w| {
                    w.hit_buttons
                        .iter()
                        .rev()
                        .find(|(rc, _)| rc.contains(dx_dip, dy_dip))
                        .map(|(_, b)| *b)
                });
            if let Some(btn) = hit_btn {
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
                    if let Some((idx, lay)) = rt
                        .overlay_layouts
                        .iter()
                        .enumerate()
                        .find(|(_, l)| l.render_rect_px.contains(lpt))
                    {
                        rt.selected_trans_indices = vec![idx];
                        let _ = copy_text_to_clipboard(&lay.translated_text);
                        rt.status_toast = Some("已复制该块译文".to_string());
                        rt.repaint_all();
                        return LRESULT(0);
                    }
                }
                if rt.ocr_mode_active && rt.active_tool.is_none() {
                    if let Some(ref doc) = rt.ocr_doc {
                        if let Some((idx, blk)) = doc
                            .blocks
                            .iter()
                            .enumerate()
                            .find(|(_, b)| b.rect_px.contains(lpt))
                        {
                            rt.selected_ocr_indices = vec![idx];
                            let _ = copy_text_to_clipboard(&blk.text);
                            rt.status_toast = Some("已复制该段识别文字".to_string());
                            rt.repaint_all();
                            return LRESULT(0);
                        }
                    }
                }

                // 3. 标注与事后二次编辑交互（只要存在已有标注且未在 OCR/翻译查看模式，即使取消工具也支持直接点选二次编辑）
                let allow_anno_interact = rt.active_tool.is_some()
                    || rt.annotations.selected_id.is_some()
                    || (!rt.annotations.is_empty() && !rt.ocr_mode_active && !rt.translate_mode_active);
                if allow_anno_interact {
                    rt.commit_active_text_edit();
                    let tol = 8.0 * s;

                    if rt.active_tool == Some(AnnotationTool::Eraser) {
                        let _ = SetCapture(hwnd);
                        rt.dragging_new_anno = true;
                        if rt.annotations.erase_at(lx, ly, 10.0 * s) {
                            rt.session.has_annotations = !rt.annotations.is_empty();
                            rt.invalidate_mosaic_cache();
                        }
                        rt.repaint_all();
                        return LRESULT(0);
                    }

                    // 3a. 先命中选中图元的控制手柄 -> 拖拽变形（开始前规范化一次，延迟到首次移动再压 Undo 快照）
                    if let Some(handle) = rt.annotations.hit_test_selected_handle(lx, ly, 9.0 * s) {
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

                    // 3b. 命中已有矢量图元 -> 选中并准备拖动平移（单击绝不压幽灵 Undo 快照）
                    if let Some(hit_id) = rt.annotations.hit_test(lx, ly, tol) {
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
                                        radius: 14.0,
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
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let Some(mon) = find_mon(rt, hwnd) else {
                return LRESULT(0);
            };
            let (cx, cy) = lparam_client_px(lparam);
            let vpt = PointPx::new(mon.bounds_px.left + cx, mon.bounds_px.top + cy);

            if let Some(edit_id) = rt.dragging_existing_id.take() {
                if rt.dragging_handle.take().is_some() {
                    rt.annotations.normalize_item_geometry(edit_id);
                }
                rt.edit_snapshot_taken = false;
                rt.repaint_all();
                return LRESULT(0);
            }
            if rt.dragging_new_anno {
                rt.dragging_new_anno = false;
                if let Some(sel) = rt.session.selection_px {
                    rt.anno_curr_local = ((vpt.x - sel.left) as f32, (vpt.y - sel.top) as f32);
                    let drag_dist = (rt.anno_curr_local.0 - rt.anno_start_local.0)
                        .hypot(rt.anno_curr_local.1 - rt.anno_start_local.1);
                    let valid_size = drag_dist >= 3.0
                        || matches!(
                            rt.active_tool,
                            Some(AnnotationTool::Pen | AnnotationTool::Highlighter)
                        ) && rt.anno_points.len() >= 3;
                    if valid_size {
                        if let Some(item) = build_preview_item(
                            rt.active_tool,
                            rt.active_style,
                            rt.anno_start_local,
                            rt.anno_curr_local,
                            &rt.anno_points,
                            is_key_down(VK_SHIFT.0),
                        ) {
                            rt.annotations.push_item(item.style, item.kind);
                            rt.session.has_annotations = true;
                            rt.invalidate_mosaic_cache();
                        }
                    }
                }
                rt.anno_points.clear();
                rt.repaint_all();
                return LRESULT(0);
            }

            rt.session.on_left_up(vpt);
            rt.repaint_all();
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
                // 双击已固化文字标注 -> 原地重新进入 IMM32 编辑！
                if let Some(hit_id) = rt.annotations.hit_test(lx, ly, 8.0) {
                    if let Some(item) = rt.annotations.get_item(hit_id) {
                        if let AnnotationKind::Text { x, y, text, .. } = &item.kind {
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
                if sel.contains(vpt) && rt.active_tool.is_none() {
                    rt.finish_copy();
                    return LRESULT(0);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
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
                    rt.ocr_mode_active = false;
                    rt.translate_mode_active = false;
                    rt.show_translated = false;
                    rt.overlay_layouts.clear();
                    rt.repaint_all();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            if rt.session.phase == CapturePhase::HoverDetect {
                let step = if delta > 0 { 1 } else { -1 };
                if rt.session.cycle_hover_depth(step) == CaptureAction::Repaint {
                    rt.repaint_all();
                }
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

            if vk == VK_ESCAPE.0 as u32 {
                if rt.translate_mode_active || rt.ocr_mode_active {
                    rt.translate_mode_active = false;
                    rt.ocr_mode_active = false;
                    rt.show_translated = false;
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
                    let _ = copy_text_to_clipboard(&s);
                    rt.status_toast = Some(format!("已复制色值 {s}"));
                    rt.repaint_all();
                }
                return LRESULT(0);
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
            if ctrl && vk == b'C' as u32 || vk == VK_RETURN.0 as u32 {
                rt.finish_copy();
                return LRESULT(0);
            }
            if ctrl && vk == b'T' as u32 {
                rt.finish_pin();
                return LRESULT(0);
            }
            if ctrl && vk == b'S' as u32 {
                rt.request_save();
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
            if !ctrl && (b'1' as u32..=b'9' as u32).contains(&vk) && rt.session.selection_px.is_some()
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
