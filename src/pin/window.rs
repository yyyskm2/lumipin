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
    copy_owned_image, copy_text_to_clipboard, decode_image_wic, encode_png_wic, save_image_wic,
    show_save_image_dialog, BgraImage,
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

mod geometry;
use geometry::*;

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

mod render;
use render::*;

mod input;
use input::*;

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
