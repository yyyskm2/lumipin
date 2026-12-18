//! 悬浮贴图（Pin）独立窗口实现（共享 GPU、ValidateRect 零死循环、可激活快捷键、防重入模态、
//! 统一 base_image 坐标系、旋转扶正重译、单调请求号防乱序、二次标注实时预览与离线划词 OCR）。

use crate::annotate::render::{bake_document_to_bgra, draw_annotations_d2d_layered};
use crate::annotate::{AnnotationItem, AnnotationKind, AnnotationStyle, AnnotationTool};
use crate::config::AppConfig;
use crate::coords::PointPx;
use crate::ocr::winrt_ocr::WinRtOcrBackend;
use crate::ocr::{OcrBackend, OcrDocument};
use crate::pin::{ClosedPinHistory, PinDocument, PinHitZone, PinId, PinTranslatedBlock};
use crate::translate::http::WinHttpTransport;
use crate::translate::overlay_layout::{
    draw_translation_overlay_d2d, layout_translation_overlay, OverlayBlockLayout,
};
use crate::translate::{TranslateDispatcher, TARGET_LANGUAGES};
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, decode_image_wic, encode_png_wic,
    save_image_wic, show_save_image_dialog, BgraImage,
};
use crate::win::gpu::{apply_lumina_acrylic_style, rgba, SharedGpu, WindowRenderSurface};
use crate::win::{to_wide_null, WM_APP_PIN_EVENT};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread;
use windows::core::PCWSTR;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_F3, VK_MENU, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetWindowLongW, GetWindowRect, LoadCursorW, PostMessageW, RegisterClassW,
    SetCursor, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
    ShowWindow, TrackPopupMenuEx, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_IBEAM, IDC_SIZEALL, LWA_ALPHA, MF_CHECKED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const PIN_WINDOW_CLASS: &str = "LumiPin_PinWindowClass";

/// 后台异步贴图事件（本地离线预 OCR 完成 / 主动原位翻译完成，携带单调 `request_id` 防乱序）。
pub enum PinAsyncEvent {
    LocalOcrReady {
        pin_id: PinId,
        doc: OcrDocument,
    },
    TranslateReady {
        pin_id: PinId,
        request_id: u64,
        target_lang: String,
        ocr_doc: OcrDocument,
        layouts: Vec<OverlayBlockLayout>,
        blocks: Vec<PinTranslatedBlock>,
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
    overlay_layouts: Vec<OverlayBlockLayout>,
    target_lang: String,
    latest_translate_req_id: u64,
    active_tool: AnnotationTool,
    active_style: AnnotationStyle,
    dragging_window: bool,
    drag_start_screen: POINT,
    drag_start_win_pos: PointPx,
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
    show_translated: bool,
    target_lang: String,
    editing_annotations: bool,
    click_through: bool,
    shadow_enabled: bool,
}

thread_local! {
    static ACTIVE_MANAGER_PTR: RefCell<*mut PinWindowManager> = const { RefCell::new(std::ptr::null_mut()) };
    static ACTIVE_GPU_PTR: RefCell<*const SharedGpu> = const { RefCell::new(std::ptr::null()) };
    static ACTIVE_CONFIG_PTR: RefCell<*const AppConfig> = const { RefCell::new(std::ptr::null()) };
    static PIN_IN_MODAL: Cell<bool> = const { Cell::new(false) };
}

impl PinWindowManager {
    pub fn new(host_hwnd: HWND) -> Self {
        let (async_tx, async_rx) = mpsc::channel();
        Self {
            host_hwnd,
            class_registered: false,
            next_id: 1,
            pins: HashMap::new(),
            all_visible: true,
            closed_history: ClosedPinHistory::default(),
            async_tx,
            async_rx,
        }
    }

    pub fn bind_thread_context(&mut self, gpu: &SharedGpu, cfg: &AppConfig) {
        ACTIVE_MANAGER_PTR.with(|p| *p.borrow_mut() = self as *mut PinWindowManager);
        ACTIVE_GPU_PTR.with(|p| *p.borrow_mut() = gpu as *const SharedGpu);
        ACTIVE_CONFIG_PTR.with(|p| *p.borrow_mut() = cfg as *const AppConfig);
    }

    pub fn unbind_thread_context() {
        ACTIVE_MANAGER_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
        ACTIVE_GPU_PTR.with(|p| *p.borrow_mut() = std::ptr::null());
        ACTIVE_CONFIG_PTR.with(|p| *p.borrow_mut() = std::ptr::null());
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
        mut doc: PinDocument,
        initial_layouts: Vec<OverlayBlockLayout>,
    ) -> Result<PinId, String> {
        self.ensure_class_registered()?;
        let pin_id = PinId(self.next_id);
        self.next_id += 1;
        doc.id = pin_id;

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
        let mosaiced_bitmap = if doc.annotations.is_empty() {
            None
        } else {
            let m = doc.annotations.apply_mosaics_to_image(&doc.base_image);
            let m_disp = if m.width != doc.display_image.width || m.height != doc.display_image.height
            {
                m.downscale_to_max_dim(doc.display_image.width.max(doc.display_image.height))
            } else {
                m
            };
            SharedGpu::create_bitmap_bgra(&surface.dc, m_disp.width, m_disp.height, &m_disp.pixels)
                .ok()
        };

        let should_pre_ocr = cfg.pin_auto_local_ocr && doc.ocr_doc.is_none();
        let bg_image = if should_pre_ocr {
            Some(doc.base_image.clone())
        } else {
            None
        };

        let live = LivePinWindow {
            hwnd,
            doc,
            surface,
            base_bitmap,
            mosaiced_bitmap,
            overlay_layouts: initial_layouts,
            target_lang: cfg.target_lang.clone(),
            latest_translate_req_id: 0,
            active_tool: AnnotationTool::Arrow,
            active_style: AnnotationStyle::default(),
            dragging_window: false,
            drag_start_screen: POINT::default(),
            drag_start_win_pos: PointPx::default(),
            selecting_text: false,
            sel_start_view: (0.0, 0.0),
            sel_curr_view: (0.0, 0.0),
            drawing_annotation: false,
            draw_start_base: (0.0, 0.0),
            draw_curr_base: (0.0, 0.0),
            draw_points: Vec::new(),
            status_badge: None,
        };

        render_pin_window(&live, gpu);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        self.pins.insert(hwnd.0 as isize, live);
        self.all_visible = true;

        // 贴图后台自动预 OCR：强制仅走纯本地离线 WinRtOcrBackend（严禁触碰云端 API）！
        if let Some(img) = bg_image {
            let tx = self.async_tx.clone();
            let host = self.host_hwnd.0 as isize;
            thread::spawn(move || {
                let local_backend = WinRtOcrBackend;
                if local_backend.is_local_offline() {
                    if let Ok(ocr_doc) = local_backend.recognize(&img, "auto") {
                        let _ = tx.send(PinAsyncEvent::LocalOcrReady {
                            pin_id,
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
                }
            });
        }

        Ok(pin_id)
    }

    /// 消费后台预 OCR 或贴图原位翻译异步结果并刷新对应贴图（带 `request_id` 乱序保护与 `ocr_doc` 回填）。
    pub fn drain_async_events(&mut self, gpu: &SharedGpu) {
        while let Ok(ev) = self.async_rx.try_recv() {
            match ev {
                PinAsyncEvent::LocalOcrReady { pin_id, doc } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if pin.doc.ocr_doc.is_none() {
                            pin.doc.ocr_doc = Some(doc);
                            render_pin_window(pin, gpu);
                        }
                    }
                }
                PinAsyncEvent::TranslateReady {
                    pin_id,
                    request_id,
                    target_lang,
                    ocr_doc,
                    layouts,
                    blocks,
                } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if request_id != pin.latest_translate_req_id {
                            continue;
                        }
                        pin.target_lang = target_lang;
                        pin.doc.ocr_doc = Some(ocr_doc);
                        pin.overlay_layouts = layouts;
                        pin.doc.translated_blocks = blocks;
                        pin.doc.show_translated = true;
                        pin.status_badge = Some("译图 (Tab 对比原图)".to_string());
                        render_pin_window(pin, gpu);
                    }
                }
                PinAsyncEvent::TranslateFailed {
                    pin_id,
                    request_id,
                    error,
                } => {
                    if let Some(pin) = self.pins.values_mut().find(|p| p.doc.id == pin_id) {
                        if request_id != pin.latest_translate_req_id {
                            continue;
                        }
                        pin.status_badge = Some(format!("翻译失败: {error}"));
                        render_pin_window(pin, gpu);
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
        let img = decode_image_wic(&entry.png_bytes)?;
        let doc = PinDocument::new(PinId(0), img, entry.screen_pos_px);
        self.spawn_pin(gpu, cfg, doc, Vec::new())?;
        Ok(true)
    }

    pub fn close_pin(&mut self, hwnd_raw: isize, gpu: &SharedGpu) {
        if let Some(pin) = self.pins.remove(&hwnd_raw) {
            if let Ok(png) = encode_png_wic(&pin.doc.base_image) {
                self.closed_history.push(png, pin.doc.screen_pos_px);
            }
            unsafe {
                let _ = DestroyWindow(pin.hwnd);
            }
        }
        if self.pins.is_empty() {
            gpu.trim_memory();
        }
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

    /// 触发单张贴图异步原位翻译（若当前贴图经过旋转/翻转，自动扶正烘焙底图再识别，并分配单调 `request_id`）。
    fn trigger_pin_translate(&mut self, hwnd_raw: isize, cfg: &AppConfig, target_lang: String) {
        let Some(pin) = self.pins.get_mut(&hwnd_raw) else {
            return;
        };
        // 若用户把歪图/竖图旋转或翻转扶正后再点翻译，先将当前朝向正向烘焙为底图并清零变换，确保 OCR 与译文方向端正！
        if pin.doc.transform.rotation_quarter_turns != 0
            || pin.doc.transform.flip_h
            || pin.doc.transform.flip_v
        {
            let oriented = pin.doc.base_image.transformed(
                pin.doc.transform.rotation_quarter_turns,
                pin.doc.transform.flip_h,
                pin.doc.transform.flip_v,
            );
            let disp = if oriented.width > crate::pin::MAX_GPU_TEXTURE_DIM
                || oriented.height > crate::pin::MAX_GPU_TEXTURE_DIM
            {
                oriented.downscale_to_max_dim(crate::pin::MAX_GPU_TEXTURE_DIM)
            } else {
                oriented.clone()
            };
            if let Ok(new_bmp) = SharedGpu::create_bitmap_bgra(
                &pin.surface.dc,
                disp.width,
                disp.height,
                &disp.pixels,
            ) {
                pin.doc.base_image = oriented;
                pin.doc.display_image = disp;
                pin.base_bitmap = new_bmp;
                pin.mosaiced_bitmap = None;
                pin.doc.transform.rotation_quarter_turns = 0;
                pin.doc.transform.flip_h = false;
                pin.doc.transform.flip_v = false;
                pin.doc.ocr_doc = None;
                pin.doc.translated_blocks.clear();
                pin.overlay_layouts.clear();
                sync_pin_window_geometry(pin, None);
            }
        }

        pin.latest_translate_req_id += 1;
        let request_id = pin.latest_translate_req_id;
        let pin_id = pin.doc.id;
        let base_img = pin.doc.base_image.clone();
        let src_lang = cfg.source_lang.clone();
        let cfg_clone = cfg.clone();
        let tx = self.async_tx.clone();
        let host = self.host_hwnd.0 as isize;
        pin.status_badge = Some("正在原位翻译...".to_string());

        thread::spawn(move || {
            let ocr_res = match cfg_clone.ocr_engine {
                crate::config::OcrEngineKind::WinRt => {
                    WinRtOcrBackend.recognize(&base_img, &src_lang)
                }
                kind => {
                    let backend = crate::ocr::custom_vision::CustomVisionOcrBackend::new(
                        kind,
                        cfg_clone.vision_ocr_api.clone(),
                        Arc::new(WinHttpTransport),
                    );
                    backend.recognize(&base_img, &src_lang)
                }
            };
            match ocr_res {
                Ok(ocr_doc) if !ocr_doc.blocks.is_empty() => {
                    let texts: Vec<String> =
                        ocr_doc.blocks.iter().map(|b| b.text.clone()).collect();
                    let mut disp = TranslateDispatcher::new_shared(Arc::new(WinHttpTransport));
                    let rid = disp.next_request_id();
                    match disp.translate_blocks(rid, &texts, &src_lang, &target_lang, &cfg_clone) {
                        Ok(out) => {
                            let layouts = layout_translation_overlay(
                                &base_img,
                                &ocr_doc.blocks,
                                &out.translations,
                            );
                            let blocks = layouts
                                .iter()
                                .map(|l| PinTranslatedBlock {
                                    block_id: l.block_id,
                                    rect_px: l.render_rect_px,
                                    original_text: l.original_text.clone(),
                                    translated_text: l.translated_text.clone(),
                                })
                                .collect();
                            let _ = tx.send(PinAsyncEvent::TranslateReady {
                                pin_id,
                                request_id,
                                target_lang,
                                ocr_doc,
                                layouts,
                                blocks,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(PinAsyncEvent::TranslateFailed {
                                pin_id,
                                request_id,
                                error: e,
                            });
                        }
                    }
                }
                Ok(_) => {
                    let _ = tx.send(PinAsyncEvent::TranslateFailed {
                        pin_id,
                        request_id,
                        error: "未检测到可翻译文字".to_string(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(PinAsyncEvent::TranslateFailed {
                        pin_id,
                        request_id,
                        error: e,
                    });
                }
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(host as *mut c_void),
                    WM_APP_PIN_EVENT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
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

fn sync_pin_window_geometry(pin: &mut LivePinWindow, anchor_cursor: Option<POINT>) {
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

    pin.doc.screen_pos_px = PointPx::new(new_x, new_y);
    let dpi = unsafe { GetDpiForWindow(pin.hwnd).max(96) as f32 };
    let z = if pin.doc.transform.topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        let _ = SetWindowPos(
            pin.hwnd,
            z,
            new_x,
            new_y,
            new_w as i32,
            new_h as i32,
            SWP_NOACTIVATE,
        );
    }
    let _ = pin.surface.resize(new_w, new_h, dpi);
}

fn rebuild_mosaiced_bitmap(pin: &mut LivePinWindow) {
    if pin.doc.annotations.is_empty() {
        pin.mosaiced_bitmap = None;
        return;
    }
    let m = pin.doc.annotations.apply_mosaics_to_image(&pin.doc.base_image);
    let m_disp = if m.width != pin.doc.display_image.width || m.height != pin.doc.display_image.height
    {
        m.downscale_to_max_dim(pin.doc.display_image.width.max(pin.doc.display_image.height))
    } else {
        m
    };
    pin.mosaiced_bitmap =
        SharedGpu::create_bitmap_bgra(&pin.surface.dc, m_disp.width, m_disp.height, &m_disp.pixels)
            .ok();
}

fn export_pin_final_image(pin: &LivePinWindow, gpu: &SharedGpu) -> Result<BgraImage, String> {
    let show_trans = pin.doc.show_translated && !pin.overlay_layouts.is_empty();
    let baked = bake_document_to_bgra(gpu, &pin.doc.base_image, &pin.doc.annotations, |dc| {
        if show_trans {
            draw_translation_overlay_d2d(dc, &gpu.dwrite_factory, &pin.overlay_layouts, &[]);
        }
    })?;
    Ok(baked.transformed(
        pin.doc.transform.rotation_quarter_turns,
        pin.doc.transform.flip_h,
        pin.doc.transform.flip_v,
    ))
}

fn build_pin_preview_annotation(pin: &LivePinWindow) -> Option<AnnotationItem> {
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
        _ => AnnotationKind::Arrow {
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

        if pin.doc.transform.collapsed {
            let dest = D2D_RECT_F {
                left: 3.0,
                top: 3.0,
                right: w_dip - 3.0,
                bottom: h_dip - 3.0,
            };
            dc.DrawBitmap(
                &pin.base_bitmap,
                Some(&dest),
                1.0,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
            let accent = rgba(37, 99, 235, 0.85);
            if let Ok(b) = dc.CreateSolidColorBrush(&accent, None) {
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 1.0,
                        top: 1.0,
                        right: w_dip - 1.0,
                        bottom: h_dip - 1.0,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                };
                dc.DrawRoundedRectangle(&rr, &b, 2.0, None);
            }
            let _ = dc.EndDraw(None, None);
            pin.surface.present(gpu);
            return;
        }

        // 统一以 base_image 物理尺寸为文档坐标系（即使超长图降采样为 display_image 也 100% 对齐标注/划词/译文）。
        let bw = pin.doc.base_image.width.max(1) as f32;
        let bh = pin.doc.base_image.height.max(1) as f32;
        let tf = pin.doc.transform;
        let (ow, oh) = tf.oriented_size(pin.doc.base_image.width, pin.doc.base_image.height);
        let eff_scale = tf.scale / scale_dpi;
        let m = build_pin_d2d_transform(
            bw,
            bh,
            ow as f32,
            oh as f32,
            tf.rotation_quarter_turns,
            tf.flip_h,
            tf.flip_v,
            eff_scale,
        );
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
        let bmp_ref = pin.mosaiced_bitmap.as_ref().unwrap_or(&pin.base_bitmap);
        dc.DrawBitmap(bmp_ref, Some(&img_rect), 1.0, interp, None, None);

        if pin.doc.show_translated && !pin.overlay_layouts.is_empty() {
            draw_translation_overlay_d2d(
                dc,
                &gpu.dwrite_factory,
                &pin.overlay_layouts,
                &pin.doc.selected_translated_blocks,
            );
        } else if !pin.doc.selected_ocr_lines.is_empty() {
            if let Some(ref ocr) = pin.doc.ocr_doc {
                let hi = rgba(37, 99, 235, 0.28);
                if let Ok(hb) = dc.CreateSolidColorBrush(&hi, None) {
                    for &idx in &pin.doc.selected_ocr_lines {
                        if let Some(line) = ocr.lines.get(idx) {
                            let r = line.rect_px;
                            dc.FillRectangle(
                                &D2D_RECT_F {
                                    left: r.left as f32,
                                    top: r.top as f32,
                                    right: r.right as f32,
                                    bottom: r.bottom as f32,
                                },
                                &hb,
                            );
                        }
                    }
                }
            }
        }

        let preview = build_pin_preview_annotation(pin);
        draw_annotations_d2d_layered(
            dc,
            gpu,
            &pin.doc.annotations,
            preview.as_ref(),
            Some((pin.doc.base_image.width, pin.doc.base_image.height)),
            pin.doc.editing_annotations,
        );

        dc.SetTransform(&Matrix3x2::identity());
        let border_c = if pin.doc.editing_annotations {
            rgba(37, 99, 235, 0.92)
        } else if pin.doc.transform.shadow_enabled {
            rgba(15, 23, 42, 0.22)
        } else {
            rgba(0, 0, 0, 0.0)
        };
        if border_c.a > 0.01 {
            if let Ok(bb) = dc.CreateSolidColorBrush(&border_c, None) {
                let b_w = if pin.doc.editing_annotations { 2.0 } else { 1.0 };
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

        if let Some(ref badge) = pin.status_badge {
            draw_pin_status_pill(dc, &gpu.dwrite_factory, w_dip, badge);
        }

        let _ = dc.EndDraw(None, None);
        pin.surface.present(gpu);
    }
}

fn build_pin_d2d_transform(
    bw: f32,
    bh: f32,
    ow: f32,
    oh: f32,
    turns: u8,
    flip_h: bool,
    flip_v: bool,
    scale: f32,
) -> Matrix3x2 {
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
            |id: usize, label: &str, flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS| {
                let w = to_wide_null(label);
                let _ = AppendMenuW(hmenu, flags, id, PCWSTR(w.as_ptr()));
            };
        add(201, "复制图像 (Ctrl+C)", MF_STRING);
        add(202, "保存图片... (Ctrl+S)", MF_STRING);
        add(203, "复制全部 OCR 文字", MF_STRING);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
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
            let _ = AppendMenuW(hmenu, MF_POPUP, lang_sub.0 as usize, PCWSTR(sub_lbl.as_ptr()));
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
    if PIN_IN_MODAL.with(|f| f.get()) {
        return;
    }
    // 在进入模态保存对话框前先导出图像并释放所有 &mut 借用，彻底避免嵌套消息循环别名 UB。
    let export_res = {
        let mgr = &*mgr_ptr;
        mgr.pins.get(&key).map(|p| export_pin_final_image(p, gpu))
    };
    let Some(Ok(img)) = export_res else {
        return;
    };
    let def_dir = if cfg.last_save_dir.is_empty() {
        None
    } else {
        Some(PathBuf::from(&cfg.last_save_dir))
    };
    PIN_IN_MODAL.with(|f| f.set(true));
    let chosen = show_save_image_dialog(hwnd, def_dir.as_deref(), "LumiPin.png");
    PIN_IN_MODAL.with(|f| f.set(false));
    if let Some(path) = chosen {
        let _ = save_image_wic(&img, &path);
    }
}

unsafe extern "system" fn pin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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
        let mgr = &*mgr_ptr;
        if let Some(pin) = mgr.pins.get(&key) {
            render_pin_window(pin, gpu);
        }
        return LRESULT(0);
    }

    // 模态菜单/保存对话框期间仅响应重绘，拒绝任何修改状态的重入，彻底避免别名 UB。
    if PIN_IN_MODAL.with(|f| f.get()) {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    match msg {
        WM_RBUTTONUP => {
            let snap_opt = {
                let mgr = &*mgr_ptr;
                mgr.pins.get(&key).map(|pin| PinMenuSnapshot {
                    hwnd: pin.hwnd,
                    has_layouts: !pin.overlay_layouts.is_empty(),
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
            PIN_IN_MODAL.with(|f| f.set(true));
            let cmd = show_pin_context_menu(&snap);
            PIN_IN_MODAL.with(|f| f.set(false));

            if cmd == 202 {
                trigger_save_pin_modal(hwnd, key, mgr_ptr, gpu, cfg);
                return LRESULT(0);
            }

            let mgr = &mut *mgr_ptr;
            match cmd {
                201 => {
                    if let Some(pin) = mgr.pins.get(&key) {
                        if let Ok(img) = export_pin_final_image(pin, gpu) {
                            let _ = copy_image_to_clipboard(&img);
                        }
                    }
                }
                203 => {
                    if let Some(pin) = mgr.pins.get(&key) {
                        let text = if pin.doc.show_translated
                            && !pin.doc.translated_blocks.is_empty()
                        {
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
                            let _ = copy_text_to_clipboard(&text);
                        }
                    }
                }
                204 => {
                    let lang = mgr
                        .pins
                        .get(&key)
                        .map(|p| p.target_lang.clone())
                        .unwrap_or_else(|| cfg.target_lang.clone());
                    mgr.trigger_pin_translate(key, cfg, lang);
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
                        pin.status_badge = if pin.doc.editing_annotations {
                            Some("二次标注中 (1矩 2圆 3箭头 4笔 6码 8序号 Esc退出)".to_string())
                        } else {
                            None
                        };
                        render_pin_window(pin, gpu);
                    }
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
                        pin.status_badge = Some("100%".to_string());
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
                213 => mgr.close_pin(key, gpu),
                c if c >= 400 && (c - 400) < TARGET_LANGUAGES.len() as i32 => {
                    let (code, _) = TARGET_LANGUAGES[(c - 400) as usize];
                    mgr.trigger_pin_translate(key, cfg, code.to_string());
                    if let Some(pin) = mgr.pins.get(&key) {
                        render_pin_window(pin, gpu);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mgr = &*mgr_ptr;
            if let Some(pin) = mgr.pins.get(&key) {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                let vx = (pt.x - rc.left) as f32;
                let vy = (pt.y - rc.top) as f32;
                let cursor_id = match pin.doc.hit_zone(vx, vy, is_key_down(VK_MENU.0)) {
                    PinHitZone::SelectText => IDC_IBEAM,
                    PinHitZone::EditAnnotation => IDC_CROSS,
                    PinHitZone::DragWindow => IDC_SIZEALL,
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDBLCLK => {
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                pin.doc.transform.collapsed = !pin.doc.transform.collapsed;
                pin.status_badge = None;
                sync_pin_window_geometry(pin, None);
                render_pin_window(pin, gpu);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (vx, vy) = lparam_xy(lparam);
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                let zone = pin.doc.hit_zone(vx, vy, is_key_down(VK_MENU.0));
                let _ = SetCapture(hwnd);
                match zone {
                    PinHitZone::DragWindow => {
                        pin.dragging_window = true;
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        pin.drag_start_screen = pt;
                        pin.drag_start_win_pos = pin.doc.screen_pos_px;
                    }
                    PinHitZone::SelectText => {
                        pin.selecting_text = true;
                        pin.sel_start_view = (vx, vy);
                        pin.sel_curr_view = (vx, vy);
                        pin.doc.select_text_in_view_rect(vx, vy, vx + 2.0, vy + 2.0);
                        render_pin_window(pin, gpu);
                    }
                    PinHitZone::EditAnnotation => {
                        let (bx, by) = pin.doc.transform.view_to_base_px(
                            vx,
                            vy,
                            pin.doc.base_image.width,
                            pin.doc.base_image.height,
                        );
                        if pin.active_tool == AnnotationTool::StepNumber {
                            let num = pin.doc.annotations.next_step_number();
                            pin.doc.annotations.push_item(
                                pin.active_style,
                                AnnotationKind::StepNumber {
                                    cx: bx,
                                    cy: by,
                                    number: num,
                                    radius: 14.0,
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
                if pin.dragging_window {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let nx = pin.drag_start_win_pos.x + (pt.x - pin.drag_start_screen.x);
                    let ny = pin.drag_start_win_pos.y + (pt.y - pin.drag_start_screen.y);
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
                } else if pin.selecting_text {
                    pin.sel_curr_view = (vx, vy);
                    pin.doc.select_text_in_view_rect(
                        pin.sel_start_view.0,
                        pin.sel_start_view.1,
                        vx,
                        vy,
                    );
                    render_pin_window(pin, gpu);
                } else if pin.drawing_annotation {
                    let (bx, by) = pin.doc.transform.view_to_base_px(
                        vx,
                        vy,
                        pin.doc.base_image.width,
                        pin.doc.base_image.height,
                    );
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
                if pin.selecting_text {
                    pin.selecting_text = false;
                    pin.doc.select_text_in_view_rect(
                        pin.sel_start_view.0,
                        pin.sel_start_view.1,
                        vx,
                        vy,
                    );
                    render_pin_window(pin, gpu);
                }
                if pin.drawing_annotation {
                    pin.drawing_annotation = false;
                    let (bx, by) = pin.doc.transform.view_to_base_px(
                        vx,
                        vy,
                        pin.doc.base_image.width,
                        pin.doc.base_image.height,
                    );
                    pin.draw_curr_base = (bx, by);
                    let moved_enough = (bx - pin.draw_start_base.0)
                        .hypot(by - pin.draw_start_base.1)
                        >= 3.0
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
                    pin.draw_points.clear();
                    render_pin_window(pin, gpu);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            let mgr = &mut *mgr_ptr;
            if let Some(pin) = mgr.pins.get_mut(&key) {
                if is_key_down(VK_CONTROL.0) {
                    pin.doc.transform.adjust_opacity(delta * 0.08);
                    apply_window_opacity(hwnd, pin.doc.transform.opacity);
                    pin.status_badge = Some(format!(
                        "透明度 {}%",
                        (pin.doc.transform.opacity * 100.0).round() as i32
                    ));
                    render_pin_window(pin, gpu);
                } else if !pin.doc.transform.collapsed {
                    let factor = if delta > 0.0 { 1.1 } else { 1.0 / 1.1 };
                    pin.doc.transform.zoom_by_factor(factor);
                    let mut cur = POINT::default();
                    let _ = GetCursorPos(&mut cur);
                    sync_pin_window_geometry(pin, Some(cur));
                    pin.status_badge = Some(format!(
                        "{}%",
                        (pin.doc.transform.scale * 100.0).round() as i32
                    ));
                    render_pin_window(pin, gpu);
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
            if ctrl && vk == b'S' as u32 {
                trigger_save_pin_modal(hwnd, key, mgr_ptr, gpu, cfg);
                return LRESULT(0);
            }
            let mgr = &mut *mgr_ptr;
            if vk == VK_ESCAPE.0 as u32 {
                let exit_edit = mgr.pins.get_mut(&key).is_some_and(|p| {
                    if p.doc.editing_annotations {
                        p.doc.editing_annotations = false;
                        p.status_badge = None;
                        render_pin_window(p, gpu);
                        true
                    } else {
                        false
                    }
                });
                if !exit_edit {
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
            if ctrl && vk == b'C' as u32 {
                if let Some(pin) = mgr.pins.get_mut(&key) {
                    if let Some(sel) = pin.doc.selected_text() {
                        let _ = copy_text_to_clipboard(&sel);
                        pin.status_badge = Some("已复制划选文字".to_string());
                    } else if let Ok(img) = export_pin_final_image(pin, gpu) {
                        let _ = copy_image_to_clipboard(&img);
                        pin.status_badge = Some("已复制贴图".to_string());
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
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
