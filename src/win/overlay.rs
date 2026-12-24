//! 多屏 Per-Monitor V2 DPI 截屏覆盖层、11×11 放大镜取色、Lumina 通透浅色磨砂悬浮工具条、
//! 二级属性条、9 类非破坏性矢量标注 + 事后二次编辑、IMM32 中文文字输入、OCR/二维码层与原位覆盖翻译 UI。

use crate::annotate::render::{
    bake_annotations_only, bake_document_to_bgra, draw_annotations_d2d_layered,
};
use crate::annotate::{
    AnnotationDoc, AnnotationKind, AnnotationStyle, AnnotationTool, EditHandle, MosaicMode,
    PRESET_COLORS,
};
use crate::capture::detect::{UiaProbeWorker, WindowRect};
use crate::capture::session::{CaptureAction, CapturePhase, CaptureSession, SelectionHandle};
use crate::capture::{format_color, DesktopSnapshot};
use crate::config::{resolve_default_save_dir, AppConfig};
use crate::coords::{clamp_floating_rect, MonitorInfo, PointPx, RectDip, RectPx};
use crate::ocr::qrcode::{detect_qr_codes, QrDetection};
use crate::ocr::{
    build_selectable_glyphs, extract_selected_text, hit_test_glyph, line_span_for_glyph,
    selected_line_rects, OcrDocument, OcrSelectableGlyph,
};
use crate::translate::http::CurrentTransport;
use crate::translate::overlay_layout::{
    build_translation_selectable_glyphs, draw_translation_overlay_d2d, layout_translation_overlay,
    OverlayBlockLayout,
};
use crate::translate::{
    lang_display_label, TranslateDispatcher, SOURCE_LANGUAGES, TARGET_LANGUAGES,
};
use crate::win::clipboard::{
    copy_owned_image, copy_text_to_clipboard, save_image_wic, show_save_image_dialog, BgraImage,
};
use crate::win::gpu::{rgba, SharedGpu, WindowRenderSurface};
use crate::win::jobs::{Generation, OCR, TRANSLATE};
use crate::win::text_input::{MultilineTextInput, TextEditAction};
use crate::win::toolbar::{self, draw_dark_tooltip, draw_icon_toolbar_button, draw_lumina_panel};
use crate::win::toolbar_icons::{draw_grip_dots, ToolbarIcon};
use crate::win::{to_wide_null, WM_APP_OCR_READY, WM_APP_TRANSLATE_READY, WM_APP_UIA_HIT};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

use windows::core::PCWSTR;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_POINT_2F, D2D_RECT_F, D2D_RECT_U};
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
    SetCursor, SetForegroundWindow, ShowWindow, TrackPopupMenuEx, TranslateMessage, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG, SW_SHOW, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
    WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

const OVERLAY_WINDOW_CLASS: &str = "LumiPin_CaptureOverlayClass";

/// 截屏会话结束后的语义产出。
pub enum OverlayOutcome {
    RecordingControl {
        pause: bool,
    },
    Cancelled,
    CopiedImage {
        last_selection: RectPx,
    },
    SavedImage {
        last_selection: RectPx,
        saved_dir: Option<PathBuf>,
        saved_path: Option<PathBuf>,
    },
    PinSelection {
        last_selection: RectPx,
        image: BgraImage,
        screen_pos_px: PointPx,
        annotations: Box<AnnotationDoc>,
        layouts: Vec<OverlayBlockLayout>,
        show_translated: bool,
        ocr_doc: Option<OcrDocument>,
        translation: (crate::translate::SessionSource, String, String),
    },
    StartRecording {
        region_px: RectPx,
    },
    StartScrollCapture {
        region_px: RectPx,
    },
    OpenSettings,
    ExitApp,
}

/// 悬浮工具条按钮动作标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarBtn {
    Grip,
    Tool(AnnotationTool),
    Record,
    ScrollCapture,
    ExtractOcr,
    TranslateInPlace,
    Undo,
    Redo,
    Pin,
    QuickSave,
    Cancel,
    ConfirmCopy,
    MoreMenu,
    // 动态二级属性栏按钮
    ColorPreset(usize),
    StrokeLevel(u8),
    ToggleFill,
    SetMosaicMode(MosaicMode),
    ToggleMosaicBrush,
    FontSizeDelta(i32),
    ToggleTextBackdrop,
    EraserSize(u8),
    // 翻译/OCR 控制条按钮
    PickSourceLang,
    PickTargetLang,
    SwitchSource,
    ReadTranslation,
    ToggleOrigTrans,
    CopyTranslationImage,
    SaveTranslationImage,
    CopySelectedText,
    CopyAllText,
    CopyQr(usize),
    OpenQrUrl(usize),
}

impl ToolbarBtn {
    fn tooltip(self) -> Option<&'static str> {
        match self {
            Self::Grip => Some("拖动工具条"),
            Self::Tool(AnnotationTool::Rect) => Some("矩形 (1)"),
            Self::Tool(AnnotationTool::Ellipse) => Some("椭圆 (2)"),
            Self::Tool(AnnotationTool::Arrow) => Some("箭头 (3)"),
            Self::Tool(AnnotationTool::Pen) => Some("画笔 (4)"),
            Self::Tool(AnnotationTool::Highlighter) => Some("荧光笔 (5)"),
            Self::Tool(AnnotationTool::Mosaic) => Some("打码 / 纯色遮盖 (6)"),
            Self::Tool(AnnotationTool::Text) => Some("文字 · 滚轮/角点可缩放 (7)"),
            Self::Tool(AnnotationTool::StepNumber) => Some("序号气泡 (8)"),
            Self::Tool(AnnotationTool::Eraser) => Some("局部橡皮擦 · 滚轮调大小 (9)"),
            Self::Undo => Some("撤销 (Ctrl+Z)"),
            Self::Redo => Some("重做 (Ctrl+Y)"),
            Self::Record => Some("录制屏幕 · 仅使用选区范围"),
            Self::ScrollCapture => Some("滚动长截图"),
            Self::ExtractOcr => Some("提取文字 · 支持自由划选"),
            Self::TranslateInPlace => Some("原位翻译 (Tab 对比)"),
            Self::SwitchSource => Some("仅本次临时切换翻译源 (AI ↔ 免费)，不改默认设置"),
            Self::Pin => Some("贴图 (Ctrl+T)"),
            Self::QuickSave => Some("直接保存至默认目录 (右键/Ctrl+S 另存为)"),
            Self::Cancel => Some("取消退出截屏 (Esc)"),
            Self::ConfirmCopy => Some("复制完成 (Enter)"),
            Self::MoreMenu => Some("更多：另存为 / 打开保存目录 / 设置 / 退出后台"),
            _ => None,
        }
    }
}

enum OverlayAsyncMsg {
    OcrQrReady {
        request_id: u64,
        ocr: Result<OcrDocument, String>,
        qrs: Vec<QrDetection>,
    },
    Recognized {
        request_id: u64,
        doc: OcrDocument,
    },
    TranslateReady {
        request_id: u64,
        ocr: OcrDocument,
        layouts: Vec<OverlayBlockLayout>,
        provider: String,
        fallback: bool,
    },
    TranslateFailed {
        request_id: u64,
        error: String,
    },
}

struct WindowGuard(HWND);
impl Drop for WindowGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
struct MonitorOverlayWindow {
    _guard: WindowGuard,
    mask_texture: Option<ID2D1Bitmap1>,
    /// 矩形马赛克/模糊拖拽时的可复用局部小纹理（容量宽高 + 位图），松手即释放。
    preview_patch_texture: Option<(u32, u32, ID2D1Bitmap1)>,
    hwnd: HWND,
    monitor: MonitorInfo,
    surface: WindowRenderSurface,
    bg_bitmap: ID2D1Bitmap1,
    hit_buttons: Vec<(RectDip, ToolbarBtn)>,
}

/// 矩形马赛克/模糊拖拽时的轻量局部预览贴片（仅覆盖正在拖动的矩形，避免整选区拷贝与纹理重建）。
struct LiveMaskPatch {
    rect: RectPx,
    image: BgraImage,
}

/// 画笔打码（像素化/模糊/纯色）与局部橡皮擦共用的增量像素缓冲，每帧仅算新增笔段并局部刷新 GPU 纹理。
struct LiveStrokeBuffer {
    base: Option<BgraImage>,
    image: BgraImage,
    processed_points: usize,
    visited_blocks: Vec<u64>,
    style: AnnotationStyle,
    tool: AnnotationTool,
}

/// 拖动或缩放已有马赛克图元时的增量脏区会话，避免拖动每帧重算全部历史打码与整图上传。
struct DragMaskSession {
    item_id: u64,
    item_index: usize,
    sel: RectPx,
    raw_base: Option<BgraImage>,
    before_item: BgraImage,
    last_rect: Option<RectPx>,
    has_following_mask_ops: bool,
}

struct ActiveTextEdit {
    editing_existing_id: Option<u64>,
    pos_local_px: (f32, f32),
    input: MultilineTextInput,
}

enum PendingOverlayModal {
    SaveAs,
    PickSourceLang(HWND),
    PickTargetLang(HWND),
    Read(HWND, bool),
    MoreMenu(HWND),
}

struct OverlayRuntime<'a> {
    gpu: &'a SharedGpu,
    cfg: &'a AppConfig,
    snapshot: DesktopSnapshot,
    session: CaptureSession,
    windows: Vec<MonitorOverlayWindow>,
    primary_hwnd: HWND,
    uia_worker: UiaProbeWorker,

    // 工具条悬停反馈
    exact_size: Option<String>,
    hover_btn: Option<(RectDip, ToolbarBtn)>,
    hover_local_px: Option<(f32, f32)>,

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
    guides: alignment::Guides,
    edit_snapshot_taken: bool,
    text_edit: Option<ActiveTextEdit>,
    cached_mosaiced_sel: Option<(RectPx, BgraImage)>,
    cached_mask_sig: u64,
    live_stroke: Option<LiveStrokeBuffer>,
    drag_mask: Option<DragMaskSession>,

    // OCR 自由划词、二维码与原位翻译状态
    source_lang: String,
    target_lang: String,
    source: crate::translate::SessionSource,
    ocr_mode_active: bool,
    ocr_doc: Option<OcrDocument>,
    ocr_glyphs: Vec<OcrSelectableGlyph>,
    ocr_sel_anchor: Option<usize>,
    ocr_sel_head: Option<usize>,
    ocr_dragging: bool,
    qr_codes: Vec<QrDetection>,
    quick_translate: bool,
    record_mode: bool,
    during_recording: bool,
    translate_mode_active: bool,
    show_translated: bool,
    overlay_layouts: Vec<OverlayBlockLayout>,
    trans_glyphs: Vec<OcrSelectableGlyph>,
    trans_sel_anchor: Option<usize>,
    trans_sel_head: Option<usize>,
    trans_dragging: bool,
    latest_async_id: Generation,
    previous_selection: Option<RectPx>,
    grip_offset: Option<PointPx>,
    toolbar_origin: Option<PointPx>,
    async_tx: mpsc::Sender<OverlayAsyncMsg>,
    async_rx: mpsc::Receiver<OverlayAsyncMsg>,
    status_toast: Option<String>,
    pending_modal: Option<PendingOverlayModal>,

    render_error: Option<String>,
    done: bool,
    outcome: OverlayOutcome,
}

thread_local! {
    static OVERLAY_PTR: RefCell<*mut c_void> = const { RefCell::new(std::ptr::null_mut()) };
    static CLOSE_PENDING:Cell<bool>=const{Cell::new(false)};
    static OVERLAY_IN_MODAL: Cell<bool> = const { Cell::new(false) };
}

/// 启动多屏 Per-Monitor V2 DPI 截屏交互会话并阻塞至用户完成复制/保存/贴图/长截图或取消。
fn prepare_overlay<'a>(
    gpu: &'a SharedGpu,
    cfg: &'a AppConfig,
    snapshot: DesktopSnapshot,
    window_rects: Vec<WindowRect>,
    recent_selections: Vec<RectPx>,
) -> Result<OverlayRuntime<'a>, String> {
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
        let guard = WindowGuard(hwnd);
        let surface =
            gpu.create_surface(hwnd, b.width() as u32, b.height() as u32, mon.dpi as f32)?;
        let img = &snapshot.image;
        let origin = snapshot.desktop.bounds_px;
        let offset = ((b.top - origin.top) as usize * img.width as usize
            + (b.left - origin.left) as usize)
            * 4;
        let bg_bitmap = SharedGpu::upload_rows(
            &surface.dc,
            b.width() as u32,
            b.height() as u32,
            img.width,
            img.pixels.get(offset..).ok_or("屏幕坐标超出快照")?,
        )?;
        windows_vec.push(MonitorOverlayWindow {
            _guard: guard,
            mask_texture: None,
            preview_patch_texture: None,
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
    if let Some((h, wb)) = session.current_hover_window() {
        if session.should_request_uia_drill(h, cur_pt) {
            uia_worker.request_drill_at(h, wb, cur_pt);
        }
    }

    let (async_tx, async_rx) = mpsc::channel();
    let style = AnnotationStyle {
        stroke_width: match cfg.default_stroke_level {
            0 => 2.0,
            2 => 6.5,
            _ => 3.5,
        },
        mosaic_block: cfg.default_mosaic_block.clamp(4, 32),
        ..Default::default()
    };

    let rt = OverlayRuntime {
        gpu,
        cfg,
        snapshot,
        session,
        windows: windows_vec,
        primary_hwnd,
        uia_worker,
        exact_size: None,
        hover_btn: None,
        hover_local_px: None,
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
        guides: Default::default(),
        edit_snapshot_taken: false,
        text_edit: None,
        cached_mosaiced_sel: None,
        cached_mask_sig: 0,
        live_stroke: None,
        drag_mask: None,
        source_lang: cfg.source_lang.clone(),
        target_lang: cfg.target_lang.clone(),
        source: Default::default(),
        ocr_mode_active: false,
        ocr_doc: None,
        ocr_glyphs: Vec::new(),
        ocr_sel_anchor: None,
        ocr_sel_head: None,
        ocr_dragging: false,
        qr_codes: Vec::new(),
        quick_translate: false,
        record_mode: false,
        during_recording: false,
        translate_mode_active: false,
        show_translated: false,
        overlay_layouts: Vec::new(),
        trans_glyphs: Vec::new(),
        trans_sel_anchor: None,
        trans_sel_head: None,
        trans_dragging: false,
        latest_async_id: Generation::default(),
        previous_selection: None,
        grip_offset: None,
        toolbar_origin: None,
        async_tx,
        async_rx,
        status_toast: None,
        pending_modal: None,
        render_error: None,
        done: false,
        outcome: OverlayOutcome::Cancelled,
    };

    Ok(rt)
}

#[derive(Clone, Copy, PartialEq)]
pub enum OverlayMode {
    Screenshot,
    Translate,
    Record,
    DuringRecording,
}

fn recording_control(msg: &MSG) -> Option<OverlayOutcome> {
    use crate::win::hotkey::{HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD};
    if msg.message != windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY {
        return None;
    }
    match msg.wParam.0 as i32 {
        HOTKEY_ID_RECORD => Some(OverlayOutcome::RecordingControl { pause: false }),
        HOTKEY_ID_PAUSE => Some(OverlayOutcome::RecordingControl { pause: true }),
        _ => None,
    }
}

pub fn run_capture_overlay(
    gpu: &SharedGpu,
    cfg: &AppConfig,
    snapshot: DesktopSnapshot,
    window_rects: Vec<WindowRect>,
    recent_selections: Vec<RectPx>,
    mode: OverlayMode,
) -> Result<OverlayOutcome, String> {
    let quick_translate = mode == OverlayMode::Translate;
    let record_mode = mode == OverlayMode::Record;
    let mut rt = match prepare_overlay(gpu, cfg, snapshot, window_rects, recent_selections) {
        Ok(rt) => rt,
        Err(e) => {
            gpu.trim_memory();
            return Err(e);
        }
    };
    rt.quick_translate = quick_translate;
    rt.record_mode = record_mode;
    rt.during_recording = mode == OverlayMode::DuringRecording;
    // 演示模式沿用普通截图的完整合成画面，画笔预览、箭头和工具条一起入画。
    if rt.during_recording && !cfg.record_snapshot_visible {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
        };
        // 全部遮罩都必须先排除，再显示第一块屏幕，避免首帧或副屏被录入。
        for window in &rt.windows {
            unsafe { SetWindowDisplayAffinity(window.hwnd, WDA_EXCLUDEFROMCAPTURE) }.map_err(
                |_| "无法从视频中排除截图遮罩，已取消本次截图。请停止录制后重试。".to_string(),
            )?;
        }
        rt.status_toast = Some("截图界面不入画 · 录制状态不变 · Esc 返回".into());
    }
    if record_mode {
        rt.status_toast =
            Some("录屏 · 选择单屏范围，按 Enter 或点击摄像机确认 · Ctrl+A 全屏".into());
    }
    if quick_translate {
        rt.status_toast = Some("框选翻译 · 拖动选择区域，松开即翻译 · Esc 取消".into());
    }
    rt.repaint_all();
    if let Some(e) = rt.render_error.take() {
        drop(rt);
        gpu.trim_memory();
        return Err(e);
    }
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
                    PendingOverlayModal::SaveAs => rt.finish_save_modal(),
                    PendingOverlayModal::PickSourceLang(h) => {
                        if let Some(code) = show_lang_popup(h, SOURCE_LANGUAGES, &rt.source_lang) {
                            rt.source_lang = code;
                            rt.ocr_doc = None;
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
                    PendingOverlayModal::Read(h, bilingual) => {
                        let text = rt
                            .overlay_layouts
                            .iter()
                            .map(|b| {
                                if bilingual && b.original_text != b.translated_text {
                                    format!("{}\n{}", b.original_text, b.translated_text)
                                } else {
                                    b.translated_text.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        crate::win::reader::show(h, &text, bilingual);
                    }
                    PendingOverlayModal::MoreMenu(h) => {
                        rt.handle_more_menu(h);
                    }
                }
                OVERLAY_IN_MODAL.with(|f| f.set(false));
                rt.drain_async_messages();
                if rt.during_recording && crate::record::interrupted() {
                    break;
                }
                if CLOSE_PENDING.with(|f| f.replace(false)) {
                    rt.done = true;
                }
                if !rt.done {
                    let trees = rt.uia_worker.drain_ready_trees();
                    for t in trees {
                        rt.session.apply_window_uia_tree(t.hwnd_raw, t.rects);
                    }
                    rt.drain_async_messages();
                    rt.repaint_all();
                }
                if rt.done {
                    break;
                }
            }
            // 仅在消息派发期间借出运行时，模态对话框和主循环的借用互斥。
            OVERLAY_PTR.with(|p| *p.borrow_mut() = std::ptr::addr_of_mut!(rt).cast());
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                if r.0 == 0 {
                    windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            if rt.during_recording {
                if let Some(control) = recording_control(&msg) {
                    if !crate::record::snapshot_hotkey(msg.wParam.0 as i32) {
                        rt.outcome = control;
                    }
                    break;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if rt.during_recording && crate::record::interrupted() {
                break;
            }
            OVERLAY_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
        }
    }

    OVERLAY_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
    drop(rt.windows);
    drop(rt.uia_worker);
    drop(rt.snapshot);
    drop(rt.cached_mosaiced_sel);
    drop(rt.live_stroke);
    drop(rt.drag_mask);
    if rt.during_recording {
        gpu.trim_graphics();
    } else {
        gpu.trim_memory();
    }

    if let Some(e) = rt.render_error {
        return Err(e);
    }
    Ok(rt.outcome)
}

impl<'a> OverlayRuntime<'a> {
    fn reset_recognition(&mut self) {
        self.source = Default::default();
        self.latest_async_id.cancel();
        self.ocr_doc = None;
        self.ocr_glyphs.clear();
        self.trans_glyphs.clear();
        self.qr_codes.clear();
        self.overlay_layouts.clear();
        self.ocr_mode_active = false;
        self.translate_mode_active = false;
        self.show_translated = false;
        self.ocr_sel_anchor = None;
        self.ocr_sel_head = None;
        self.trans_sel_anchor = None;
        self.trans_sel_head = None;
        self.ocr_dragging = false;
        self.trans_dragging = false;
        self.status_toast = None;
    }

    fn refresh_mosaic_cache_if_needed(&mut self) {
        if self.previous_selection != self.session.selection_px {
            self.guides = Default::default();
            self.previous_selection = self.session.selection_px;
            self.live_stroke = None;
            self.drag_mask = None;
            self.reset_recognition();
            self.cached_mosaiced_sel = None;
            self.cached_mask_sig = 0;
            self.toolbar_origin = None;
            for win in &mut self.windows {
                win.mask_texture = None;
                win.preview_patch_texture = None;
            }
        }
        let sel_opt = self.session.selection_px;
        let has_mosaic = self.annotations.has_masks();
        if has_mosaic {
            if let Some(sel) = sel_opt {
                if self
                    .cached_mosaiced_sel
                    .as_ref()
                    .is_none_or(|(r, _)| *r != sel)
                {
                    if let Ok(cropped) = self.snapshot.crop_virtual_rect(sel) {
                        let m = self.annotations.apply_mosaics_to_image(&cropped);
                        self.cached_mosaiced_sel = Some((sel, m));
                        self.cached_mask_sig = self.annotations.mask_signature();
                    }
                }
            }
        } else {
            self.cached_mosaiced_sel = None;
            self.cached_mask_sig = 0;
            for win in &mut self.windows {
                win.mask_texture = None;
            }
        }
    }

    fn toolbar_host_bounds(&self) -> Option<RectPx> {
        if let Some(origin) = self.toolbar_origin {
            return self
                .snapshot
                .desktop
                .monitor_at(origin)
                .map(|m| m.bounds_px);
        }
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

    /// 矩形马赛克/模糊拖拽时的轻量局部预览贴片：仅裁剪并计算当前拖拽的小矩形，零整选区拷贝与纹理重建。
    /// 纯色遮盖直接由 Direct2D 预览层 `FillRectangle` 绘制，此处零开销跳过。
    fn build_live_rect_patch(
        &self,
        preview: Option<&crate::annotate::AnnotationItem>,
    ) -> Option<LiveMaskPatch> {
        let prev = preview?;
        let sel = self.session.selection_px?;
        let AnnotationKind::MosaicRect { x0, y0, x1, y1 } = prev.kind else {
            return None;
        };
        if prev.style.mosaic_mode == MosaicMode::Solid {
            return None;
        }
        let rect = RectPx::new(
            (x0.min(x1).floor() as i32).clamp(0, sel.width()),
            (y0.min(y1).floor() as i32).clamp(0, sel.height()),
            (x0.max(x1).ceil() as i32).clamp(0, sel.width()),
            (y0.max(y1).ceil() as i32).clamp(0, sel.height()),
        );
        if rect.is_empty() {
            return None;
        }
        let mut patch = match &self.cached_mosaiced_sel {
            Some((r, img)) if *r == sel => img.crop(rect).ok()?,
            _ => {
                let virtual_rect = RectPx::new(
                    sel.left + rect.left,
                    sel.top + rect.top,
                    sel.left + rect.right,
                    sel.top + rect.bottom,
                );
                self.snapshot.crop_virtual_rect(virtual_rect).ok()?
            }
        };
        let local = RectPx::new(0, 0, patch.width as i32, patch.height as i32);
        match prev.style.mosaic_mode {
            MosaicMode::Pixelate => {
                crate::annotate::mosaic::apply_mosaic_rect(
                    &mut patch,
                    local,
                    prev.style.mosaic_block,
                );
            }
            MosaicMode::Blur => {
                crate::annotate::mosaic::apply_blur_rect(
                    &mut patch,
                    local,
                    (prev.style.mosaic_block / 2).max(2),
                );
            }
            MosaicMode::Solid => return None,
        }
        Some(LiveMaskPatch { rect, image: patch })
    }

    /// 通用增量实时笔刷缓冲：统一加速画笔像素化/模糊/纯色以及含马赛克时的局部橡皮擦，每帧仅算新增笔段并返回脏矩形。
    fn update_live_stroke(
        &mut self,
        preview: Option<&crate::annotate::AnnotationItem>,
    ) -> Option<D2D_RECT_U> {
        let sel = self.session.selection_px;
        let stroke_item = preview.filter(|p| match p.kind {
            AnnotationKind::MosaicBrush { .. } => true,
            AnnotationKind::EraserStroke { .. } => self.annotations.has_masks(),
            _ => false,
        });
        let Some(item) = stroke_item else {
            if self.live_stroke.take().is_some() {
                for win in &mut self.windows {
                    win.mask_texture = None;
                }
            }
            return None;
        };
        let sel = sel?;
        let (tool, points, radius) = match &item.kind {
            AnnotationKind::MosaicBrush { points, radius } => {
                (AnnotationTool::Mosaic, points.as_slice(), *radius)
            }
            AnnotationKind::EraserStroke { points, radius } => {
                (AnnotationTool::Eraser, points.as_slice(), *radius)
            }
            _ => return None,
        };
        if points.is_empty() {
            return None;
        }
        let need_reset = self.live_stroke.as_ref().is_none_or(|buf| {
            buf.processed_points > points.len()
                || buf.tool != tool
                || (tool == AnnotationTool::Mosaic && buf.style != item.style)
                || buf.image.width != sel.width() as u32
                || buf.image.height != sel.height() as u32
        });
        if need_reset {
            let committed = match &self.cached_mosaiced_sel {
                Some((r, img)) if *r == sel => img.clone(),
                _ => self.snapshot.crop_virtual_rect(sel).ok()?,
            };
            let base = match tool {
                AnnotationTool::Eraser => Some(self.snapshot.crop_virtual_rect(sel).ok()?),
                AnnotationTool::Mosaic if item.style.mosaic_mode == MosaicMode::Blur => {
                    Some(committed.clone())
                }
                _ => None,
            };
            let had_prev_stroke = self.live_stroke.is_some();
            self.live_stroke = Some(LiveStrokeBuffer {
                base,
                image: committed,
                processed_points: 0,
                visited_blocks: Vec::new(),
                style: item.style,
                tool,
            });
            // 仅当选区之前无复用纹理，或正在重置已有笔刷缓存时，才重建 mask_texture 避免残留旧临时像素。
            if self.cached_mosaiced_sel.is_none() || had_prev_stroke {
                for win in &mut self.windows {
                    win.mask_texture = None;
                }
            }
        }
        let buf = self.live_stroke.as_mut()?;
        if buf.processed_points == points.len() {
            return None;
        }
        let added = &points[buf.processed_points.saturating_sub(1)..];
        buf.processed_points = points.len();
        let dirty_px = match tool {
            AnnotationTool::Mosaic => match buf.style.mosaic_mode {
                MosaicMode::Solid => {
                    crate::annotate::mosaic::apply_solid_stroke(
                        &mut buf.image,
                        added,
                        radius,
                        buf.style.r,
                        buf.style.g,
                        buf.style.b,
                    );
                    crate::annotate::mosaic::stroke_dirty_rect(
                        buf.image.width,
                        buf.image.height,
                        added,
                        radius.max(3.0),
                    )
                }
                MosaicMode::Pixelate => crate::annotate::mosaic::apply_mosaic_stroke_incremental(
                    &mut buf.image,
                    added,
                    radius,
                    buf.style.mosaic_block,
                    &mut buf.visited_blocks,
                ),
                MosaicMode::Blur => {
                    let base = buf.base.as_ref()?;
                    crate::annotate::mosaic::apply_blur_stroke_from_base(
                        &mut buf.image,
                        base,
                        added,
                        radius,
                        (buf.style.mosaic_block / 2).max(2),
                    )
                }
            },
            AnnotationTool::Eraser => {
                let base = buf.base.as_ref()?;
                crate::annotate::mosaic::restore_from_base_stroke(
                    &mut buf.image,
                    base,
                    added,
                    radius,
                );
                crate::annotate::mosaic::stroke_dirty_rect(
                    buf.image.width,
                    buf.image.height,
                    added,
                    radius.max(2.0),
                )
            }
            _ => None,
        }?;
        rect_px_to_d2d_u(dirty_px, buf.image.width, buf.image.height)
    }

    /// 将当前增量实时笔刷缓冲直接转正为已提交缓存，避免松手瞬间全选区重算与 GPU 纹理重建。
    fn commit_live_stroke_to_cache(&mut self, sel: RectPx) -> bool {
        let Some(buf) = self.live_stroke.take() else {
            return false;
        };
        if buf.image.width != sel.width() as u32 || buf.image.height != sel.height() as u32 {
            return false;
        }
        let sig = self.annotations.mask_signature();
        self.cached_mask_sig = sig;
        self.reset_recognition();
        self.cached_mosaiced_sel = Some((sel, buf.image));
        true
    }

    /// 将刚刚提交的单条 `MosaicRect` 增量写入已有缓存与 GPU 纹理，避免松手瞬间重算历史打码。
    fn commit_latest_mask_rect_to_cache(
        &mut self,
        sel: RectPx,
        item: &crate::annotate::AnnotationItem,
    ) -> bool {
        if !matches!(item.kind, AnnotationKind::MosaicRect { .. }) {
            return false;
        }
        let Some((cached_sel, ref mut cached_img)) = self.cached_mosaiced_sel else {
            return false;
        };
        if cached_sel != sel {
            return false;
        }
        let dummy_base = BgraImage {
            width: 0,
            height: 0,
            pixels: Vec::new(),
        };
        AnnotationDoc::apply_mask_item_to_image(item, &dummy_base, cached_img);
        if let Some(rc) =
            AnnotationDoc::mask_item_rect_px(item, cached_img.width, cached_img.height)
        {
            if let Some(area) = rect_px_to_d2d_u(rc, cached_img.width, cached_img.height) {
                upload_dirty_rect_to_textures(&mut self.windows, cached_img, area);
            }
        }
        self.cached_mask_sig = self.annotations.mask_signature();
        self.reset_recognition();
        true
    }

    /// 在拖动/缩放已有马赛克前准备基准层，避免拖动过程每帧全图重算与纹理销毁。
    fn prepare_drag_mask_session(&mut self, item_id: u64) {
        let Some(sel) = self.session.selection_px else {
            return;
        };
        let is_mask = self
            .annotations
            .get_item(item_id)
            .is_some_and(AnnotationDoc::is_mask_item);
        if !is_mask {
            self.drag_mask = None;
            return;
        }
        if self
            .drag_mask
            .as_ref()
            .is_some_and(|s| s.item_id == item_id && s.sel == sel)
        {
            return;
        }
        self.refresh_mosaic_cache_if_needed();
        let Ok(raw_base) = self.snapshot.crop_virtual_rect(sel) else {
            return;
        };
        let last_rect = self
            .annotations
            .get_item(item_id)
            .and_then(|it| AnnotationDoc::mask_item_rect_px(it, raw_base.width, raw_base.height));
        let (before_item, Some(item_index)) =
            self.annotations.apply_masks_before(&raw_base, item_id)
        else {
            return;
        };
        let has_following_mask_ops = self.annotations.items[item_index + 1..].iter().any(|it| {
            AnnotationDoc::is_mask_item(it)
                || matches!(it.kind, AnnotationKind::EraserStroke { .. })
        });
        let needs_raw_base = self.annotations.items[item_index + 1..]
            .iter()
            .any(|it| matches!(it.kind, AnnotationKind::EraserStroke { .. }));
        self.drag_mask = Some(DragMaskSession {
            item_id,
            item_index,
            sel,
            raw_base: needs_raw_base.then_some(raw_base),
            before_item,
            last_rect,
            has_following_mask_ops,
        });
    }

    /// 拖动/缩放已有马赛克图元时，仅在旧新矩形并集的脏区内还原与重绘并局部刷入 GPU 纹理。
    fn update_dragged_mask_or_invalidate(&mut self, item_id: u64) {
        let Some(item) = self.annotations.get_item(item_id) else {
            self.invalidate_mosaic_cache();
            return;
        };
        if !AnnotationDoc::is_mask_item(item) {
            return;
        }
        let Some(mut sess) = self.drag_mask.take() else {
            self.invalidate_mosaic_cache();
            return;
        };
        let updated = if let Some((cached_sel, ref mut cached_img)) = self.cached_mosaiced_sel {
            if cached_sel == sess.sel && sess.item_id == item_id {
                let cur_rect =
                    AnnotationDoc::mask_item_rect_px(item, cached_img.width, cached_img.height);
                let dirty = union_opt_rect(sess.last_rect, cur_rect);
                sess.last_rect = cur_rect;
                if let Some(dirty_rc) = dirty {
                    if !sess.has_following_mask_ops {
                        copy_rect_pixels(&sess.before_item, cached_img, dirty_rc);
                        let dummy_base = BgraImage {
                            width: 0,
                            height: 0,
                            pixels: Vec::new(),
                        };
                        AnnotationDoc::apply_mask_item_to_image(item, &dummy_base, cached_img);
                        if let Some(area) =
                            rect_px_to_d2d_u(dirty_rc, cached_img.width, cached_img.height)
                        {
                            upload_dirty_rect_to_textures(&mut self.windows, cached_img, area);
                        }
                    } else {
                        // 存在后续打码/橡皮擦层时，先将所有相交后续项的外接矩形并入还原脏区，避免对模糊层重复叠加模糊。
                        let mut expanded = dirty_rc;
                        let mut affected_indices = Vec::new();
                        for (rel_idx, later) in
                            self.annotations.items[sess.item_index..].iter().enumerate()
                        {
                            if let Some(rc) = AnnotationDoc::mask_item_rect_px(
                                later,
                                cached_img.width,
                                cached_img.height,
                            ) {
                                if rel_idx == 0 || !rc.intersect(expanded).is_empty() {
                                    expanded = RectPx::new(
                                        expanded.left.min(rc.left),
                                        expanded.top.min(rc.top),
                                        expanded.right.max(rc.right),
                                        expanded.bottom.max(rc.bottom),
                                    );
                                    affected_indices.push(sess.item_index + rel_idx);
                                }
                            }
                        }
                        copy_rect_pixels(&sess.before_item, cached_img, expanded);
                        let empty = BgraImage {
                            width: 0,
                            height: 0,
                            pixels: Vec::new(),
                        };
                        let base_ref = sess.raw_base.as_ref().unwrap_or(&empty);
                        for idx in affected_indices {
                            AnnotationDoc::apply_mask_item_to_image(
                                &self.annotations.items[idx],
                                base_ref,
                                cached_img,
                            );
                        }
                        if let Some(area) =
                            rect_px_to_d2d_u(expanded, cached_img.width, cached_img.height)
                        {
                            upload_dirty_rect_to_textures(&mut self.windows, cached_img, area);
                        }
                    }
                }
                self.cached_mask_sig = self.annotations.mask_signature();
                self.reset_recognition();
                true
            } else {
                false
            }
        } else {
            false
        };
        self.drag_mask = Some(sess);
        if !updated {
            self.invalidate_mosaic_cache();
        }
    }

    fn repaint_one(&mut self, target: HWND) {
        self.repaint(Some(target), false)
    }
    fn repaint_all(&mut self) {
        self.repaint(None, false)
    }
    /// 拖拽标注时仅重绘与当前选区相交的显示器，避免多屏场景下无关副屏白等 VSync 导致帧率砍半。
    fn repaint_selection(&mut self) {
        self.repaint(None, true)
    }
    fn repaint(&mut self, target: Option<HWND>, selection_only: bool) {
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
        let dirty = self.update_live_stroke(preview.as_ref());
        let live_patch = if self.live_stroke.is_some() {
            None
        } else {
            self.build_live_rect_patch(preview.as_ref())
        };
        let ocr_sel_range = match (self.ocr_sel_anchor, self.ocr_sel_head) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        };
        let active_sel_char_count = self
            .current_active_selected_text()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        let trans_sel_range = match (self.trans_sel_anchor, self.trans_sel_head) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        };
        let sel_px_opt = self.session.selection_px;

        for win in &mut self.windows {
            if let Some(area) = dirty {
                if let Some(buf) = &self.live_stroke {
                    upload_dirty_rect_to_single_texture(win, &buf.image, area);
                }
            }
            if target.is_some_and(|t| t != win.hwnd) {
                continue;
            }
            if selection_only {
                if let Some(sel) = sel_px_opt {
                    if sel.intersect(win.monitor.bounds_px).is_empty() {
                        continue;
                    }
                }
            }
            win.hit_buttons.clear();
            let is_host = host_bounds.is_some_and(|b| b == win.monitor.bounds_px);
            if let Err(e) = render_single_monitor_overlay(
                win,
                self.gpu,
                &self.snapshot,
                &self.session,
                &self.annotations,
                self.guides,
                self.active_tool,
                self.active_style,
                preview.as_ref(),
                self.text_edit.as_ref(),
                self.live_stroke
                    .as_ref()
                    .map(|v| &v.image)
                    .or_else(|| self.cached_mosaiced_sel.as_ref().map(|(_, img)| img)),
                live_patch.as_ref(),
                self.hover_btn,
                self.hover_local_px,
                self.ocr_mode_active,
                self.ocr_doc.as_ref(),
                &self.ocr_glyphs,
                ocr_sel_range,
                active_sel_char_count,
                &self.qr_codes,
                self.translate_mode_active,
                self.show_translated,
                &self.overlay_layouts,
                &self.trans_glyphs,
                trans_sel_range,
                &self.source_lang,
                &self.target_lang,
                self.source.label(self.cfg),
                self.status_toast.as_deref(),
                is_host,
                self.toolbar_origin,
            ) {
                self.done = true;
                self.render_error = Some(e);
                return;
            }
        }
    }

    fn invalidate_mosaic_cache(&mut self) {
        let sig = self.annotations.mask_signature();
        if sig == self.cached_mask_sig && self.live_stroke.is_none() && self.drag_mask.is_none() {
            return;
        }
        self.live_stroke = None;
        self.drag_mask = None;
        if sig != self.cached_mask_sig {
            self.cached_mask_sig = sig;
            self.reset_recognition();
            self.cached_mosaiced_sel = None;
            for win in &mut self.windows {
                win.mask_texture = None;
                win.preview_patch_texture = None;
            }
        }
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
        if self.translate_mode_active && self.overlay_layouts.is_empty() {
            return Err("暂无可导出的译图，请等待翻译完成或按 Esc 返回原图".into());
        }
        let (sel, base) = self.selection_base_image()?;
        let show_trans =
            self.translate_mode_active && self.show_translated && !self.overlay_layouts.is_empty();
        if !show_trans && self.annotations.is_empty() {
            return Ok((sel, base));
        }
        if !show_trans {
            return Ok((
                sel,
                bake_annotations_only(self.gpu, &base, &self.annotations)?,
            ));
        }
        let baked = bake_document_to_bgra(self.gpu, &base, &self.annotations, |dc| {
            draw_translation_overlay_d2d(dc, &self.gpu.dwrite_factory, &self.overlay_layouts, &[]);
        })?;
        Ok((sel, baked))
    }

    fn commit_active_text_edit(&mut self) {
        let Some(edit) = self.text_edit.take() else {
            return;
        };
        let txt = edit.input.text.trim().to_string();
        if let Some(existing_id) = edit.editing_existing_id {
            if let Some(item) = self.annotations.get_item_mut(existing_id) {
                item.style = self.active_style;
                if let AnnotationKind::Text { with_backdrop, .. } = &mut item.kind {
                    *with_backdrop = self.active_style.text_backdrop;
                }
            }
            self.annotations.update_text_item(existing_id, txt);
        } else if !txt.is_empty() {
            self.annotations.push_item(
                self.active_style,
                AnnotationKind::Text {
                    x: edit.pos_local_px.0,
                    y: edit.pos_local_px.1,
                    text: txt,
                    with_backdrop: self.active_style.text_backdrop,
                },
            );
        }
        self.session.has_annotations = !self.annotations.is_empty();
    }

    fn finish_copy(&mut self) {
        self.commit_active_text_edit();
        match self.bake_final_selection_image() {
            Err(e) => {
                self.status_toast = Some(e);
                self.repaint_all();
            }
            Ok((sel, baked)) => {
                if let Err(e) = copy_owned_image(self.primary_hwnd, baked) {
                    self.status_toast = Some(e);
                    self.repaint_all();
                    return;
                }
                self.outcome = OverlayOutcome::CopiedImage {
                    last_selection: sel,
                };
                self.done = true;
            }
        }
    }

    /// 左键点下载图标：直接一键保存到默认 D 盘 / 项目目录 `captures\`，零多余弹窗。
    fn finish_quick_save(&mut self) {
        self.commit_active_text_edit();
        let (sel, baked) = match self.bake_final_selection_image() {
            Ok(v) => v,
            Err(e) => {
                self.status_toast = Some(e);
                self.repaint_all();
                return;
            }
        };
        let save_dir = resolve_default_save_dir(&self.cfg.last_save_dir);
        match crate::win::clipboard::encode_png_wic(&baked)
            .and_then(|bytes| crate::config::save_new_png(&save_dir, &bytes))
        {
            Ok(path) => {
                self.outcome = OverlayOutcome::SavedImage {
                    last_selection: sel,
                    saved_dir: None,
                    saved_path: Some(path),
                };
                self.done = true;
            }
            Err(e) => {
                self.status_toast = Some(e);
                self.repaint_all();
            }
        }
    }

    fn finish_save_modal(&mut self) {
        self.commit_active_text_edit();
        let result = self.bake_final_selection_image();
        if let Ok((sel, baked)) = result {
            let def_dir = resolve_default_save_dir(&self.cfg.last_save_dir);
            let _ = std::fs::create_dir_all(&def_dir);
            if let Some(path) =
                show_save_image_dialog(self.primary_hwnd, Some(def_dir.as_path()), "LumiPin.png")
            {
                if let Err(e) = save_image_wic(&baked, &path) {
                    self.status_toast = Some(e);
                    self.repaint_all();
                } else {
                    let saved_dir = path.parent().map(|p| p.to_path_buf());
                    self.outcome = OverlayOutcome::SavedImage {
                        last_selection: sel,
                        saved_dir,
                        saved_path: Some(path),
                    };
                    self.done = true;
                }
            }
        } else if let Err(error) = result {
            self.status_toast = Some(error);
            self.repaint_all();
        }
    }

    fn request_save_as(&mut self) {
        self.pending_modal = Some(PendingOverlayModal::SaveAs);
    }

    fn handle_more_menu(&mut self, hwnd: HWND) {
        let save_dir = resolve_default_save_dir(&self.cfg.last_save_dir);
        let cmd = unsafe {
            let Ok(hmenu) = CreatePopupMenu() else {
                return;
            };
            let m_save_as = to_wide_null("另存为 PNG...\tCtrl+S");
            let m_open_dir = to_wide_null(&format!("打开默认保存目录 ({})", save_dir.display()));
            let m_settings = to_wide_null("打开 LumiPin 设置中心...");
            let m_exit = to_wide_null("退出 LumiPin 后台");
            let _ = AppendMenuW(hmenu, MF_STRING, 201, PCWSTR(m_save_as.as_ptr()));
            let _ = AppendMenuW(hmenu, MF_STRING, 202, PCWSTR(m_open_dir.as_ptr()));
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(hmenu, MF_STRING, 203, PCWSTR(m_settings.as_ptr()));
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(hmenu, MF_STRING, 204, PCWSTR(m_exit.as_ptr()));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let c = TrackPopupMenuEx(
                hmenu,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN).0,
                pt.x,
                pt.y,
                hwnd,
                None,
            )
            .0;
            let _ = DestroyMenu(hmenu);
            c
        };
        match cmd {
            201 => self.finish_save_modal(),
            202 => {
                let _ = std::fs::create_dir_all(&save_dir);
                let op = to_wide_null("open");
                let dir_w = to_wide_null(&save_dir.to_string_lossy());
                unsafe {
                    ShellExecuteW(
                        hwnd,
                        PCWSTR(op.as_ptr()),
                        PCWSTR(dir_w.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOW,
                    );
                }
            }
            203 => {
                self.outcome = OverlayOutcome::OpenSettings;
                self.done = true;
            }
            204 => {
                self.outcome = OverlayOutcome::ExitApp;
                self.done = true;
            }
            _ => {}
        }
    }

    fn finish_pin(&mut self) {
        self.commit_active_text_edit();
        if let Ok((sel, base)) = self.selection_base_image() {
            self.outcome = OverlayOutcome::PinSelection {
                last_selection: sel,
                image: base,
                screen_pos_px: PointPx::new(sel.left, sel.top),
                annotations: Box::new(std::mem::take(&mut self.annotations)),
                layouts: std::mem::take(&mut self.overlay_layouts),
                show_translated: self.translate_mode_active && self.show_translated,
                ocr_doc: self.ocr_doc.take(),
                translation: (
                    self.source,
                    self.source_lang.clone(),
                    self.target_lang.clone(),
                ),
            };
            self.done = true;
        }
    }

    fn handle_toolbar_button(&mut self, btn: ToolbarBtn, hwnd: HWND) {
        match btn {
            ToolbarBtn::Grip => {}
            ToolbarBtn::Tool(tool) => {
                self.commit_active_text_edit();
                if self.ocr_mode_active
                    || (self.translate_mode_active
                        && matches!(tool, AnnotationTool::Mosaic | AnnotationTool::Eraser))
                {
                    self.reset_recognition();
                }
                self.annotations.selected_id = None;
                if self.active_tool == Some(tool) {
                    self.active_tool = None;
                } else {
                    self.active_tool = Some(tool);
                }
                self.repaint_all();
            }
            ToolbarBtn::Record | ToolbarBtn::ScrollCapture if self.during_recording => {
                self.status_toast =
                    Some("正在录屏，可普通截图。结束录屏后再使用长截图或新建录屏。".into());
                self.repaint_all();
            }
            ToolbarBtn::Record => {
                if self.annotations.has_masks() {
                    self.status_toast =
                        Some("截图遮盖不会跟随录屏，请先处理敏感信息并重新框选".into());
                } else if let Some(sel) = self.session.selection_px {
                    match crate::record::region(sel, &self.session.desktop.monitors) {
                        Ok((region_px, _)) => {
                            self.outcome = OverlayOutcome::StartRecording { region_px };
                            self.done = true;
                            return;
                        }
                        Err(e) => self.status_toast = Some(e),
                    }
                }
                self.repaint_all();
            }
            ToolbarBtn::ScrollCapture => {
                if self.annotations.has_masks() {
                    self.status_toast =
                        Some("滚动截图会重新抓取屏幕，无法继承打码。请先保存当前选区".into());
                    self.repaint_all();
                    return;
                }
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
            ToolbarBtn::QuickSave => self.finish_quick_save(),
            ToolbarBtn::Cancel => {
                self.outcome = OverlayOutcome::Cancelled;
                self.done = true;
            }
            ToolbarBtn::ConfirmCopy => self.finish_copy(),
            ToolbarBtn::MoreMenu => {
                self.pending_modal = Some(PendingOverlayModal::MoreMenu(hwnd));
            }
            ToolbarBtn::ColorPreset(idx) => {
                if let Some(&(r, g, b)) = PRESET_COLORS.get(idx) {
                    self.active_style.r = r;
                    self.active_style.g = g;
                    self.active_style.b = b;
                    if self.annotations.selected_id.is_some() {
                        self.annotations.update_selected_style(self.active_style);
                        self.invalidate_mosaic_cache();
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
                self.active_style.mosaic_block = match lv {
                    0 => 6,
                    2 => 18,
                    _ => 11,
                };
                if self.annotations.selected_id.is_some() {
                    self.annotations.update_selected_style(self.active_style);
                    self.invalidate_mosaic_cache();
                }
                self.repaint_all();
            }
            ToolbarBtn::ToggleFill => {
                self.active_style.filled = !self.active_style.filled;
                if self.annotations.selected_id.is_some() {
                    self.annotations.update_selected_style(self.active_style);
                }
                self.repaint_all();
            }
            ToolbarBtn::SetMosaicMode(mode) => {
                self.active_style.mosaic_mode = mode;
                // 切到纯色安全打码时，若仍停在默认警示红，可选用沉稳深墨或保留用户已选色。
                if mode == MosaicMode::Solid
                    && (
                        self.active_style.r,
                        self.active_style.g,
                        self.active_style.b,
                    ) == (239, 68, 68)
                {
                    self.active_style.r = 15;
                    self.active_style.g = 23;
                    self.active_style.b = 42;
                }
                if self.annotations.selected_id.is_some() {
                    self.annotations.update_selected_style(self.active_style);
                    self.invalidate_mosaic_cache();
                }
                self.repaint_all();
            }
            ToolbarBtn::ToggleMosaicBrush => {
                self.active_style.mosaic_brush = !self.active_style.mosaic_brush;
                self.repaint_all();
            }
            ToolbarBtn::FontSizeDelta(delta) => {
                let next = (self.active_style.font_size + delta as f32).clamp(12.0, 120.0);
                self.active_style.font_size = next;
                if let Some(updated) = self.annotations.adjust_selected_font_size(delta as f32) {
                    self.active_style.font_size = updated;
                }
                self.repaint_all();
            }
            ToolbarBtn::ToggleTextBackdrop => {
                self.active_style.text_backdrop = !self.active_style.text_backdrop;
                if let Some(sel_id) = self.annotations.selected_id {
                    if let Some(item) = self.annotations.get_item(sel_id) {
                        if matches!(item.kind, AnnotationKind::Text { .. }) {
                            self.annotations.begin_edit_snapshot();
                            if let Some(it) = self.annotations.get_item_mut(sel_id) {
                                it.style.text_backdrop = self.active_style.text_backdrop;
                                if let AnnotationKind::Text { with_backdrop, .. } = &mut it.kind {
                                    *with_backdrop = self.active_style.text_backdrop;
                                }
                            }
                        }
                    }
                }
                self.repaint_all();
            }
            ToolbarBtn::EraserSize(lv) => {
                self.active_style.eraser_radius = match lv {
                    0 => 8.0,
                    2 => 28.0,
                    _ => 16.0,
                };
                self.repaint_all();
            }
            ToolbarBtn::PickSourceLang => {
                self.pending_modal = Some(PendingOverlayModal::PickSourceLang(hwnd));
            }
            ToolbarBtn::ReadTranslation => {
                if !self.overlay_layouts.is_empty() {
                    self.pending_modal = Some(PendingOverlayModal::Read(hwnd, true));
                }
            }
            ToolbarBtn::SwitchSource => {
                self.source.toggle(self.cfg);
                self.trigger_in_place_translate();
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
            ToolbarBtn::CopyTranslationImage => self.finish_copy(),
            ToolbarBtn::SaveTranslationImage => self.request_save_as(),
            ToolbarBtn::CopySelectedText => {
                if let Some(txt) = self.current_active_selected_text() {
                    let cnt = txt.chars().count();
                    self.status_toast = Some(
                        copy_text_to_clipboard(self.primary_hwnd, &txt)
                            .map_or_else(|e| e, |_| format!("已复制划选文字（{cnt} 字）")),
                    );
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
                    self.status_toast = Some(
                        copy_text_to_clipboard(self.primary_hwnd, &text)
                            .map_or_else(|e| e, |_| "已复制全部文本到剪贴板".to_string()),
                    );
                    self.repaint_all();
                }
            }
            ToolbarBtn::CopyQr(i) => {
                if let Some(qr) = self.qr_codes.get(i) {
                    self.status_toast = Some(
                        copy_text_to_clipboard(self.primary_hwnd, &qr.content)
                            .map_or_else(|e| e, |_| "已复制二维码内容".to_string()),
                    );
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
    ticket: &crate::win::jobs::Ticket,
) -> Result<OcrDocument, String> {
    crate::ocr::recognize_with_config(
        img,
        source_lang,
        cfg,
        Arc::new(CurrentTransport(ticket.clone())),
    )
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
                let snapped =
                    (angle / (std::f32::consts::FRAC_PI_4)).round() * std::f32::consts::FRAC_PI_4;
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
        AnnotationTool::Eraser => AnnotationKind::EraserStroke {
            points: points.to_vec(),
            radius: style.eraser_radius,
        },
        _ => return None,
    };
    Some(crate::annotate::AnnotationItem { id: 0, style, kind })
}

fn rect_px_to_d2d_u(rect: RectPx, width: u32, height: u32) -> Option<D2D_RECT_U> {
    let left = rect.left.clamp(0, width as i32) as u32;
    let top = rect.top.clamp(0, height as i32) as u32;
    let right = rect.right.clamp(0, width as i32) as u32;
    let bottom = rect.bottom.clamp(0, height as i32) as u32;
    (left < right && top < bottom).then_some(D2D_RECT_U {
        left,
        top,
        right,
        bottom,
    })
}

fn union_opt_rect(a: Option<RectPx>, b: Option<RectPx>) -> Option<RectPx> {
    match (a, b) {
        (Some(ra), Some(rb)) => Some(RectPx::new(
            ra.left.min(rb.left),
            ra.top.min(rb.top),
            ra.right.max(rb.right),
            ra.bottom.max(rb.bottom),
        )),
        (Some(r), None) | (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

fn copy_rect_pixels(src: &BgraImage, dst: &mut BgraImage, rect: RectPx) {
    if src.width != dst.width || src.height != dst.height {
        return;
    }
    let x0 = rect.left.clamp(0, dst.width as i32) as usize;
    let y0 = rect.top.clamp(0, dst.height as i32) as usize;
    let x1 = rect.right.clamp(0, dst.width as i32) as usize;
    let y1 = rect.bottom.clamp(0, dst.height as i32) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let stride = dst.width as usize * 4;
    let row_bytes = (x1 - x0) * 4;
    for y in y0..y1 {
        let off = y * stride + x0 * 4;
        dst.pixels[off..off + row_bytes].copy_from_slice(&src.pixels[off..off + row_bytes]);
    }
}

fn upload_dirty_rect_to_single_texture(
    win: &mut MonitorOverlayWindow,
    img: &BgraImage,
    area: D2D_RECT_U,
) {
    let Some(tex) = win.mask_texture.as_ref() else {
        return;
    };
    let offset = (area.top as usize * img.width as usize + area.left as usize) * 4;
    if unsafe {
        tex.CopyFromMemory(
            Some(&area),
            img.pixels[offset..].as_ptr().cast(),
            img.width * 4,
        )
    }
    .is_err()
    {
        win.mask_texture = None;
    }
}

fn upload_dirty_rect_to_textures(
    windows: &mut [MonitorOverlayWindow],
    img: &BgraImage,
    area: D2D_RECT_U,
) {
    for win in windows {
        upload_dirty_rect_to_single_texture(win, img, area);
    }
}

mod recognition;
mod render;
use render::*;

mod toolbar_view;
use toolbar_view::*;

fn exact_rect(sel: RectPx, bounds: RectPx, input: &str) -> Option<RectPx> {
    let (w, h) = input.split_once('×')?;
    let w = w.parse::<i32>().ok()?;
    let h = h.parse::<i32>().ok()?;
    if !(2..=bounds.width()).contains(&w) || !(2..=bounds.height()).contains(&h) {
        return None;
    }
    let x = sel.left.clamp(bounds.left, bounds.right - w);
    let y = sel.top.clamp(bounds.top, bounds.bottom - h);
    Some(RectPx::new(x, y, x + w, y + h))
}
#[test]
fn exact_selection_keeps_size_on_negative_screen() {
    let b = RectPx::new(-1280, 0, 0, 720);
    assert_eq!(
        exact_rect(RectPx::new(-10, 710, 0, 720), b, "800×600"),
        Some(RectPx::new(-800, 120, 0, 720))
    );
    assert!(exact_rect(b, b, "1920×1080").is_none());
}
mod input;
use input::*;

#[test]
fn recording_hotkeys_only_interrupt_active_snapshot() {
    use crate::win::hotkey::{HOTKEY_ID_CAPTURE, HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD};
    use windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY;
    let mut msg = MSG {
        message: WM_HOTKEY,
        wParam: WPARAM(HOTKEY_ID_RECORD as usize),
        ..Default::default()
    };
    assert!(matches!(
        recording_control(&msg),
        Some(OverlayOutcome::RecordingControl { pause: false })
    ));
    msg.wParam = WPARAM(HOTKEY_ID_PAUSE as usize);
    assert!(matches!(
        recording_control(&msg),
        Some(OverlayOutcome::RecordingControl { pause: true })
    ));
    msg.wParam = WPARAM(HOTKEY_ID_CAPTURE as usize);
    assert!(recording_control(&msg).is_none());
    msg.message = 0;
    msg.wParam = WPARAM(HOTKEY_ID_RECORD as usize);
    assert!(recording_control(&msg).is_none());
}

#[test]
#[ignore = "使用隐藏的 Win32 截图窗口和合成图像"]
fn native_overlay_grip_and_cancellation() {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_CLOSE};
    let b = RectPx::new(-1400, 0, 0, 800);
    let mon = MonitorInfo {
        bounds_px: b,
        work_area_px: b,
        dpi: 120,
        is_primary: true,
    };
    let snap = DesktopSnapshot {
        desktop: crate::coords::VirtualDesktop::from_monitors(vec![mon]),
        image: BgraImage::new_solid(1400, 800, 100, 150, 200, 255),
    };
    let cfg = AppConfig {
        translate_engine: crate::config::TranslateEngineKind::OpenAiCompat,
        translate_fallback_to_free: false,
        ..AppConfig::default()
    };
    let gpu = SharedGpu::new().unwrap();
    let mut rt = prepare_overlay(&gpu, &cfg, snap, vec![], vec![]).unwrap();
    let selection = RectPx::new(-1150, 50, -450, 470);
    rt.session.selection_px = Some(selection);
    rt.session.phase = CapturePhase::Selected;
    rt.repaint_all();
    assert!(rt.render_error.is_none(), "{:?}", rt.render_error);
    let grip = |rt: &OverlayRuntime| {
        rt.windows[0]
            .hit_buttons
            .iter()
            .find(|(_, b)| *b == ToolbarBtn::Grip)
            .unwrap()
            .0
    };
    // 导出仅包含选区像素，切换原图后应逐字节恢复。
    rt.translate_mode_active = true;
    assert!(rt.bake_final_selection_image().is_err());
    let (_, original) = rt.selection_base_image().unwrap();
    let block = crate::ocr::OcrBlock {
        id: 0,
        rect_px: RectPx::new(30, 50, 300, 74),
        text: "Source".into(),
        line_indices: vec![0],
    };
    rt.overlay_layouts = layout_translation_overlay(&original, &[block], &["导出测试".into()]);
    rt.show_translated = true;
    rt.repaint_all();
    for btn in [
        ToolbarBtn::CopyTranslationImage,
        ToolbarBtn::SwitchSource,
        ToolbarBtn::ReadTranslation,
        ToolbarBtn::SaveTranslationImage,
    ] {
        assert!(rt.windows[0].hit_buttons.iter().any(|(_, b)| *b == btn));
    }
    let (_, baked) = rt.bake_final_selection_image().unwrap();
    assert_eq!((baked.width, baked.height), (700, 420));
    assert!(baked.pixels != original.pixels);
    let png = crate::win::clipboard::encode_png_wic(&baked).unwrap();
    let decoded = crate::win::clipboard::decode_image_wic(&png).unwrap();
    assert!(decoded.pixels == baked.pixels);
    rt.show_translated = false;
    assert!(rt.bake_final_selection_image().unwrap().1.pixels == original.pixels);
    rt.reset_recognition();
    rt.repaint_all();
    let start = grip(&rt);
    let x = (start.left * 1.25).round() as i32 + 7;
    let y = (start.top * 1.25).round() as i32 + 8;
    let event = |rt: &mut OverlayRuntime, msg, x: i32, y: i32| {
        let h = rt.primary_hwnd;
        OVERLAY_PTR.with(|p| p.replace(std::ptr::from_mut(rt).cast()));
        unsafe {
            SendMessageW(h, msg, WPARAM(0), LPARAM(((y << 16) | x) as isize));
        }
        OVERLAY_PTR.with(|p| p.replace(std::ptr::null_mut()));
    };
    event(&mut rt, WM_LBUTTONDOWN, x, y);
    assert!(rt.grip_offset.is_some());
    event(&mut rt, WM_MOUSEMOVE, x + 30, y - 125);
    event(&mut rt, WM_LBUTTONUP, x + 30, y - 125);
    assert!(rt.grip_offset.is_none());
    assert_eq!(rt.session.selection_px, Some(selection));
    assert!((grip(&rt).top - start.top + 100.).abs() < 1.);
    // 从空白合成图触发一次快捷翻译，禁用网络回退，并验证选区刷新不会取消翻译状态。
    rt.session.phase = CapturePhase::HoverDetect;
    rt.session.selection_px = None;
    rt.quick_translate = true;
    rt.repaint_all();
    event(&mut rt, WM_LBUTTONDOWN, 250, 50);
    event(&mut rt, WM_LBUTTONUP, 950, 470);
    assert_eq!(rt.session.selection_px, Some(selection));
    assert!(rt.translate_mode_active && !rt.quick_translate);
    rt.reset_recognition();
    rt.active_style.mosaic_mode = MosaicMode::Solid;
    rt.active_style.mosaic_brush = true;
    rt.active_tool = Some(AnnotationTool::Mosaic);
    rt.dragging_new_anno = true;
    rt.anno_points.push((48., 55.));
    rt.repaint_all();
    for pt in [(75., 55.), (75., 90.), (0., 0.)] {
        rt.anno_points.push(pt);
        rt.repaint_all();
    }
    let preview = build_preview_item(
        rt.active_tool,
        rt.active_style,
        (48., 55.),
        (0., 0.),
        &rt.anno_points,
        false,
    )
    .unwrap();
    let (_, base) = rt.selection_base_image().unwrap();
    let expected = rt.annotations.masked_preview(&base, Some(&preview));
    assert!(rt.live_stroke.as_ref().unwrap().image.pixels == expected.pixels);
    rt.dragging_new_anno = false;
    rt.repaint_all();
    assert!(rt.live_stroke.is_none());
    let old = rt.latest_async_id.next();
    rt.translate_mode_active = true;
    rt.show_translated = true;
    rt.session.selection_px = Some(RectPx::new(-1100, 50, -450, 470));
    rt.repaint_all();
    assert!(!old.valid() && !rt.translate_mode_active && !rt.show_translated);
    event(&mut rt, WM_CLOSE, 0, 0);
    assert!(rt.done);
}
#[test]
#[ignore = "仅在 Windows 图形桌面串行运行，使用合成桌面快照"]
fn native_window_resources() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS, GR_USEROBJECTS,
    };
    let counts = || unsafe {
        (
            GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS),
            GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS),
        )
    };
    let gpu = SharedGpu::new().unwrap();
    let cfg = AppConfig::default();
    let monitor = |x| {
        let b = RectPx::new(x, 0, x + 1280, 720);
        MonitorInfo {
            bounds_px: b,
            work_area_px: b,
            dpi: 96,
            is_primary: x == 0,
        }
    };
    let one = |fail: bool| {
        let mut monitors = vec![monitor(0)];
        if fail {
            monitors.push(monitor(1280));
        }
        // 故意让第二屏超出缓冲区以验证中途失败的窗口托管。
        let snap = DesktopSnapshot {
            desktop: crate::coords::VirtualDesktop::from_monitors(monitors),
            image: BgraImage::new_solid(1280, 720, 1, 2, 3, 255),
        };
        let start = std::time::Instant::now();
        let result = prepare_overlay(&gpu, &cfg, snap, vec![], vec![]);
        if fail {
            assert!(result.is_err());
            return 0.;
        }
        let mut rt = result.unwrap();
        rt.repaint_all();
        assert!(rt.render_error.is_none());
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        drop(rt);
        elapsed
    };
    one(false);
    one(true);
    std::thread::sleep(std::time::Duration::from_millis(150));
    let before = counts();
    let mut times = Vec::new();
    for _ in 0..20 {
        times.push(one(false));
        one(true);
    }
    gpu.trim_memory();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let after = counts();
    times.sort_by(f64::total_cmp);
    println!(
        "合成快照到隐藏窗口提交 P50 {:.2} ms，P95 {:.2} ms，USER/GDI {before:?} → {after:?}",
        times[9], times[18]
    );
    assert!(after.0 <= before.0 + 2 && after.1 <= before.1 + 2);
}

#[cfg(test)]
mod live_translation;

mod alignment;
