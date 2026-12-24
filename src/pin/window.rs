//! 悬浮贴图（Pin）独立窗口实现（共享 GPU、ValidateRect 零死循环、可激活快捷键、防重入模态、
//! 统一 base_image 坐标系、旋转扶正重译、单调请求号防乱序、二次标注实时预览与离线划词 OCR）。

use crate::annotate::render::{
    bake_annotations_only, bake_document_to_bgra, draw_annotations_d2d_layered,
};
use crate::annotate::{AnnotationItem, AnnotationKind, AnnotationStyle, AnnotationTool};
use crate::config::AppConfig;
use crate::coords::PointPx;
use crate::coords::RectPx;
use crate::ocr::OcrDocument;
use crate::pin::PinTransform;
use crate::pin::{
    ClosedPinHistory, PinDocument, PinHitZone, PinId, PinResizeEdge, PinTranslatedBlock,
};
use crate::translate::http::CurrentTransport;
use crate::translate::overlay_layout::{
    draw_translation_overlay_d2d, layout_translation_overlay, OverlayBlockLayout,
};
use crate::translate::{TranslateDispatcher, TARGET_LANGUAGES};
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, decode_image_wic, encode_png_wic,
    save_image_wic, show_save_image_dialog, BgraImage,
};
use crate::win::gpu::{apply_lumina_acrylic_style, rgba, SharedGpu, WindowRenderSurface};
use crate::win::jobs::{Generation, IO, OCR, TRANSLATE};
use crate::win::text_input::{MultilineTextInput, TextEditAction};
use crate::win::{to_wide_null, WM_APP_PIN_EVENT};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR, GCS_RESULTSTR,
};
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, WM_ACTIVATE, WM_CHAR, WM_CLOSE, WM_DPICHANGED, WM_IME_COMPOSITION,
    WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION,
};
pub const HISTORY_TIMER: usize = 921;
fn notify(host: isize) {
    unsafe {
        let _ = PostMessageW(
            HWND(host as *mut c_void),
            WM_APP_PIN_EVENT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}
use windows::core::PCWSTR;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_GRADIENT_STOP, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1RenderTarget, D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_F3, VK_MENU, VK_SHIFT,
    VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetWindowLongW, GetWindowRect, LoadCursorW, PostMessageW, RegisterClassW,
    SetCursor, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
    ShowWindow, TrackPopupMenuEx, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_IBEAM, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, LWA_ALPHA, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const REBUILD_SURFACE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 51;
const PIN_WINDOW_CLASS: &str = "LumiPin_PinWindowClass";

/// 后台异步贴图事件（本地离线预 OCR 完成 / 主动原位翻译完成，携带单调 `request_id` 防乱序）。
pub enum PinAsyncEvent {
    Saved(Result<PathBuf, String>),
    Compressed(PinId, Result<Vec<u8>, String>),
    LocalOcrReady {
        pin_id: PinId,
        request_id: u64,
        copy: bool,
        doc: OcrDocument,
    },
    TranslateReady {
        pin_id: PinId,
        orientation: PinTransform,
        request_id: u64,
        target_lang: String,
        ocr_doc: OcrDocument,
        layouts: Vec<OverlayBlockLayout>,
        blocks: Vec<PinTranslatedBlock>,
        provider: String,
        fallback: bool,
    },
    TranslateFailed {
        pin_id: PinId,
        request_id: u64,
        error: String,
    },
}

struct LivePinWindow {
    hwnd: HWND,
    doc: PinDocument,
    surface: WindowRenderSurface,
    base_bitmap: ID2D1Bitmap1,
    mosaiced_bitmap: Option<ID2D1Bitmap1>,
    cached_mask_sig: u64,
    overlay_layouts: Vec<OverlayBlockLayout>,
    target_lang: String,
    requests: Generation,
    orientation: PinTransform,
    source: crate::translate::SessionSource,
    source_label: &'static str,
    source_lang: String,
    translating: bool,
    focused: bool,
    text_input: Option<MultilineTextInput>,
    last_transform: PinTransform,
    repair_attempted: Cell<bool>,
    active_tool: AnnotationTool,
    active_style: AnnotationStyle,
    dragging_window: bool,
    guides: Vec<RectPx>,
    drag_start_screen: POINT,
    drag_start_win_pos: PointPx,
    resizing_edge: Option<PinResizeEdge>,
    resize_start_screen: POINT,
    resize_start_rect: RectPx,
    resize_start_scale: f32,
    resize_start_viewport_h: Option<u32>,
    selecting_text: bool,
    sel_start_view: (f32, f32),
    sel_curr_view: (f32, f32),
    drawing_annotation: bool,
    draw_start_base: (f32, f32),
    draw_curr_base: (f32, f32),
    draw_points: Vec<(f32, f32)>,
    status_badge: Option<String>,
}

/// 全局单进程贴图窗口管理器（与主控制窗口共享 `SharedGpu`）。
pub struct PinWindowManager {
    host_hwnd: HWND,
    class_registered: bool,
    repair_requested: bool,
    next_id: u64,
    pins: HashMap<isize, LivePinWindow>,
    pub all_visible: bool,
    pub closed_history: ClosedPinHistory,
    async_tx: mpsc::Sender<PinAsyncEvent>,
    async_rx: mpsc::Receiver<PinAsyncEvent>,
}

struct PinMenuSnapshot {
    hwnd: HWND,
    has_layouts: bool,
    selected_char_count: usize,
    text_select_mode: bool,
    copy_label: &'static str,
    show_translated: bool,
    target_lang: String,
    editing_annotations: bool,
    click_through: bool,
    shadow_enabled: bool,
}

#[derive(Clone)]
enum PinOcrAction {
    Translate(String),
    OcrAndCopy,
    OcrForSelect,
}

thread_local! {
    static ACTIVE_MANAGER_PTR: RefCell<*mut PinWindowManager> = const { RefCell::new(std::ptr::null_mut()) };
    static ACTIVE_GPU_PTR: RefCell<*const SharedGpu> = const { RefCell::new(std::ptr::null()) };
    static ACTIVE_CONFIG_PTR: RefCell<*const AppConfig> = const { RefCell::new(std::ptr::null()) };
    static DEFERRED_CLOSE:RefCell<Vec<isize>>=const{RefCell::new(Vec::new())};
    static PIN_IN_MODAL: Cell<bool> = const { Cell::new(false) };
}

impl PinWindowManager {
    pub fn new(host_hwnd: HWND) -> Self {
        let (async_tx, async_rx) = mpsc::channel();
        Self {
            host_hwnd,
            class_registered: false,
            repair_requested: false,
            next_id: 1,
            pins: HashMap::new(),
            all_visible: true,
            closed_history: ClosedPinHistory::default(),
            async_tx,
            async_rx,
        }
    }

    pub fn bind_thread_context(&mut self, gpu: &SharedGpu, cfg: &AppConfig) {
        for key in DEFERRED_CLOSE.with(|q| q.take()) {
            if let Some(pin) = self.pins.get(&key) {
                unsafe {
                    let _ = PostMessageW(pin.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        ACTIVE_MANAGER_PTR.with(|p| *p.borrow_mut() = self as *mut PinWindowManager);
        ACTIVE_GPU_PTR.with(|p| *p.borrow_mut() = gpu as *const SharedGpu);
        ACTIVE_CONFIG_PTR.with(|p| *p.borrow_mut() = cfg as *const AppConfig);
    }

    pub fn unbind_thread_context() {
        ACTIVE_MANAGER_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
        ACTIVE_GPU_PTR.with(|p| *p.borrow_mut() = std::ptr::null());
        ACTIVE_CONFIG_PTR.with(|p| *p.borrow_mut() = std::ptr::null());
    }

    /// 主循环在解除回调借用后统一重建图形设备。文档、遮罩和窗口位置保留。
    pub fn take_repair_request(&mut self) -> bool {
        std::mem::take(&mut self.repair_requested)
    }
    pub fn rebind_surfaces(&mut self, gpu: &SharedGpu) -> Result<(), String> {
        let mut error = None;
        for pin in self.pins.values_mut() {
            let result = (|| {
                let (w, h) = pin.doc.window_pixel_size();
                pin.surface.dcomp_target = None;
                let surface = gpu.create_surface(pin.hwnd, w, h, pin.surface.dpi)?;
                let bmp = |img: &BgraImage| {
                    SharedGpu::create_bitmap_bgra(&surface.dc, img.width, img.height, &img.pixels)
                };
                let base = bmp(&pin.doc.display_image)?;
                let masked = if pin.doc.annotations.has_masks() {
                    let m = recognition_snapshot(&pin.doc);
                    Some(
                        if m.width == pin.doc.display_image.width
                            && m.height == pin.doc.display_image.height
                        {
                            bmp(&m)?
                        } else {
                            bmp(&m.downscale_to_max_dim(
                                pin.doc
                                    .display_image
                                    .width
                                    .max(pin.doc.display_image.height),
                            ))?
                        },
                    )
                } else {
                    None
                };
                pin.surface = surface;
                pin.base_bitmap = base;
                pin.mosaiced_bitmap = masked;
                render_pin_window(pin, gpu);
                Ok::<(), String>(())
            })();
            if let Err(e) = result {
                error = Some(e);
            }
        }
        error.map_or(Ok(()), Err)
    }

    pub fn active_count(&self) -> usize {
        self.pins.len()
    }

    pub fn any_click_through(&self) -> bool {
        self.pins.values().any(|p| p.doc.transform.click_through)
    }

    pub fn active_hwnds(&self) -> Vec<isize> {
        self.pins.keys().copied().collect()
    }

    fn ensure_class_registered(&mut self) -> Result<(), String> {
        if self.class_registered {
            return Ok(());
        }
        let class_w = to_wide_null(PIN_WINDOW_CLASS);
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW 失败: {e}"))?
                .into();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                lpfnWndProc: Some(pin_wnd_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(class_w.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);
        }
        self.class_registered = true;
        Ok(())
    }

    /// 创建一张新的置顶贴图窗口（移除 WS_EX_NOACTIVATE，首次 SW_SHOWNOACTIVATE 不抢焦点，点击即自然激活响应全部快捷键）。
    pub fn spawn_pin(
        &mut self,
        gpu: &SharedGpu,
        cfg: &AppConfig,
        doc: PinDocument,
        initial_layouts: Vec<OverlayBlockLayout>,
    ) -> Result<PinId, String> {
        self.spawn_impl(gpu, cfg, doc, initial_layouts, true)
    }
    fn spawn_impl(
        &mut self,
        gpu: &SharedGpu,
        cfg: &AppConfig,
        mut doc: PinDocument,
        initial_layouts: Vec<OverlayBlockLayout>,
        auto_save: bool,
    ) -> Result<PinId, String> {
        self.ensure_class_registered()?;
        let pin_id = PinId(self.next_id);
        self.next_id += 1;
        doc.id = pin_id;
        let desktop = crate::win::enumerate_virtual_desktop();
        if let Some(mon) = desktop
            .monitor_at(doc.screen_pos_px)
            .or_else(|| desktop.monitors.first())
        {
            doc.fit_work_area(mon.work_area_px);
        }
        let last_transform = doc.transform;

        let (w, h) = doc.window_pixel_size();
        let class_w = to_wide_null(PIN_WINDOW_CLASS);
        let title_w = to_wide_null("LumiPin Pin");

        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW 失败: {e}"))?
                .into();
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                doc.screen_pos_px.x,
                doc.screen_pos_px.y,
                w as i32,
                h as i32,
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("创建贴图窗口失败: {e}"))?
        };

        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        apply_lumina_acrylic_style(hwnd, true);

        let dpi = unsafe { GetDpiForWindow(hwnd).max(96) as f32 };
        let surface = match gpu.create_surface(hwnd, w, h, dpi) {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(e);
            }
        };
        let base_bitmap = match SharedGpu::create_bitmap_bgra(
            &surface.dc,
            doc.display_image.width,
            doc.display_image.height,
            &doc.display_image.pixels,
        ) {
            Ok(b) => b,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(e);
            }
        };
        let mosaiced_bitmap = if !doc.annotations.has_masks() {
            None
        } else {
            let m = doc.annotations.apply_mosaics_to_image(&doc.base_image);
            let m_disp =
                if m.width != doc.display_image.width || m.height != doc.display_image.height {
                    m.downscale_to_max_dim(doc.display_image.width.max(doc.display_image.height))
                } else {
                    m
                };
            SharedGpu::create_bitmap_bgra(&surface.dc, m_disp.width, m_disp.height, &m_disp.pixels)
                .ok()
        };

        let mut initial_layouts = initial_layouts;
        if doc.annotations.has_masks() {
            initial_layouts.retain(|l| !doc.annotations.overlaps_mask(l.render_rect_px));
            doc.translated_blocks
                .retain(|b| !doc.annotations.overlaps_mask(b.rect_px));
        }
        if doc.ocr_doc.is_some() && doc.ocr_glyphs.is_empty() {
            let existing = doc.ocr_doc.take();
            doc.set_ocr_doc(existing);
        }
        if !initial_layouts.is_empty() {
            doc.set_translation_layouts(&initial_layouts, PinTransform::default());
        }
        let cached_mask_sig = doc.annotations.mask_signature();
        let should_pre_ocr = cfg.pin_auto_local_ocr && doc.ocr_doc.is_none();
        let bg_image = if should_pre_ocr {
            Some(recognition_snapshot(&doc))
        } else {
            None
        };

        let live = LivePinWindow {
            hwnd,
            doc,
            surface,
            base_bitmap,
            mosaiced_bitmap,
            cached_mask_sig,
            source: crate::translate::SessionSource(
                (!initial_layouts.is_empty()).then_some(cfg.translate_engine),
            ),
            source_label: crate::translate::SessionSource::default().label(cfg),
            source_lang: cfg.source_lang.clone(),
            translating: false,
            overlay_layouts: initial_layouts,
            target_lang: cfg.target_lang.clone(),
            requests: Generation::default(),
            orientation: PinTransform::default(),
            focused: false,
            text_input: None,
            last_transform,
            repair_attempted: Cell::new(false),
            active_tool: AnnotationTool::Arrow,
            active_style: AnnotationStyle::default(),
            dragging_window: false,
            guides: Vec::new(),
            drag_start_screen: POINT::default(),
            drag_start_win_pos: PointPx::default(),
            resizing_edge: None,
            resize_start_screen: POINT::default(),
            resize_start_rect: RectPx::default(),
            resize_start_scale: 1.0,
            resize_start_viewport_h: None,
            selecting_text: false,
            sel_start_view: (0.0, 0.0),
            sel_curr_view: (0.0, 0.0),
            drawing_annotation: false,
            draw_start_base: (0.0, 0.0),
            draw_curr_base: (0.0, 0.0),
            draw_points: Vec::new(),
            status_badge: None,
        };

        if live.doc.annotations.has_masks() && live.mosaiced_bitmap.is_none() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err("打码纹理创建失败".into());
        }
        if auto_save {
            let tx = self.async_tx.clone();
            let host = self.host_hwnd.0 as isize;
            let dir = crate::config::resolve_default_save_dir(&cfg.last_save_dir);
            match export_pin_final_image(&live, gpu) {
                Ok(image) => {
                    let backup = image.clone();
                    let fallback = dir.clone();
                    if IO
                        .submit(move || {
                            let res = save_snapshot(&image, &dir);
                            let _ = tx.send(PinAsyncEvent::Saved(res));
                            notify(host);
                        })
                        .is_err()
                    {
                        let _ = self
                            .async_tx
                            .send(PinAsyncEvent::Saved(save_snapshot(&backup, &fallback)));
                        notify(host);
                    }
                }
                Err(e) => {
                    let _ = tx.send(PinAsyncEvent::Saved(Err(e)));
                    notify(host);
                }
            }
        }
        let ticket = live.requests.next();
        render_pin_window(&live, gpu);
        if !cfg!(test) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.pins.insert(hwnd.0 as isize, live);
        self.all_visible = true;

        // 贴图后台自动预 OCR：强制仅走纯本地离线引擎（RapidOCR 就绪时优先，否则回退 WinRT，严禁触碰云端 API）！
        if let Some(img) = bg_image {
            let tx = self.async_tx.clone();
            let host = self.host_hwnd.0 as isize;
            let bg_cfg = cfg.clone();
            let _ = OCR.background(&ticket.clone(), move || {
                if !ticket.valid() {
                    return;
                }
                if let Ok(ocr_doc) = crate::ocr::recognize_local_offline(&img, &bg_cfg) {
                    let _ = tx.send(PinAsyncEvent::LocalOcrReady {
                        pin_id,
                        request_id: ticket.1,
                        copy: false,
                        doc: ocr_doc,
                    });
                    unsafe {
                        let _ = PostMessageW(
                            HWND(host as *mut c_void),
                            WM_APP_PIN_EVENT,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        }

        Ok(pin_id)
    }

    /// 消费后台预 OCR、自动保存、历史压缩或贴图原位翻译异步结果（允许在 GPU 已休眠释放时继续处理非渲染事件）。
    pub fn drain_async_events(
        &mut self,
        gpu: Option<&SharedGpu>,
        mut report: impl FnMut(Result<PathBuf, String>),
    ) {
        while let Ok(ev) = self.async_rx.try_recv() {
            match ev {
                PinAsyncEvent::Saved(res) => report(res),
                PinAsyncEvent::Compressed(id, res) => {
                    match res {
                        Ok(png) => self.closed_history.compressed(id, png),
                        Err(e) => {
                            self.closed_history.compression_failed(id);
                            report(Err(e));
                        }
                    }
                    self.prune_history();
                    if self.pins.is_empty() {
                        if let Some(gpu) = gpu {
                            gpu.trim_memory();
                        } else {
                            crate::win::gpu::trim_working_set_only();
                        }
                    }
                }
                PinAsyncEvent::LocalOcrReady {
                    pin_id,
                    request_id,
                    copy,
                    doc,
                } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if pin.requests.current() == request_id {
                            if copy {
                                pin.status_badge = Some(
                                    copy_text_to_clipboard(pin.hwnd, &doc.full_text())
                                        .map_or_else(|e| e, |_| "已复制识别文字".into()),
                                );
                            }
                            let line_n = doc.lines.len();
                            pin.doc.set_ocr_doc(Some(doc));
                            if !copy && pin.doc.text_select_mode {
                                pin.status_badge = Some(if line_n > 0 {
                                    "自由划选模式 · 拖拽选字 · Ctrl+C 复制".into()
                                } else {
                                    "未检测到可选文字".into()
                                });
                            }
                            if let Some(gpu) = gpu {
                                render_pin_window(pin, gpu);
                            }
                        }
                    }
                }
                PinAsyncEvent::TranslateReady {
                    pin_id,
                    orientation,
                    request_id,
                    target_lang,
                    ocr_doc,
                    layouts,
                    blocks,
                    provider,
                    fallback,
                } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if request_id != pin.requests.current() {
                            continue;
                        }
                        pin.translating = false;
                        if fallback {
                            pin.source.0 = Some(crate::config::TranslateEngineKind::FreeMulti);
                            pin.source_label = "免费 → AI";
                        }
                        pin.target_lang = target_lang;
                        pin.orientation = orientation;
                        pin.doc.set_ocr_doc(Some(ocr_doc));
                        pin.overlay_layouts = layouts
                            .into_iter()
                            .filter(|l| {
                                !pin.doc.annotations.overlaps_mask(inverse_rect(
                                    orientation,
                                    pin.doc.base_image.width,
                                    pin.doc.base_image.height,
                                    l.render_rect_px,
                                ))
                            })
                            .collect();
                        pin.doc
                            .set_translation_layouts(&pin.overlay_layouts, orientation);
                        pin.doc.translated_blocks = blocks
                            .into_iter()
                            .filter(|b| !pin.doc.annotations.overlaps_mask(b.rect_px))
                            .collect();
                        pin.doc.show_translated = true;
                        pin.status_badge = Some(format!("译图 · {provider} · Tab 对比"));
                        if let Some(gpu) = gpu {
                            render_pin_window(pin, gpu);
                        }
                    }
                }
                PinAsyncEvent::TranslateFailed {
                    pin_id,
                    request_id,
                    error,
                } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if request_id != pin.requests.current() {
                            continue;
                        }
                        pin.translating = false;
                        pin.status_badge = Some(format!("识别或翻译失败 {error}"));
                        if let Some(gpu) = gpu {
                            render_pin_window(pin, gpu);
                        }
                    }
                }
            }
        }
    }

    pub fn toggle_all_visible(&mut self) {
        self.all_visible = !self.all_visible;
        let cmd = if self.all_visible {
            SW_SHOWNOACTIVATE
        } else {
            SW_HIDE
        };
        unsafe {
            for pin in self.pins.values() {
                let _ = ShowWindow(pin.hwnd, cmd);
            }
        }
    }

    pub fn disable_all_click_through(&mut self, gpu: &SharedGpu) {
        for pin in self.pins.values_mut() {
            if pin.doc.transform.click_through {
                pin.doc.transform.click_through = false;
                apply_click_through_style(pin.hwnd, false);
                pin.status_badge = Some("已取消穿透".to_string());
                render_pin_window(pin, gpu);
            }
        }
    }

    pub fn restore_last_closed(
        &mut self,
        gpu: &SharedGpu,
        cfg: &AppConfig,
    ) -> Result<bool, String> {
        let Some(entry) = self.closed_history.pop_latest() else {
            return Ok(false);
        };
        let result = (|| {
            let img = match &entry.pending {
                Some((_, Some(img))) => img.clone(),
                Some((_, None)) => return Err("长图正在压缩，请稍后重试".into()),
                None => Arc::new(decode_image_wic(&entry.png_bytes)?),
            };
            let doc = PinDocument::from_shared(PinId(0), img, entry.screen_pos_px);
            self.spawn_impl(gpu, cfg, doc, Vec::new(), false)?;
            Ok(true)
        })();
        if result.is_err() {
            self.closed_history.entries.push(entry);
        }
        self.prune_history();
        result
    }

    pub fn prune_history(&mut self) {
        let ttl = std::time::Duration::from_secs(crate::pin::CLOSED_HISTORY_TTL_SECS);
        self.closed_history.prune_expired(ttl);
        unsafe {
            let _ = KillTimer(self.host_hwnd, HISTORY_TIMER);
            if let Some(first) = self.closed_history.entries.first() {
                let delay = ttl.saturating_sub(first.closed_at.elapsed()).as_millis() as u32;
                SetTimer(self.host_hwnd, HISTORY_TIMER, delay.max(10), None);
            }
        }
    }
    pub fn close_pin(&mut self, hwnd_raw: isize, gpu: &SharedGpu) {
        if let Some(mut pin) = self.pins.remove(&hwnd_raw) {
            pin.requests.cancel();
            commit_pin_text(&mut pin);
            unsafe {
                if !pin.hwnd.is_invalid() {
                    let _ = DestroyWindow(pin.hwnd);
                }
            }
            let tx = self.async_tx.clone();
            let host = self.host_hwnd.0 as isize;
            match export_pin_final_image(&pin, gpu) {
                Ok(img) => {
                    let id = pin.doc.id;
                    self.closed_history
                        .remember(id, img.clone(), pin.doc.screen_pos_px);
                    self.prune_history();
                    if self
                        .closed_history
                        .entries
                        .last()
                        .is_some_and(|e| e.pending.as_ref().is_some_and(|(i, _)| *i == id))
                    {
                        if let Err(e) = IO.submit(move || {
                            let res = encode_png_wic(&img);
                            drop(img);
                            let _ = tx.send(PinAsyncEvent::Compressed(id, res));
                            notify(host);
                        }) {
                            self.closed_history.compression_failed(id);
                            let _ = self.async_tx.send(PinAsyncEvent::Compressed(id, Err(e)));
                            notify(host);
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(PinAsyncEvent::Compressed(pin.doc.id, Err(e)));
                    notify(host);
                }
            }
        }
        gpu.trim_memory();
    }

    /// 退出主程序前销毁所有活跃贴图窗口，保证后台彻底干净释放。
    pub fn close_all_pins(&mut self) {
        let all: Vec<LivePinWindow> = self.pins.drain().map(|(_, p)| p).collect();
        for pin in all {
            unsafe {
                let _ = DestroyWindow(pin.hwnd);
            }
        }
    }

    /// 只旋转识别快照。识别区域映回原文档，绘制时单独恢复译文方向。
    fn trigger_pin_ocr_or_translate(&mut self, key: isize, cfg: &AppConfig, action: PinOcrAction) {
        let Some(pin) = self.pins.get_mut(&key) else {
            return;
        };
        let is_ocr_only = !matches!(action, PinOcrAction::Translate(_));
        let copy = matches!(action, PinOcrAction::OcrAndCopy);
        let ticket = pin.requests.next();
        let request_id = ticket.1;
        let pin_id = pin.doc.id;
        let mut orientation = pin.doc.transform;
        orientation.scale = 1.;
        let (w, h) = (pin.doc.base_image.width, pin.doc.base_image.height);
        let img = recognition_snapshot(&pin.doc);
        pin.translating = !is_ocr_only;
        if let PinOcrAction::Translate(ref lang) = action {
            pin.target_lang = lang.clone();
        }
        pin.source_label = pin.source.label(cfg);
        let mut cfg = pin.source.request(cfg);
        cfg.source_lang = pin.source_lang.clone();
        let cached = (!is_ocr_only
            && orientation.rotation_quarter_turns == 0
            && !orientation.flip_h
            && !orientation.flip_v
            && pin.orientation.rotation_quarter_turns == 0
            && !pin.orientation.flip_h
            && !pin.orientation.flip_v
            && !pin.overlay_layouts.is_empty())
        .then(|| pin.doc.ocr_doc.clone())
        .flatten();
        let tx = self.async_tx.clone();
        let host = self.host_hwnd.0 as isize;
        let queue = if is_ocr_only {
            &OCR
        } else if cfg.translate_engine == crate::config::TranslateEngineKind::FreeMulti {
            &crate::win::jobs::QUICK
        } else {
            &TRANSLATE
        };
        let dispatcher = (!is_ocr_only)
            .then(|| TranslateDispatcher::new_shared(Arc::new(CurrentTransport(ticket.clone()))));
        pin.status_badge = Some(
            match action {
                PinOcrAction::OcrAndCopy => "正在取字…",
                PinOcrAction::OcrForSelect => "正在识别文字以供划选…",
                PinOcrAction::Translate(_) => "正在翻译…",
            }
            .into(),
        );
        if let Err(e) = queue.latest(&ticket.clone(), move || {
            if !ticket.valid() {
                return;
            }
            let base = orient(img, orientation);
            let result = (|| {
                let mut doc = if let Some(doc) = cached {
                    doc
                } else {
                    crate::ocr::recognize_with_config(
                        &base,
                        &cfg.source_lang,
                        &cfg,
                        Arc::new(CurrentTransport(ticket.clone())),
                    )?
                };
                if !ticket.valid() {
                    return Err("已取消".to_string());
                }
                let back = |r| inverse_rect(orientation, w, h, r);
                for l in &mut doc.lines {
                    l.rect_px = back(l.rect_px);
                    for wd in &mut l.words {
                        wd.rect_px = back(wd.rect_px);
                    }
                }
                let target_lang = match action {
                    PinOcrAction::Translate(lang) => lang,
                    PinOcrAction::OcrAndCopy | PinOcrAction::OcrForSelect => {
                        for b in &mut doc.blocks {
                            b.rect_px = back(b.rect_px);
                        }
                        if copy && doc.full_text().trim().is_empty() {
                            return Err("未检测到文字".into());
                        }
                        return Ok(PinAsyncEvent::LocalOcrReady {
                            pin_id,
                            request_id,
                            doc,
                            copy,
                        });
                    }
                };
                if doc.blocks.is_empty() {
                    return Err("未检测到文字".into());
                }
                let mut disp = dispatcher.ok_or("未初始化翻译引擎")?;
                let rid = disp.next_request_id();
                let out =
                    disp.translate_ocr(rid, &doc.blocks, &cfg.source_lang, &target_lang, &cfg)?;
                let layouts = layout_translation_overlay(&base, &doc.blocks, &out.translations);
                for b in &mut doc.blocks {
                    b.rect_px = back(b.rect_px);
                }
                let blocks = layouts
                    .iter()
                    .map(|l| PinTranslatedBlock {
                        block_id: l.block_id,
                        rect_px: back(l.render_rect_px),
                        original_text: l.original_text.clone(),
                        translated_text: l.translated_text.clone(),
                    })
                    .collect();
                Ok(PinAsyncEvent::TranslateReady {
                    pin_id,
                    request_id,
                    orientation,
                    target_lang,
                    ocr_doc: doc,
                    layouts,
                    blocks,
                    provider: out.provider,
                    fallback: out.used_fallback,
                })
            })();
            if ticket.valid() {
                let _ = tx.send(
                    result.unwrap_or_else(|error| PinAsyncEvent::TranslateFailed {
                        pin_id,
                        request_id,
                        error,
                    }),
                );
                notify(host);
            }
        }) {
            pin.translating = false;
            pin.status_badge = Some(e);
        }
    }

    fn toggle_text_select_mode(&mut self, key: isize, gpu: &SharedGpu, cfg: &AppConfig) {
        let mut need_ocr = false;
        if let Some(pin) = self.pins.get_mut(&key) {
            if pin.doc.transform.collapsed {
                return;
            }
            pin.doc.text_select_mode = !pin.doc.text_select_mode;
            if pin.doc.text_select_mode {
                commit_pin_text(pin);
                pin.doc.editing_annotations = false;
                if !pin.doc.has_selectable_text() && !pin.doc.show_translated {
                    need_ocr = true;
                } else {
                    pin.status_badge =
                        Some("自由划选模式 · 拖拽选字 · Alt+左键拖窗 · Esc 退出".into());
                }
            } else {
                pin.doc.clear_text_selection();
                pin.status_badge = None;
            }
        }
        if need_ocr {
            self.trigger_pin_ocr_or_translate(key, cfg, PinOcrAction::OcrForSelect);
        }
        if let Some(pin) = self.pins.get(&key) {
            render_pin_window(pin, gpu);
        }
    }
}

fn inverse_rect(tf: PinTransform, w: u32, h: u32, r: RectPx) -> RectPx {
    let (x, y) = tf.view_to_base_px(r.left as f32, r.top as f32, w, h);
    let (a, b) = tf.view_to_base_px(r.right as f32, r.bottom as f32, w, h);
    RectPx::new(
        x.min(a) as i32,
        y.min(b) as i32,
        x.max(a) as i32,
        y.max(b) as i32,
    )
}
fn save_snapshot(img: &BgraImage, dir: &std::path::Path) -> Result<PathBuf, String> {
    crate::config::save_new_png(dir, &encode_png_wic(img)?)
}
fn recognition_snapshot(doc: &PinDocument) -> Arc<BgraImage> {
    if doc.annotations.has_masks() {
        Arc::new(doc.annotations.apply_mosaics_to_image(&doc.base_image))
    } else {
        doc.base_image.clone()
    }
}
fn orient(img: Arc<BgraImage>, tf: PinTransform) -> Arc<BgraImage> {
    if tf.rotation_quarter_turns.is_multiple_of(4) && !tf.flip_h && !tf.flip_v {
        img
    } else {
        Arc::new(img.transformed(tf.rotation_quarter_turns, tf.flip_h, tf.flip_v))
    }
}

fn apply_click_through_style(hwnd: HWND, enabled: bool) {
    unsafe {
        let mut ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if enabled {
            ex |= WS_EX_TRANSPARENT.0;
        } else {
            ex &= !WS_EX_TRANSPARENT.0;
        }
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, ex as i32);
    }
}

fn apply_window_opacity(hwnd: HWND, opacity: f32) {
    let alpha = (opacity.clamp(0.15, 1.0) * 255.0).round() as u8;
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
    }
}

fn snap_origin(p: PointPx, size: (u32, u32), guides: &[RectPx], limit: i32) -> PointPx {
    let (w, h) = (size.0 as i32, size.1 as i32);
    let mut result = p;
    let mut best = [limit + 1; 2];
    for r in guides {
        if p.y <= r.bottom + limit && p.y + h >= r.top - limit {
            for x in [
                r.left,
                r.right,
                r.left - w,
                r.right - w,
                r.left + (r.width() - w) / 2,
            ] {
                if (x - p.x).abs() < best[0] {
                    best[0] = (x - p.x).abs();
                    result.x = x;
                }
            }
        }
        if p.x <= r.right + limit && p.x + w >= r.left - limit {
            for y in [
                r.top,
                r.bottom,
                r.top - h,
                r.bottom - h,
                r.top + (r.height() - h) / 2,
            ] {
                if (y - p.y).abs() < best[1] {
                    best[1] = (y - p.y).abs();
                    result.y = y;
                }
            }
        }
    }
    result
}
#[test]
fn snap_edges_respect_distance() {
    let bounds = [RectPx::new(-120, 30, 0, 180)];
    assert_eq!(
        snap_origin(PointPx::new(4, 28), (100, 100), &bounds, 6),
        PointPx::new(0, 30)
    );
    assert_eq!(
        snap_origin(PointPx::new(14, 16), (100, 100), &bounds, 6),
        PointPx::new(14, 16)
    );
}

fn compare_pins(mgr: &mut PinWindowManager, key: isize, gpu: &SharedGpu, vertical: bool) {
    let Some(first) = mgr.pins.get(&key) else {
        return;
    };
    let desktop = crate::win::enumerate_virtual_desktop();
    let Some(mon) = desktop.monitor_at(first.doc.screen_pos_px) else {
        return;
    };
    let wa = mon.work_area_px;
    let Some(other) = mgr
        .pins
        .iter()
        .filter(|(id, p)| **id != key && !p.doc.transform.collapsed)
        .max_by_key(|(_, p)| p.doc.id.0)
        .map(|(id, _)| *id)
    else {
        if let Some(p) = mgr.pins.get_mut(&key) {
            p.status_badge = Some("还需要一张展开的贴图".into());
            render_pin_window(p, gpu);
        }
        return;
    };
    let gap = 8;
    let w = if vertical {
        wa.width()
    } else {
        (wa.width() - gap) / 2
    };
    let h = if vertical {
        (wa.height() - gap) / 2
    } else {
        wa.height()
    };
    for (i, k) in [key, other].into_iter().enumerate() {
        let Some(p) = mgr.pins.get_mut(&k) else {
            continue;
        };
        let t = &mut p.doc.transform;
        t.collapsed = false;
        let (ow, oh) = t.oriented_size(p.doc.base_image.width, p.doc.base_image.height);
        t.scale = (w as f32 / ow as f32).min(h as f32 / oh as f32);
        p.doc.constrain_scale();
        let (pw, ph) = p.doc.window_pixel_size();
        let x = if vertical {
            (w - pw as i32) / 2
        } else if i == 0 {
            w - pw as i32
        } else {
            w + gap
        };
        let y = if !vertical {
            (h - ph as i32) / 2
        } else if i == 0 {
            h - ph as i32
        } else {
            h + gap
        };
        p.doc.screen_pos_px = PointPx::new(wa.left + x, wa.top + y);
        sync_pin_window_geometry(p, None);
        render_pin_window(p, gpu);
    }
}
fn sync_pin_window_geometry(pin: &mut LivePinWindow, anchor_cursor: Option<POINT>) {
    pin.doc.constrain_scale();
    let (new_w, new_h) = pin.doc.window_pixel_size();
    let mut new_x = pin.doc.screen_pos_px.x;
    let mut new_y = pin.doc.screen_pos_px.y;

    if let Some(cur) = anchor_cursor {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(pin.hwnd, &mut rc);
        }
        let old_w = (rc.right - rc.left).max(1) as f32;
        let old_h = (rc.bottom - rc.top).max(1) as f32;
        let rx = ((cur.x - rc.left) as f32 / old_w).clamp(0.0, 1.0);
        let ry = ((cur.y - rc.top) as f32 / old_h).clamp(0.0, 1.0);
        new_x = cur.x - (rx * new_w as f32).round() as i32;
        new_y = cur.y - (ry * new_h as f32).round() as i32;
    }

    let dpi = unsafe { GetDpiForWindow(pin.hwnd).max(96) as f32 };
    if let Err(e) = pin.surface.resize(new_w, new_h, dpi) {
        pin.doc.transform = pin.last_transform;
        let (w, h) = pin.doc.window_pixel_size();
        let _ = pin.surface.resize(w, h, dpi);
        pin.status_badge = Some(e);
        return;
    }
    let z = if pin.doc.transform.topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        if let Err(e) = SetWindowPos(
            pin.hwnd,
            z,
            new_x,
            new_y,
            new_w as i32,
            new_h as i32,
            SWP_NOACTIVATE,
        ) {
            pin.doc.transform = pin.last_transform;
            let (w, h) = pin.doc.window_pixel_size();
            let _ = pin.surface.resize(w, h, dpi);
            pin.status_badge = Some(e.to_string());
            return;
        }
    }
    pin.doc.screen_pos_px = PointPx::new(new_x, new_y);
    pin.last_transform = pin.doc.transform;
}

fn rebuild_mosaiced_bitmap(pin: &mut LivePinWindow) {
    let sig = pin.doc.annotations.mask_signature();
    if sig == pin.cached_mask_sig {
        return;
    }
    pin.cached_mask_sig = sig;
    pin.requests.cancel();
    pin.translating = false;
    pin.source = Default::default();
    pin.doc.set_ocr_doc(None);
    pin.doc
        .set_translation_layouts(&[], PinTransform::default());
    pin.doc.show_translated = false;
    pin.doc.translated_blocks.clear();
    pin.doc.clear_text_selection();
    pin.overlay_layouts.clear();
    pin.status_badge = None;
    if !pin.doc.annotations.has_masks() {
        pin.mosaiced_bitmap = None;
        return;
    }
    let m = pin
        .doc
        .annotations
        .apply_mosaics_to_image(&pin.doc.base_image);
    let m_disp =
        if m.width != pin.doc.display_image.width || m.height != pin.doc.display_image.height {
            m.downscale_to_max_dim(
                pin.doc
                    .display_image
                    .width
                    .max(pin.doc.display_image.height),
            )
        } else {
            m
        };
    pin.mosaiced_bitmap =
        SharedGpu::create_bitmap_bgra(&pin.surface.dc, m_disp.width, m_disp.height, &m_disp.pixels)
            .ok();
}

unsafe fn draw_selection_highlight_rects(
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

fn draw_pin_translation(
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
fn export_pin_final_image(pin: &LivePinWindow, gpu: &SharedGpu) -> Result<Arc<BgraImage>, String> {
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

fn commit_pin_text(pin: &mut LivePinWindow) {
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

fn build_pin_preview_annotation(pin: &LivePinWindow) -> Option<AnnotationItem> {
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

fn render_pin_window(pin: &LivePinWindow, gpu: &SharedGpu) {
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

fn build_pin_d2d_transform(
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

fn show_source_button(pin: &LivePinWindow) -> bool {
    !pin.source_label.is_empty()
        && !pin.doc.transform.collapsed
        && !pin.doc.editing_annotations
        && (pin.translating || !pin.overlay_layouts.is_empty())
        && pin.surface.width_px as f32 >= 100. * pin.surface.dpi / 96.
}

unsafe fn draw_pin_status_pill(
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

fn show_pin_context_menu(snap: &PinMenuSnapshot) -> i32 {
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

fn is_key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn read_pin_ime_string(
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

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

unsafe fn trigger_save_pin_modal(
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

unsafe extern "system" fn pin_wnd_proc(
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
                                .and_then(|img| copy_image_to_clipboard(hwnd, &img))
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
                                .and_then(|img| copy_image_to_clipboard(hwnd, &img))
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inverse_orientation_maps_back() {
        let r = RectPx::new(20, 30, 60, 70);
        for turns in 0..4 {
            for flip_h in [true, false] {
                for flip_v in [true, false] {
                    let tf = PinTransform {
                        rotation_quarter_turns: turns,
                        flip_h,
                        flip_v,
                        ..Default::default()
                    };
                    let (w, h) = tf.oriented_size(200, 110);
                    let m = build_pin_d2d_transform(200., 110., w as f32, h as f32, tf, 1.);
                    let project = |x: f32, y: f32| {
                        (
                            (x * m.M11 + y * m.M21 + m.M31) as i32,
                            (x * m.M12 + y * m.M22 + m.M32) as i32,
                        )
                    };
                    let (a, b) = project(20., 30.);
                    let (x, y) = project(60., 70.);
                    assert_eq!(
                        inverse_rect(
                            tf,
                            200,
                            110,
                            RectPx::new(a.min(x), b.min(y), a.max(x), b.max(y))
                        ),
                        r
                    );
                }
            }
        }
    }
    #[test]
    #[ignore = "使用隐藏的 Win32 贴图窗口与本地 WIC"]
    fn native_pin_archive_edit_close_restore() {
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, HWND_MESSAGE};
        let gpu = SharedGpu::new().unwrap();
        let tmp = std::env::temp_dir().join(format!("lumipin-pin-{}", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        let cfg = AppConfig {
            last_save_dir: tmp.to_string_lossy().into_owned(),
            pin_auto_local_ocr: false,
            ..Default::default()
        };
        let host = unsafe {
            CreateWindowExW(
                Default::default(),
                windows::core::w!("STATIC"),
                PCWSTR::null(),
                Default::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
        }
        .unwrap();
        let mut mgr = PinWindowManager::new(host);
        let mut doc = PinDocument::new(
            PinId(0),
            BgraImage::new_solid(320, 200, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        doc.annotations.push_item(
            AnnotationStyle {
                mosaic_mode: crate::annotate::MosaicMode::Solid,
                r: 15,
                g: 23,
                b: 42,
                ..Default::default()
            },
            AnnotationKind::MosaicRect {
                x0: 0.,
                y0: 0.,
                x1: 40.,
                y1: 40.,
            },
        );
        assert_eq!(
            recognition_snapshot(&doc).get_rgba(10, 10),
            Some((15, 23, 42, 255))
        );
        mgr.spawn_pin(&gpu, &cfg, doc, Vec::new()).unwrap();
        let gpu = SharedGpu::new().unwrap();
        mgr.rebind_surfaces(&gpu).unwrap();
        let key = mgr.active_hwnds()[0];
        let h = mgr.pins[&key].hwnd;
        IO.flush();
        let mut paths = Vec::new();
        mgr.drain_async_events(Some(&gpu), |r| paths.push(r.unwrap()));
        assert_eq!(paths.len(), 1);
        let png = decode_image_wic(&std::fs::read(&paths[0]).unwrap()).unwrap();
        assert_eq!(png.get_rgba(10, 10), Some((15, 23, 42, 255)));
        assert_eq!(png.get_rgba(319, 199), Some((255, 255, 255, 255)));
        mgr.pins.get_mut(&key).unwrap().doc.editing_annotations = true;
        let send = |mgr: &mut PinWindowManager, msg, wp, lp| {
            mgr.bind_thread_context(&gpu, &cfg);
            unsafe {
                SendMessageW(h, msg, WPARAM(wp), LPARAM(lp));
            }
            PinWindowManager::unbind_thread_context();
        };
        send(&mut mgr, WM_ACTIVATE, 1, 0);
        assert!(mgr.pins[&key].focused);
        send(&mut mgr, WM_ACTIVATE, 0, 0);
        assert!(!mgr.pins[&key].focused);
        send(&mut mgr, WM_LBUTTONDBLCLK, 0, 0);
        assert_eq!(mgr.pins[&key].surface.width_px, 76);
        send(&mut mgr, WM_LBUTTONDBLCLK, 0, 0);
        assert_eq!(mgr.pins[&key].surface.width_px, 320);
        send(&mut mgr, WM_KEYDOWN, b'3' as usize, 0);
        send(&mut mgr, WM_LBUTTONDOWN, 0, (70 << 16) | 80);
        send(&mut mgr, WM_LBUTTONUP, 0, (120 << 16) | 180);
        send(&mut mgr, WM_DPICHANGED, 192, 0);
        assert_eq!(mgr.pins[&key].surface.dpi, 192.);
        let before = mgr.pins[&key].doc.annotations.items[1].style.stroke_width;
        send(&mut mgr, WM_MOUSEWHEEL, 120 << 16, 0);
        assert!(mgr.pins[&key].doc.annotations.items[1].style.stroke_width > before);
        send(&mut mgr, WM_KEYDOWN, b'7' as usize, 0);
        send(&mut mgr, WM_LBUTTONDOWN, 0, (130 << 16) | 90);
        send(&mut mgr, WM_CHAR, '测' as usize, 0);
        send(&mut mgr, WM_LBUTTONDOWN, 0, (155 << 16) | 180);
        assert!(matches!(
            mgr.pins[&key].doc.annotations.items[2].kind,
            AnnotationKind::Text { .. }
        ));
        send(&mut mgr, WM_CLOSE, 0, 0);
        assert_eq!(mgr.active_count(), 0);
        assert!(mgr.restore_last_closed(&gpu, &cfg).unwrap());
        IO.flush();
        mgr.drain_async_events(Some(&gpu), |r| paths.push(r.unwrap()));
        assert_eq!(paths.len(), 1);
        let restored = &mgr.pins.values().next().unwrap().doc.base_image;
        assert_eq!(restored.get_rgba(10, 10), Some((15, 23, 42, 255)));
        assert!(restored.pixels != png.pixels);
        let key = mgr.active_hwnds()[0];
        mgr.close_pin(key, &gpu);
        IO.flush();
        mgr.drain_async_events(Some(&gpu), |r| paths.push(r.unwrap()));
        assert!(!mgr.closed_history.entries[0].png_bytes.is_empty());
        mgr.closed_history.entries[0].closed_at -= std::time::Duration::from_secs(601);
        mgr.prune_history();
        assert!(mgr.closed_history.is_empty());
        mgr.close_all_pins();
        unsafe {
            DestroyWindow(host).unwrap();
        }
        std::fs::remove_file(&paths[0]).unwrap();
        std::fs::remove_dir(tmp).unwrap();
    }

    #[test]
    #[ignore = "使用隐藏的 Win32 贴图窗口测试自由划选文字手势，不修改用户剪贴板"]
    fn native_pin_free_text_selection_gestures() {
        use crate::ocr::{OcrLine, OcrWord};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, HWND_MESSAGE};
        let gpu = SharedGpu::new().unwrap();
        let tmp = std::env::temp_dir().join(format!("lumipin-pinsel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).unwrap();
        let cfg = AppConfig {
            last_save_dir: tmp.to_string_lossy().into_owned(),
            pin_auto_local_ocr: false,
            ..Default::default()
        };
        let host = unsafe {
            CreateWindowExW(
                Default::default(),
                windows::core::w!("STATIC"),
                PCWSTR::null(),
                Default::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
        }
        .unwrap();
        let mut mgr = PinWindowManager::new(host);
        let mut doc = PinDocument::new(
            PinId(0),
            BgraImage::new_solid(320, 180, 255, 255, 255, 255),
            PointPx::new(0, 0),
        );
        doc.set_ocr_doc(Some(OcrDocument {
            lines: vec![OcrLine {
                rect_px: RectPx::new(20, 24, 200, 52),
                text: "你好世界测试".to_string(),
                words: vec![OcrWord {
                    rect_px: RectPx::new(20, 24, 200, 52),
                    text: "你好世界测试".to_string(),
                }],
            }],
            blocks: vec![],
            detected_language: Some("zh-Hans".to_string()),
        }));
        mgr.spawn_pin(&gpu, &cfg, doc, Vec::new()).unwrap();
        IO.flush();
        let mut saved = Vec::new();
        mgr.drain_async_events(Some(&gpu), |r| saved.push(r.unwrap()));
        let key = mgr.active_hwnds()[0];
        let h = mgr.pins[&key].hwnd;
        let send = |mgr: &mut PinWindowManager, msg, wp, lp| {
            mgr.bind_thread_context(&gpu, &cfg);
            unsafe {
                SendMessageW(h, msg, WPARAM(wp), LPARAM(lp));
            }
            PinWindowManager::unbind_thread_context();
        };

        // 1. 在“世界”两个字上拖拽划选
        let g_shi = mgr.pins[&key].doc.ocr_glyphs[2].rect_px;
        let g_jie = mgr.pins[&key].doc.ocr_glyphs[3].rect_px;
        let (x0, y0) = (
            (g_shi.left + g_shi.right) / 2,
            (g_shi.top + g_shi.bottom) / 2,
        );
        let (x1, y1) = (
            (g_jie.left + g_jie.right) / 2,
            (g_jie.top + g_jie.bottom) / 2,
        );
        send(&mut mgr, WM_LBUTTONDOWN, 0, ((y0 << 16) | x0) as isize);
        send(&mut mgr, WM_MOUSEMOVE, 0, ((y1 << 16) | x1) as isize);
        send(&mut mgr, WM_LBUTTONUP, 0, ((y1 << 16) | x1) as isize);
        assert_eq!(mgr.pins[&key].doc.selected_text().as_deref(), Some("世界"));
        assert!(mgr.pins[&key]
            .status_badge
            .as_deref()
            .is_some_and(|s| s.contains("已选 2 字")));

        // 2. 按 T 进入自由划选模式，再按 Esc 分级退出：先清选区 -> 再退模式 -> 不关闭贴图
        send(&mut mgr, WM_KEYDOWN, b'T' as usize, 0);
        assert!(mgr.pins[&key].doc.text_select_mode);
        send(&mut mgr, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0);
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(mgr.pins[&key].doc.selected_text(), None);
        assert!(mgr.pins[&key].doc.text_select_mode);
        send(&mut mgr, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0);
        assert_eq!(mgr.active_count(), 1);
        assert!(!mgr.pins[&key].doc.text_select_mode);

        // 3. 空白处双击折叠并还原
        send(&mut mgr, WM_LBUTTONDBLCLK, 0, ((150 << 16) | 280) as isize);
        assert!(mgr.pins[&key].doc.transform.collapsed);
        send(&mut mgr, WM_LBUTTONDBLCLK, 0, ((20 << 16) | 20) as isize);
        assert!(!mgr.pins[&key].doc.transform.collapsed);

        // 4. 再按 Esc 关闭贴图
        send(&mut mgr, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0);
        assert_eq!(mgr.active_count(), 0);

        unsafe {
            DestroyWindow(host).unwrap();
        }
        for p in saved {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir_all(tmp);
    }
}
