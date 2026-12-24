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
    copy_image_to_clipboard, copy_text_to_clipboard, save_image_wic, show_save_image_dialog,
    BgraImage,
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

    fn current_ocr_selected_text(&self) -> Option<String> {
        let (a, b) = (self.ocr_sel_anchor?, self.ocr_sel_head?);
        let txt = extract_selected_text(&self.ocr_glyphs, a, b);
        if txt.is_empty() {
            None
        } else {
            Some(txt)
        }
    }

    fn current_trans_selected_text(&self) -> Option<String> {
        let (a, b) = (self.trans_sel_anchor?, self.trans_sel_head?);
        let txt = extract_selected_text(&self.trans_glyphs, a, b);
        if txt.is_empty() {
            None
        } else {
            Some(txt)
        }
    }

    /// 所见即所得返回当前可见文字层（译图态划选译文 / 原图或 OCR 态划选原文）的选中文本。
    fn current_active_selected_text(&self) -> Option<String> {
        if self.translate_mode_active && self.show_translated {
            self.current_trans_selected_text()
        } else if self.ocr_mode_active || (self.translate_mode_active && !self.show_translated) {
            self.current_ocr_selected_text()
        } else {
            None
        }
    }

    fn trigger_ocr_and_qr(&mut self) {
        let Ok((_, base)) = self.selection_base_image() else {
            return;
        };
        let img = if self.annotations.has_masks() {
            self.annotations.apply_mosaics_to_image(&base)
        } else {
            base
        };
        self.reset_recognition();
        self.commit_active_text_edit();
        self.active_tool = None;
        self.ocr_mode_active = true;
        self.translate_mode_active = false;
        self.show_translated = false;
        self.ocr_glyphs.clear();
        self.ocr_sel_anchor = None;
        self.ocr_sel_head = None;
        self.ocr_dragging = false;
        self.status_toast = Some("正在识别文字与二维码...".to_string());
        self.repaint_all();

        let ticket = self.latest_async_id.next();
        let rid = ticket.1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.cfg.clone();
        let src_lang = self.source_lang.clone();

        if let Err(e) = OCR.latest(&ticket.clone(), move || {
            if !ticket.valid() {
                return;
            }
            let qrs = detect_qr_codes(&img);
            if !ticket.valid() {
                return;
            }
            let ocr = run_configured_ocr(&img, &src_lang, &cfg, &ticket);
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
        }) {
            self.status_toast = Some(e);
            self.repaint_all();
        }
    }

    fn trigger_in_place_translate(&mut self) {
        self.translate_region(None);
    }
    fn translate_region(&mut self, block: Option<usize>) {
        let Ok((_, base)) = self.selection_base_image() else {
            return;
        };
        let img = if self.annotations.has_masks() {
            self.annotations.apply_mosaics_to_image(&base)
        } else {
            base
        };
        let previous = self.overlay_layouts.clone();
        let source = self.source;
        let cached = self.ocr_doc.take();
        self.reset_recognition();
        self.source = source;
        self.ocr_doc = cached.clone();
        if let Some(document) = cached.as_ref().filter(|_| !previous.is_empty()) {
            self.overlay_layouts = previous.clone();
            self.show_translated = true;
            self.trans_glyphs = build_translation_selectable_glyphs(&previous);
            self.ocr_glyphs = build_selectable_glyphs(document);
        }
        self.commit_active_text_edit();
        self.active_tool = None;
        self.translate_mode_active = true;
        self.ocr_mode_active = false;
        self.trans_sel_anchor = None;
        self.trans_sel_head = None;
        self.trans_dragging = false;
        self.ocr_sel_anchor = None;
        self.ocr_sel_head = None;
        self.ocr_dragging = false;
        self.status_toast = Some(format!(
            "正在原位翻译 ({} → {})...",
            lang_display_label(&self.source_lang),
            lang_display_label(&self.target_lang)
        ));
        self.repaint_all();

        let ticket = self.latest_async_id.next();
        let rid = ticket.1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.source.request(self.cfg);
        let src_lang = self.source_lang.clone();
        let dst_lang = self.target_lang.clone();

        let mut disp = TranslateDispatcher::new_shared(Arc::new(CurrentTransport(ticket.clone())));
        let queue = if cfg.translate_engine == crate::config::TranslateEngineKind::FreeMulti {
            &crate::win::jobs::QUICK
        } else {
            &TRANSLATE
        };
        if let Err(e) = queue.latest(&ticket.clone(), move || {
            if !ticket.valid() {
                return;
            }
            match cached
                .map(Ok)
                .unwrap_or_else(|| run_configured_ocr(&img, &src_lang, &cfg, &ticket))
            {
                Ok(ocr_doc) if !ocr_doc.blocks.is_empty() => {
                    if !ticket.valid() {
                        return;
                    }
                    let _ = tx.send(OverlayAsyncMsg::Recognized {
                        request_id: rid,
                        doc: ocr_doc.clone(),
                    });
                    unsafe {
                        let _ = PostMessageW(
                            HWND(notify as *mut c_void),
                            WM_APP_TRANSLATE_READY,
                            WPARAM(rid as usize),
                            LPARAM(0),
                        );
                    }
                    let one = block.and_then(|id| ocr_doc.blocks.iter().find(|b| b.id == id));
                    let request = one.map(std::slice::from_ref).unwrap_or(&ocr_doc.blocks);
                    let tr_id = disp.next_request_id();
                    match disp.translate_ocr(tr_id, request, &src_lang, &dst_lang, &cfg) {
                        Ok(mut out) => {
                            if !ticket.valid() {
                                return;
                            }
                            if let Some(selected) = one {
                                let translated = out
                                    .translations
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| selected.text.clone());
                                out.translations = ocr_doc
                                    .blocks
                                    .iter()
                                    .map(|b| {
                                        if b.id == selected.id {
                                            translated.clone()
                                        } else {
                                            previous
                                                .iter()
                                                .find(|p| p.block_id == b.id)
                                                .map(|p| p.translated_text.clone())
                                                .unwrap_or_else(|| b.text.clone())
                                        }
                                    })
                                    .collect();
                            }
                            let layouts = layout_translation_overlay(
                                &img,
                                &ocr_doc.blocks,
                                &out.translations,
                            );
                            let _ = tx.send(OverlayAsyncMsg::TranslateReady {
                                request_id: rid,
                                ocr: ocr_doc,
                                layouts,
                                provider: out.provider,
                                fallback: out.used_fallback,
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
        }) {
            self.status_toast = Some(e);
            self.repaint_all();
        }
    }

    fn drain_async_messages(&mut self) {
        let latest = self.latest_async_id.current();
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
                            let line_n = doc.lines.len();
                            let qr_n = self.qr_codes.len();
                            self.ocr_glyphs = build_selectable_glyphs(&doc);
                            self.ocr_sel_anchor = None;
                            self.ocr_sel_head = None;
                            self.ocr_doc = Some(doc);
                            self.status_toast = Some(if qr_n > 0 {
                                format!("识别到 {line_n} 行文字与 {qr_n} 个二维码（可直接拖拽划选任意字词）")
                            } else if line_n > 0 {
                                format!(
                                    "识别到 {line_n} 行文字（直接拖动自由划选，Ctrl+C 复制选中）"
                                )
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
                OverlayAsyncMsg::Recognized { request_id, doc } => {
                    if request_id == latest {
                        self.status_toast =
                            Some(format!("正在翻译 {} 段 · Esc 取消", doc.blocks.len()));
                        self.ocr_glyphs = build_selectable_glyphs(&doc);
                        self.ocr_doc = Some(doc);
                        dirty = true;
                    }
                }
                OverlayAsyncMsg::TranslateReady {
                    request_id,
                    ocr,
                    layouts,
                    provider,
                    fallback,
                } => {
                    if request_id != latest {
                        continue;
                    }
                    if fallback {
                        self.source.0 = Some(crate::config::TranslateEngineKind::FreeMulti);
                    }
                    self.ocr_glyphs = build_selectable_glyphs(&ocr);
                    let mut layouts = layouts;
                    layouts.retain(|l| !self.annotations.overlaps_mask(l.render_rect_px));
                    self.trans_glyphs = build_translation_selectable_glyphs(&layouts);
                    self.trans_sel_anchor = None;
                    self.trans_sel_head = None;
                    self.ocr_sel_anchor = None;
                    self.ocr_sel_head = None;
                    self.ocr_doc = Some(ocr);
                    self.overlay_layouts = layouts;
                    self.show_translated = true;
                    self.status_toast = Some(format!(
                        "已翻译 [{provider}] · 按住空格看原文 · Ctrl+单击重译该段"
                    ));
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
        match self.bake_final_selection_image() {
            Err(e) => {
                self.status_toast = Some(e);
                self.repaint_all();
            }
            Ok((sel, baked)) => {
                if let Err(e) = copy_image_to_clipboard(self.primary_hwnd, &baked) {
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

unsafe fn draw_inline_text_editor(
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_toolbar_and_subbars(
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

    let mut total_w_dip = pad_l + pad_r;
    for (i, slot) in slots.iter().enumerate() {
        total_w_dip += match slot {
            BarSlot::Btn(_, _, _) => btn_w,
            BarSlot::Sep => sep_w,
        };
        if i + 1 < slots.len() {
            total_w_dip += gap;
        }
    }
    let bar_h_dip = btn_h + pad_y * 2.0;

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
    let mut cx = bar_dip.left + pad_l;
    let by = bar_dip.top + pad_y;
    for slot in slots {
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
                cx += sep_w + gap;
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
                cx += btn_w + gap;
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

unsafe fn draw_size_dot_button(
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

unsafe fn draw_subbar_hint(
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
fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn lparam_client_px(lp: LPARAM) -> (i32, i32) {
    (
        (lp.0 & 0xFFFF) as i16 as i32,
        ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
    )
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

unsafe fn read_ime_string(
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

unsafe extern "system" fn overlay_wnd_proc(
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
                        rt.drag_prev_local = (lx, ly);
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
