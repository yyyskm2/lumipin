//! LumiPin 主程序入口：单进程单实例常驻、按需懒初始化 GPU、热键/托盘调度、截屏/贴图/长截图/原位翻译与设置中心全链路闭环。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use lumipin::capture::capture_virtual_desktop;
use lumipin::capture::detect::collect_visible_window_rects;
use lumipin::config::{load_config, save_config, AppConfig, DataPaths};
use lumipin::coords::{PointPx, RectPx};
use lumipin::pin::window::PinWindowManager;
use lumipin::pin::{
    render_color_card_image, render_text_card_image, PinDocument, PinId, PinTranslatedBlock,
};
use lumipin::win::clipboard::{read_clipboard_content, ClipboardContent};
use lumipin::win::gpu::{trim_working_set_only, SharedGpu};
use lumipin::win::hotkey::{
    is_auto_start_enabled, register_global_hotkey, set_auto_start, unregister_global_hotkey,
    HOTKEY_ID_CAPTURE, HOTKEY_ID_PIN, HOTKEY_ID_TOGGLE_PINS,
};
use lumipin::win::overlay::{run_capture_overlay, OverlayOutcome};
use lumipin::win::scroll_ui::{run_scroll_capture_session, ScrollSessionResult};
use lumipin::win::settings_dialog::show_settings_dialog;
use lumipin::win::tray::{create_app_icon, show_tray_menu, TrayAction, TrayIcon};
use lumipin::win::{
    enable_per_monitor_dpi_v2, to_wide_null, WM_APP_PIN_EVENT, WM_APP_TRAY, WM_APP_WAKE_EXISTING,
};
use std::cell::RefCell;
use std::ffi::c_void;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, PostMessageW, PostQuitMessage, RegisterClassW, TranslateMessage, MSG,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_RBUTTONUP,
    WNDCLASSW,
};

const HOST_CLASS_NAME: &str = "LumiPin_HostMessageWindowClass";
const HOST_WINDOW_TITLE: &str = "LumiPin_HostWindow";
const MUTEX_NAME: &str = "Local\\LumiPin_SingleInstance";

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct AppHost {
    hwnd: HWND,
    paths: DataPaths,
    config: AppConfig,
    tray: TrayIcon,
    /// 懒初始化共享 GPU 设备：冷启动驻留阶段不提前分配重型图形上下文，确保静默内存压至 ~6–12 MB。
    gpu: Option<SharedGpu>,
    pin_mgr: PinWindowManager,
    recent_selections: Vec<RectPx>,
    capturing: bool,
}

thread_local! {
    static APP_HOST_PTR: RefCell<*mut c_void> = const { RefCell::new(std::ptr::null_mut()) };
}

impl AppHost {
    fn ensure_gpu(&mut self) -> Result<&SharedGpu, String> {
        if self.gpu.is_none() {
            self.gpu = Some(SharedGpu::new()?);
        }
        Ok(self.gpu.as_ref().expect("gpu initialized"))
    }

    fn bind_pin_context(&mut self) {
        if let Some(ref gpu) = self.gpu {
            self.pin_mgr.bind_thread_context(gpu, &self.config);
        }
    }

    fn register_all_hotkeys(&self) {
        let mut conflicts = Vec::new();
        if let Err(e) =
            register_global_hotkey(self.hwnd, HOTKEY_ID_CAPTURE, &self.config.hotkey_capture)
        {
            conflicts.push(e);
        }
        if let Err(e) = register_global_hotkey(self.hwnd, HOTKEY_ID_PIN, &self.config.hotkey_pin) {
            conflicts.push(e);
        }
        if let Err(e) = register_global_hotkey(
            self.hwnd,
            HOTKEY_ID_TOGGLE_PINS,
            &self.config.hotkey_toggle_pins,
        ) {
            conflicts.push(e);
        }
        if !conflicts.is_empty() {
            self.tray.show_balloon("LumiPin 热键提醒", &conflicts.join("\n"));
        }
    }

    fn push_recent_selection(&mut self, rc: RectPx) {
        if rc.is_empty() {
            return;
        }
        if self.recent_selections.len() >= 8 {
            self.recent_selections.remove(0);
        }
        self.recent_selections.push(rc);
    }

    fn start_capture(&mut self) {
        if self.capturing {
            return;
        }
        self.capturing = true;
        let exclude = self.pin_mgr.active_hwnds();
        let win_rects = collect_visible_window_rects(&exclude);
        let snap = match capture_virtual_desktop() {
            Ok(s) => s,
            Err(e) => {
                self.tray.show_balloon("截屏失败", &e);
                self.capturing = false;
                return;
            }
        };
        if let Err(e) = self.ensure_gpu() {
            self.tray.show_balloon("图形设备初始化失败", &e);
            self.capturing = false;
            return;
        }
        let gpu_ref = self.gpu.as_ref().unwrap();
        let outcome = run_capture_overlay(
            gpu_ref,
            &self.config,
            snap,
            win_rects,
            self.recent_selections.clone(),
        );
        self.capturing = false;

        match outcome {
            Ok(OverlayOutcome::Cancelled) => {}
            Ok(OverlayOutcome::CopiedImage { last_selection }) => {
                self.push_recent_selection(last_selection);
            }
            Ok(OverlayOutcome::SavedImage {
                last_selection,
                saved_dir,
            }) => {
                self.push_recent_selection(last_selection);
                if let Some(dir) = saved_dir {
                    self.config.last_save_dir = dir.to_string_lossy().to_string();
                    let _ = save_config(&self.paths, &self.config);
                }
            }
            Ok(OverlayOutcome::PinSelection {
                last_selection,
                image,
                screen_pos_px,
                annotations,
                layouts,
                show_translated,
                ocr_doc,
            }) => {
                self.push_recent_selection(last_selection);
                let mut doc = PinDocument::new(PinId(0), image, screen_pos_px);
                doc.annotations = annotations;
                doc.ocr_doc = ocr_doc;
                doc.show_translated = show_translated;
                doc.translated_blocks = layouts
                    .iter()
                    .map(|l| PinTranslatedBlock {
                        block_id: l.block_id,
                        rect_px: l.render_rect_px,
                        original_text: l.original_text.clone(),
                        translated_text: l.translated_text.clone(),
                    })
                    .collect();
                if let Some(ref gpu) = self.gpu {
                    let _ = self.pin_mgr.spawn_pin(gpu, &self.config, doc, layouts);
                    self.pin_mgr.bind_thread_context(gpu, &self.config);
                }
            }
            Ok(OverlayOutcome::StartScrollCapture { region_px }) => {
                self.push_recent_selection(region_px);
                match run_scroll_capture_session(region_px, &self.config) {
                    ScrollSessionResult::Cancelled => {}
                    ScrollSessionResult::CompletedCopied => {
                        self.tray.show_balloon("滚动长截图", "长图已复制到剪贴板");
                    }
                    ScrollSessionResult::CompletedSaved(path) => {
                        if let Some(dir) = path.parent() {
                            self.config.last_save_dir = dir.to_string_lossy().to_string();
                            let _ = save_config(&self.paths, &self.config);
                        }
                        self.tray.show_balloon("滚动长截图", "长图已保存");
                    }
                    ScrollSessionResult::PinLongImage { image, pos } => {
                        let doc = PinDocument::new(PinId(0), image, pos);
                        if let Some(ref gpu) = self.gpu {
                            let _ = self.pin_mgr.spawn_pin(gpu, &self.config, doc, Vec::new());
                            self.pin_mgr.bind_thread_context(gpu, &self.config);
                        }
                    }
                }
            }
            Err(e) => {
                self.tray.show_balloon("截屏异常", &e);
            }
        }

        if self.pin_mgr.active_count() == 0 {
            if let Some(ref gpu) = self.gpu {
                gpu.trim_memory();
            } else {
                trim_working_set_only();
            }
        }
    }

    fn pin_from_clipboard(&mut self) {
        let content = read_clipboard_content();
        if matches!(content, ClipboardContent::Empty) {
            self.tray.show_balloon("剪贴板为空", "未检测到可贴图的图片、色值或文本");
            return;
        }
        if let Err(e) = self.ensure_gpu() {
            self.tray.show_balloon("图形设备初始化失败", &e);
            return;
        }
        let mut cur = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        let pos = PointPx::new((cur.x - 80).max(16), (cur.y - 40).max(16));

        let img_res = {
            let gpu = self.gpu.as_ref().unwrap();
            match content {
                ClipboardContent::Image(img) => Ok(img),
                ClipboardContent::ColorHex { hex, r, g, b } => {
                    render_color_card_image(gpu, &hex, r, g, b)
                }
                ClipboardContent::Text(txt) => render_text_card_image(gpu, &txt),
                ClipboardContent::Empty => Err("剪贴板为空".to_string()),
            }
        };
        match img_res {
            Ok(img) => {
                let doc = PinDocument::new(PinId(0), img, pos);
                if let Some(ref gpu) = self.gpu {
                    let _ = self.pin_mgr.spawn_pin(gpu, &self.config, doc, Vec::new());
                    self.pin_mgr.bind_thread_context(gpu, &self.config);
                }
            }
            Err(e) => {
                self.tray.show_balloon("创建贴图失败", &e);
            }
        }
    }

    fn open_settings(&mut self) {
        self.config.auto_start = is_auto_start_enabled();
        if let Some(new_cfg) = show_settings_dialog(self.hwnd, &self.config, self.paths.portable) {
            let auto_changed = new_cfg.auto_start != self.config.auto_start;
            self.config = new_cfg;
            if let Err(e) = save_config(&self.paths, &self.config) {
                self.tray.show_balloon("配置保存失败", &e);
            }
            if auto_changed {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = set_auto_start(self.config.auto_start, &exe);
                }
            }
            self.register_all_hotkeys();
            self.bind_pin_context();
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::StartCapture => self.start_capture(),
            TrayAction::PinClipboard => self.pin_from_clipboard(),
            TrayAction::ToggleAllPinsVisible => self.pin_mgr.toggle_all_visible(),
            TrayAction::RestoreLastClosedPin => {
                if self.ensure_gpu().is_ok() {
                    if let Some(ref gpu) = self.gpu {
                        let _ = self.pin_mgr.restore_last_closed(gpu, &self.config);
                        self.pin_mgr.bind_thread_context(gpu, &self.config);
                    }
                }
            }
            TrayAction::DisableAllClickThrough => {
                if let Some(ref gpu) = self.gpu {
                    self.pin_mgr.disable_all_click_through(gpu);
                }
            }
            TrayAction::OpenSettings => self.open_settings(),
            TrayAction::ToggleAutoStart => {
                let next = !is_auto_start_enabled();
                if let Ok(exe) = std::env::current_exe() {
                    if set_auto_start(next, &exe).is_ok() {
                        self.config.auto_start = next;
                        let _ = save_config(&self.paths, &self.config);
                    }
                }
            }
            TrayAction::Exit => unsafe {
                PostQuitMessage(0);
            },
        }
    }
}

fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    let name = to_wide_null(MUTEX_NAME);
    unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            let cls = to_wide_null(HOST_CLASS_NAME);
            let title = to_wide_null(HOST_WINDOW_TITLE);
            if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR(title.as_ptr())) {
                if !existing.0.is_null() {
                    let _ = PostMessageW(existing, WM_APP_WAKE_EXISTING, WPARAM(0), LPARAM(0));
                }
            }
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = APP_HOST_PTR.with(|p| *p.borrow());
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let host = &mut *(ptr as *mut AppHost);

    match msg {
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HOTKEY_ID_CAPTURE => host.start_capture(),
                HOTKEY_ID_PIN => host.pin_from_clipboard(),
                HOTKEY_ID_TOGGLE_PINS => host.pin_mgr.toggle_all_visible(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                if let Some(act) = show_tray_menu(
                    hwnd,
                    &host.config.hotkey_capture,
                    &host.config.hotkey_pin,
                    is_auto_start_enabled(),
                    host.pin_mgr.active_count(),
                    host.pin_mgr.all_visible,
                    host.pin_mgr.closed_history.len(),
                    host.pin_mgr.any_click_through(),
                ) {
                    host.handle_tray_action(act);
                }
            } else if ev == WM_LBUTTONDBLCLK {
                host.start_capture();
            }
            LRESULT(0)
        }
        WM_APP_PIN_EVENT => {
            if let Some(ref gpu) = host.gpu {
                host.pin_mgr.drain_async_events(gpu);
            }
            LRESULT(0)
        }
        WM_APP_WAKE_EXISTING => {
            host.tray.show_balloon(
                "LumiPin 已在后台运行",
                &format!(
                    "按 {} 截屏，按 {} 贴图，右键托盘图标打开设置",
                    host.config.hotkey_capture, host.config.hotkey_pin
                ),
            );
            LRESULT(0)
        }
        WM_DESTROY => {
            unregister_global_hotkey(hwnd, HOTKEY_ID_CAPTURE);
            unregister_global_hotkey(hwnd, HOTKEY_ID_PIN);
            unregister_global_hotkey(hwnd, HOTKEY_ID_TOGGLE_PINS);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    enable_per_monitor_dpi_v2();
    let Some(_instance_guard) = acquire_single_instance() else {
        return;
    };

    let paths = DataPaths::detect_runtime();
    let config = load_config(&paths);

    let cls_w = to_wide_null(HOST_CLASS_NAME);
    let title_w = to_wide_null(HOST_WINDOW_TITLE);
    let hwnd = unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else {
            return;
        };
        let hinst: HINSTANCE = hmod.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let Ok(h) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        ) else {
            return;
        };
        h
    };

    let Ok(hicon) = create_app_icon() else {
        return;
    };
    let Ok(tray) = TrayIcon::new(hwnd, hicon) else {
        return;
    };

    let mut host = AppHost {
        hwnd,
        paths,
        config,
        tray,
        gpu: None,
        pin_mgr: PinWindowManager::new(hwnd),
        recent_selections: Vec::new(),
        capturing: false,
    };

    APP_HOST_PTR.with(|p| *p.borrow_mut() = (&mut host as *mut AppHost) as *mut c_void);
    host.register_all_hotkeys();
    // 冷启动阶段温和修剪工作集，保持静默后台极致轻量化。
    trim_working_set_only();

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        PinWindowManager::unbind_thread_context();
        APP_HOST_PTR.with(|p| *p.borrow_mut() = std::ptr::null_mut());
        let _ = DestroyWindow(hwnd);
    }
}
