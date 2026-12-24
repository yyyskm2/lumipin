//! LumiPin 主程序入口：单进程单实例常驻、零重入外层命令队列调度、按需懒初始化 GPU、热键事务回滚与多屏负坐标适配。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use lumipin::capture::capture_virtual_desktop;
use lumipin::capture::detect::collect_visible_window_rects;
use lumipin::config::{load_config, save_config, AppConfig, DataPaths};
use lumipin::coords::{PointPx, RectPx};
use lumipin::pin::window::PinWindowManager;
use lumipin::pin::{
    render_color_card_image, render_text_card_image, PinDocument, PinId, PinTranslatedBlock,
};
use lumipin::record::{Action as RecordAction, Recorder};
use lumipin::win::clipboard::{read_clipboard_content, ClipboardContent};
use lumipin::win::gpu::{reclaim_idle_memory, trim_working_set_only, SharedGpu};
use lumipin::win::hotkey::{
    change_keys, is_auto_start_enabled, register_global_hotkey, set_auto_start,
    unregister_global_hotkey, HOTKEY_ID_CAPTURE, HOTKEY_ID_PAUSE, HOTKEY_ID_PIN, HOTKEY_ID_RECORD,
    HOTKEY_ID_TOGGLE_PINS, HOTKEY_ID_TRANSLATE,
};
use lumipin::win::overlay::{run_capture_overlay, OverlayMode, OverlayOutcome};
use lumipin::win::scroll_ui::{ScrollSession, ScrollSessionEnd};
use lumipin::win::settings_dialog::{show_settings_dialog, SettingsDialogOutcome};
use lumipin::win::tray::{create_app_icon, show_tray_menu, TrayAction, TrayIcon};
use lumipin::win::{
    enable_per_monitor_dpi_v2, enumerate_virtual_desktop, to_wide_null, WM_APP_PIN_EVENT,
    WM_APP_TRAY, WM_APP_WAKE_EXISTING, WM_APP_WAKE_LOOP,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, COLORREF, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, TranslateMessage, LWA_ALPHA, MSG, WM_CONTEXTMENU,
    WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

const HOST_CLASS_NAME: &str = "LumiPin_HostMessageWindowClass";
const HOST_WINDOW_TITLE: &str = "LumiPin_HostWindow";
const MUTEX_NAME: &str = "Local\\LumiPin_SingleInstance";
const GPU_IDLE_TIMER: usize = 922;
/// 无存活贴图且无截屏/弹窗活动超过 3 分钟后自动释放 SharedGpu，使闲置独立显存归零。
const GPU_IDLE_RELEASE_MS: u32 = 180_000;

/// 纯状态判定：是否满足安全释放闲置 SharedGpu 的全部前置条件。
fn should_release_idle_gpu(
    has_gpu: bool,
    active_pins: usize,
    capturing: bool,
    settings_open: bool,
    clipboard_pending: bool,
    exiting: bool,
) -> bool {
    has_gpu && active_pins == 0 && !capturing && !settings_open && !clipboard_pending && !exiting
}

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

/// 由 `host_wnd_proc` 极简入队、在 `main()` 外层消息循环无活跃借用时安全执行的顶层动作，彻底消除嵌套模态 `&mut` 别名 UB。
#[derive(PartialEq, Eq)]
enum HostCommand {
    PruneHistory,
    ReleaseIdleGpu,
    StartCapture,
    StartTranslate,
    Record,
    PauseRecord,
    Exit,
    PinClipboard,
    ToggleAllPins,
    ShowTrayMenu,
    DrainPinEvents,
    WakeExisting,
}

thread_local! {
    static HOST_BUSY:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    static HOST_CMD_QUEUE: RefCell<VecDeque<HostCommand>> = const { RefCell::new(VecDeque::new()) };
    static LAST_TRAY_POPUP: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

/// 将顶层命令推入外层安全队列，并立即投递 `WM_APP_WAKE_LOOP` 唤醒沉睡中的 `GetMessageW`。
/// 说明：explorer.exe 通过跨进程 `SendNotifyMessageW` 投递托盘消息，会在 `GetMessageW` 内部直接同步调用
/// `host_wnd_proc` 而不让 `GetMessageW` 返回；必须主动 `PostMessageW` 唤醒外层消息循环！
fn push_host_cmd(hwnd: HWND, cmd: HostCommand) {
    if HOST_BUSY.with(std::cell::Cell::get)
        && matches!(
            cmd,
            HostCommand::StartCapture
                | HostCommand::Record
                | HostCommand::StartTranslate
                | HostCommand::PinClipboard
                | HostCommand::ToggleAllPins
                | HostCommand::ShowTrayMenu
        )
    {
        return;
    }
    if !HOST_CMD_QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        if q.contains(&cmd) {
            false
        } else {
            q.push_back(cmd);
            true
        }
    }) {
        return;
    }
    unsafe {
        let _ = PostMessageW(hwnd, WM_APP_WAKE_LOOP, WPARAM(0), LPARAM(0));
    }
}

fn pop_host_cmd() -> Option<HostCommand> {
    HOST_CMD_QUEUE.with(|q| q.borrow_mut().pop_front())
}

struct AppHost {
    hwnd: HWND,
    paths: DataPaths,
    config: AppConfig,
    tray: TrayIcon,
    gpu: Option<SharedGpu>,
    pin_mgr: PinWindowManager,
    recent_selections: Vec<RectPx>,
    capturing: bool,
    recorder: Option<Recorder>,
    scroll_session: Option<ScrollSession>,
    exit_after_recording: bool,
    settings_open: bool,
    exiting: bool,
    gpu_idle_timer_armed: bool,
    clipboard_rx: Option<std::sync::mpsc::Receiver<(ClipboardContent, PointPx)>>,
}

impl AppHost {
    fn can_release_idle_gpu(&self) -> bool {
        should_release_idle_gpu(
            self.gpu.is_some(),
            self.pin_mgr.active_count(),
            self.capturing || self.recorder.is_some() || self.scroll_session.is_some(),
            self.settings_open,
            self.clipboard_rx.is_some(),
            self.exiting,
        )
    }

    fn disarm_gpu_idle_timer(&mut self) {
        if self.gpu_idle_timer_armed {
            unsafe {
                let _ = KillTimer(self.hwnd, GPU_IDLE_TIMER);
            }
            self.gpu_idle_timer_armed = false;
        }
    }

    fn sync_gpu_idle_timer(&mut self) {
        if self.can_release_idle_gpu() {
            if !self.gpu_idle_timer_armed {
                unsafe {
                    let _ = SetTimer(self.hwnd, GPU_IDLE_TIMER, GPU_IDLE_RELEASE_MS, None);
                }
                self.gpu_idle_timer_armed = true;
            }
        } else {
            self.disarm_gpu_idle_timer();
        }
    }

    fn release_idle_gpu(&mut self) {
        self.disarm_gpu_idle_timer();
        if !self.can_release_idle_gpu() {
            return;
        }
        PinWindowManager::unbind_thread_context();
        if let Some(gpu) = self.gpu.take() {
            gpu.release_and_reclaim();
        }
    }

    fn exit_application(&mut self) {
        if self.exiting {
            return;
        }
        if let Some(rec) = &mut self.recorder {
            self.exit_after_recording = true;
            rec.request_exit();
            return;
        }
        self.exiting = true;
        self.scroll_session = None;
        self.disarm_gpu_idle_timer();
        self.pin_mgr.close_all_pins();
        PinWindowManager::unbind_thread_context();
        if let Some(gpu) = self.gpu.take() {
            gpu.release_and_reclaim();
        }
        unregister_global_hotkey(self.hwnd, HOTKEY_ID_RECORD);
        unregister_global_hotkey(self.hwnd, HOTKEY_ID_TRANSLATE);
        unregister_global_hotkey(self.hwnd, HOTKEY_ID_CAPTURE);
        unregister_global_hotkey(self.hwnd, HOTKEY_ID_PIN);
        unregister_global_hotkey(self.hwnd, HOTKEY_ID_TOGGLE_PINS);
        unsafe {
            PostQuitMessage(0);
        }
    }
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
        if let Err(e) = register_global_hotkey(
            self.hwnd,
            HOTKEY_ID_TRANSLATE,
            &self.config.hotkey_translate,
        ) {
            conflicts.push(format!("框选翻译：{e}"));
        }
        if !self.config.hotkey_record.is_empty() {
            if let Err(e) =
                register_global_hotkey(self.hwnd, HOTKEY_ID_RECORD, &self.config.hotkey_record)
            {
                conflicts.push(e)
            }
        }
        if !conflicts.is_empty() {
            self.tray
                .show_balloon("LumiPin 热键提醒", &conflicts.join("\n"));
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

    fn repair_graphics(&mut self) {
        match SharedGpu::new() {
            Ok(gpu) => {
                if let Err(e) = self.pin_mgr.rebind_surfaces(&gpu) {
                    self.tray.show_balloon("部分贴图未能重绘", &e);
                }
                self.gpu = Some(gpu);
            }
            Err(e) => self.tray.show_balloon("图形设备恢复失败", &e),
        }
    }
    fn process_pending_commands(&mut self) {
        if self.recorder.is_none()
            && self.scroll_session.is_none()
            && self.pin_mgr.take_repair_request()
        {
            self.repair_graphics();
        }
        while let Some(cmd) = pop_host_cmd() {
            match cmd {
                HostCommand::Exit => self.exit_application(),
                HostCommand::Record => self.record(),
                HostCommand::PauseRecord => self.pause_record(),
                HostCommand::StartTranslate => self.start_capture(true, false),
                HostCommand::StartCapture => self.start_capture(false, false),
                HostCommand::PinClipboard => self.pin_from_clipboard(),
                HostCommand::ToggleAllPins => self.pin_mgr.toggle_all_visible(),
                HostCommand::PruneHistory => {
                    self.pin_mgr.prune_history();
                    if self.pin_mgr.active_count() == 0
                        && self.recorder.is_none()
                        && self.scroll_session.is_none()
                    {
                        if let Some(ref gpu) = self.gpu {
                            gpu.trim_memory();
                        } else {
                            reclaim_idle_memory();
                        }
                    }
                }
                HostCommand::ReleaseIdleGpu => self.release_idle_gpu(),
                HostCommand::DrainPinEvents => {
                    match self.clipboard_rx.as_ref().map(|rx| rx.try_recv()) {
                        Some(Ok((content, pos))) => {
                            self.clipboard_rx = None;
                            self.show_clipboard_pin(content, pos);
                        }
                        Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                            self.clipboard_rx = None;
                        }
                        _ => {}
                    }
                    self.pin_mgr
                        .drain_async_events(self.gpu.as_ref(), |r| match r {
                            Ok(path) => self
                                .tray
                                .show_balloon("贴图已自动保存", &path.to_string_lossy()),
                            Err(e) => self.tray.show_balloon("贴图保存或恢复失败", &e),
                        });
                }
                HostCommand::WakeExisting => {
                    self.tray.show_balloon(
                        "LumiPin 已在后台运行",
                        &format!(
                            "按 {} 截屏，按 {} 贴图，右键托盘图标打开设置",
                            self.config.hotkey_capture, self.config.hotkey_pin
                        ),
                    );
                }
                HostCommand::ShowTrayMenu => {
                    // 220ms 防抖避免同一点击同时收到 WM_RBUTTONUP + WM_CONTEXTMENU 连弹两次菜单。
                    let allow = LAST_TRAY_POPUP.with(|c| {
                        let now = Instant::now();
                        let ok = c.borrow().is_none_or(|prev| {
                            now.duration_since(prev) >= Duration::from_millis(220)
                        });
                        if ok {
                            *c.borrow_mut() = Some(now);
                        }
                        ok
                    });
                    if allow {
                        self.pin_mgr.prune_history();
                        let label = format!("录制屏幕\t{}", self.config.hotkey_record);
                        let (rec_label, pause) = match &self.recorder {
                            Some(r) => r.menu(),
                            None => (label.as_str(), None),
                        };
                        let recover =
                            self.recorder.is_none() && !lumipin::record::pending().is_empty();
                        if let Some(act) = show_tray_menu(
                            self.hwnd,
                            (
                                &self.config.hotkey_capture,
                                &self.config.hotkey_pin,
                                rec_label,
                                pause,
                                recover,
                            ),
                            is_auto_start_enabled(),
                            self.pin_mgr.active_count(),
                            self.pin_mgr.all_visible,
                            self.pin_mgr.closed_history.len(),
                            self.pin_mgr.any_click_through(),
                        ) {
                            self.handle_tray_action(act);
                        }
                        LAST_TRAY_POPUP.with(|c| *c.borrow_mut() = Some(Instant::now()));
                    }
                }
            }
        }
    }

    fn record(&mut self) {
        if let Some(r) = &self.recorder {
            r.action(RecordAction::Primary)
        } else {
            self.start_capture(false, true)
        }
    }
    fn pause_record(&self) {
        if let Some(r) = &self.recorder {
            r.action(RecordAction::Pause);
        }
    }
    fn update_recorder(&mut self) {
        if let Some(rec) = self.recorder.as_mut() {
            let was_preview = rec.previewing();
            let done = rec.pump(&mut self.config, &self.paths, &self.tray);
            if !done && rec.previewing() && self.exit_after_recording && !was_preview {
                rec.request_exit();
            } else if was_preview && !done && !rec.saving() {
                self.exit_after_recording = false;
            }
            if done {
                self.recorder.take();
                if let Some(gpu) = &self.gpu {
                    gpu.trim_memory()
                }
                if self.exit_after_recording {
                    self.exit_after_recording = false;
                    self.exit_application()
                }
            }
        }
    }
    fn update_scroll(&mut self) {
        let end = if let Some(sess) = self.scroll_session.as_mut() {
            sess.pump(&mut self.config, &self.paths, &self.tray)
        } else {
            return;
        };
        if let Some(end) = end {
            self.scroll_session.take();
            if let ScrollSessionEnd::PinLongImage { image, pos } = end {
                let fallback_img = image.clone();
                let doc = PinDocument::from_shared(PinId(0), image, pos);
                let pin_res = if let Some(ref gpu) = self.gpu {
                    self.pin_mgr.spawn_pin(gpu, &self.config, doc, Vec::new())
                } else {
                    Err("图形设备不可用".to_string())
                };
                if let Err(e) = pin_res {
                    let dir = lumipin::config::resolve_default_save_dir(&self.config.last_save_dir);
                    match lumipin::win::clipboard::encode_png_wic(&fallback_img)
                        .and_then(|bytes| lumipin::config::save_new_png(&dir, &bytes))
                    {
                        Ok(saved) => self.tray.show_balloon(
                            "贴图创建失败，已自动保存长图",
                            &format!("{e}\n长图已兜底保存至 {}", saved.display()),
                        ),
                        Err(se) => self
                            .tray
                            .show_balloon("贴图创建失败", &format!("{e}（兜底保存失败：{se}）")),
                    }
                }
            }
            if let Some(ref gpu) = self.gpu {
                gpu.trim_memory();
            }
            trim_working_set_only();
        }
    }
    fn start_capture(&mut self, quick_translate: bool, record_mode: bool) {
        if self.scroll_session.is_some() {
            self.tray
                .show_balloon("长截图会话进行中", "请先完成或关闭当前滚动长截图窗口。");
            return;
        }
        let mode = match self.recorder.as_ref() {
            Some(r) if r.allows_snapshot() && !quick_translate && !record_mode => {
                OverlayMode::DuringRecording
            }
            Some(r) if !r.previewing() => {
                self.tray.show_balloon(
                    "录屏会话进行中",
                    "录制或暂停时可使用普通截图。快速翻译请在结束录屏后使用。",
                );
                return;
            }
            _ if record_mode => OverlayMode::Record,
            _ if quick_translate => OverlayMode::Translate,
            _ => OverlayMode::Screenshot,
        };
        if self.capturing || self.settings_open {
            return;
        }
        self.capturing = true;
        self.disarm_gpu_idle_timer();
        let exclude = self.pin_mgr.active_hwnds();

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
        let win_rects = collect_visible_window_rects(&exclude);
        let cfg_snapshot = self.config.clone();
        let gpu_ref = self.gpu.as_ref().unwrap();
        let controls = self.recorder.as_ref().and_then(Recorder::snapshot_controls);
        let outcome = run_capture_overlay(
            gpu_ref,
            &cfg_snapshot,
            snap,
            win_rects,
            self.recent_selections.clone(),
            mode,
        );
        drop(controls);
        self.capturing = false;

        match outcome {
            Ok(OverlayOutcome::Cancelled) => {}
            Ok(OverlayOutcome::RecordingControl { pause }) => {
                if let Some(rec) = &self.recorder {
                    rec.action(if pause {
                        RecordAction::Pause
                    } else {
                        RecordAction::Stop
                    });
                }
            }
            Ok(OverlayOutcome::CopiedImage { last_selection }) => {
                self.push_recent_selection(last_selection);
            }
            Ok(OverlayOutcome::SavedImage {
                last_selection,
                saved_dir,
                saved_path,
            }) => {
                self.push_recent_selection(last_selection);
                if let Some(dir) = saved_dir {
                    self.config.last_save_dir = dir.to_string_lossy().to_string();
                    let _ = save_config(&self.paths, &self.config);
                }
                if let Some(path) = saved_path {
                    self.tray
                        .show_balloon("截图已保存", &format!("已保存到 {}", path.display()));
                }
            }
            Ok(OverlayOutcome::OpenSettings) => {
                self.open_settings();
            }
            Ok(OverlayOutcome::ExitApp) => {
                self.exit_application();
                return;
            }
            Ok(OverlayOutcome::PinSelection {
                last_selection,
                image,
                screen_pos_px,
                annotations,
                layouts,
                show_translated,
                ocr_doc,
                translation: (source, from, to),
            }) => {
                self.push_recent_selection(last_selection);
                let mut doc = PinDocument::new(PinId(0), image, screen_pos_px);
                doc.annotations = *annotations;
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
                    let mut local = source.request(&self.config);
                    local.source_lang = from;
                    local.target_lang = to;
                    if let Err(e) = self.pin_mgr.spawn_pin(gpu, &local, doc, layouts) {
                        self.tray.show_balloon("贴图创建失败", &e);
                    }
                }
            }
            Ok(OverlayOutcome::StartRecording { region_px }) => {
                if let Some(r) = &self.recorder {
                    r.action(RecordAction::Primary);
                    self.tray
                        .show_balloon("请先处理上段录屏", "保存或关闭预览后再录制。");
                } else if let Some(gpu) = &self.gpu {
                    match Recorder::new(self.hwnd, gpu, region_px, &self.config) {
                        Ok(rec) => {
                            self.push_recent_selection(region_px);
                            self.recorder = Some(rec)
                        }
                        Err(e) => self.tray.show_balloon("录屏准备失败", &e),
                    }
                }
            }
            Ok(OverlayOutcome::StartScrollCapture { region_px }) => {
                self.push_recent_selection(region_px);
                if let Some(gpu) = self.gpu.clone() {
                    match ScrollSession::start(self.hwnd, gpu, region_px, &self.config) {
                        Ok(sess) => self.scroll_session = Some(sess),
                        Err(e) => self.tray.show_balloon("滚动长截图启动失败", &e),
                    }
                } else {
                    self.tray
                        .show_balloon("滚动长截图启动失败", "图形设备不可用");
                }
            }
            Err(e) => {
                self.tray.show_balloon("截屏异常", &e);
                if self.recorder.is_none() && self.gpu.as_ref().is_some_and(SharedGpu::device_lost)
                {
                    self.repair_graphics();
                }
            }
        }

        if self.pin_mgr.active_count() == 0
            && self.recorder.is_none()
            && self.scroll_session.is_none()
        {
            // 每次截屏结束后重置闲置休眠倒计时，保持连续操作期间热态 <20ms 呼出。
            self.disarm_gpu_idle_timer();
            if let Some(ref gpu) = self.gpu {
                gpu.trim_memory();
            } else {
                trim_working_set_only();
            }
        }
    }

    fn pin_from_clipboard(&mut self) {
        if self.clipboard_rx.is_some() {
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let pos = PointPx::new(pt.x, pt.y);
        let host = self.hwnd.0 as isize;
        let (tx, rx) = std::sync::mpsc::channel();
        match lumipin::win::jobs::IO.submit(move || {
            let _ = tx.send((read_clipboard_content(), pos));
            unsafe {
                let _ = PostMessageW(HWND(host as *mut _), WM_APP_PIN_EVENT, WPARAM(0), LPARAM(0));
            }
        }) {
            Ok(()) => self.clipboard_rx = Some(rx),
            Err(e) => self.tray.show_balloon("无法读取剪贴板", &e),
        }
    }
    fn show_clipboard_pin(&mut self, content: ClipboardContent, cur_pt: PointPx) {
        if matches!(content, ClipboardContent::Empty) {
            self.tray
                .show_balloon("剪贴板为空", "未检测到可贴图的图片、色值或文本");
            return;
        }
        if let Err(e) = self.ensure_gpu() {
            self.tray.show_balloon("图形设备初始化失败", &e);
            return;
        }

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
                // 按当前鼠标所在显示器（含负坐标副屏）工作区夹紧贴图初始位置，绝不踢飞主屏。
                let desktop = enumerate_virtual_desktop();
                let pos = if let Some(mon) = desktop.monitor_at(cur_pt) {
                    let wa = mon.work_area_px;
                    let w = (img.width as i32).min(wa.width());
                    let h = (img.height as i32).min(wa.height());
                    PointPx::new(
                        (cur_pt.x - w / 2).clamp(wa.left, wa.right - w),
                        (cur_pt.y - h / 2).clamp(wa.top, wa.bottom - h),
                    )
                } else {
                    PointPx::new(cur_pt.x - 80, cur_pt.y - 40)
                };
                let doc = PinDocument::new(PinId(0), img, pos);
                if let Some(ref gpu) = self.gpu {
                    if let Err(e) = self.pin_mgr.spawn_pin(gpu, &self.config, doc, Vec::new()) {
                        self.tray.show_balloon("贴图创建失败", &e);
                    }
                }
            }
            Err(e) => {
                self.tray.show_balloon("创建贴图失败", &e);
            }
        }
    }

    fn open_settings(&mut self) {
        if self.settings_open
            || self.capturing
            || self.recorder.as_ref().is_some_and(|r| !r.previewing())
        {
            return;
        }
        self.settings_open = true;
        self.config.auto_start = is_auto_start_enabled();
        let current_snapshot = self.config.clone();
        let result = show_settings_dialog(self.hwnd, &current_snapshot, self.paths.portable);
        self.settings_open = false;

        match result {
            SettingsDialogOutcome::Cancelled => (),
            SettingsDialogOutcome::ExitApp => {
                self.exit_application();
            }
            SettingsDialogOutcome::Saved(settings) => {
                let new_cfg = *settings;
                let old_cfg = self.config.clone();
                let auto_changed = new_cfg.auto_start != old_cfg.auto_start;

                // 事务性应用热键变更：冲突时自动回滚旧热键并弹出托盘气泡提醒。
                let old = [
                    old_cfg.hotkey_capture.as_str(),
                    &old_cfg.hotkey_pin,
                    &old_cfg.hotkey_toggle_pins,
                    &old_cfg.hotkey_translate,
                    &old_cfg.hotkey_record,
                    &old_cfg.hotkey_record_pause,
                ];
                let new = [
                    new_cfg.hotkey_capture.as_str(),
                    &new_cfg.hotkey_pin,
                    &new_cfg.hotkey_toggle_pins,
                    &new_cfg.hotkey_translate,
                    &new_cfg.hotkey_record,
                    &new_cfg.hotkey_record_pause,
                ];
                let hwnd = self.hwnd;
                let apply = |id, s: Option<&str>| match s {
                    Some(spec) => register_global_hotkey(hwnd, id, spec),
                    None => {
                        unregister_global_hotkey(hwnd, id);
                        Ok(())
                    }
                };
                if let Err(e) = change_keys(&old, &new, apply) {
                    self.tray.show_balloon("未应用设置", &e);
                    return;
                }
                let startup = |enabled: bool| -> Result<(), String> {
                    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                    set_auto_start(enabled, &exe)?;
                    if is_auto_start_enabled() != enabled {
                        return Err("开机启动状态与预期不符".into());
                    }
                    Ok(())
                };
                let result = if auto_changed {
                    startup(new_cfg.auto_start)
                } else {
                    Ok(())
                }
                .and_then(|_| save_config(&self.paths, &new_cfg));
                if let Err(mut error) = result {
                    if let Err(e) = change_keys(&new, &old, apply) {
                        error.push_str(&format!("，恢复热键失败 {e}"));
                    }
                    if auto_changed {
                        if let Err(e) = startup(old_cfg.auto_start) {
                            error.push_str(&format!("，恢复开机启动失败 {e}"));
                        }
                    }
                    self.tray.show_balloon("设置保存失败", &error);
                    return;
                }
                self.config = new_cfg;
            }
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::Record => match &self.recorder {
                Some(rec) => rec.tray_primary(),
                None => self.record(),
            },
            TrayAction::PauseRecording => self.pause_record(),
            TrayAction::ManageRecordings => {
                if self.recorder.is_none() {
                    let hwnd = self.hwnd;
                    match lumipin::record::manage_pending(hwnd) {
                        Ok(Some(path)) => match self
                            .ensure_gpu()
                            .and_then(|gpu| Recorder::recover(hwnd, gpu, path))
                        {
                            Ok(rec) => self.recorder = Some(rec),
                            Err(e) => self.tray.show_balloon("无法恢复录屏", &e),
                        },
                        Ok(None) => {}
                        Err(e) => self.tray.show_balloon("暂存录屏", &e),
                    }
                }
            }
            TrayAction::RecoverRecording => {
                if self.recorder.is_none() {
                    let hwnd = self.hwnd;
                    let gpu = match self.ensure_gpu() {
                        Ok(g) => g,
                        Err(e) => return self.tray.show_balloon("无法恢复录屏", &e),
                    };
                    let mut error = None;
                    for path in lumipin::record::pending() {
                        match Recorder::recover(hwnd, gpu, path) {
                            Ok(r) => {
                                self.recorder = Some(r);
                                break;
                            }
                            Err(e) => {
                                error.get_or_insert(e);
                            }
                        }
                    }
                    if let Some(e) = error {
                        self.tray.show_balloon("已跳过无法读取的录屏", &e);
                    }
                }
            }
            TrayAction::StartCapture => self.start_capture(false, false),
            TrayAction::PinClipboard => self.pin_from_clipboard(),
            TrayAction::ToggleAllPinsVisible => self.pin_mgr.toggle_all_visible(),
            TrayAction::RestoreLastClosedPin => {
                if self.ensure_gpu().is_ok() {
                    if let Some(ref gpu) = self.gpu {
                        if let Err(e) = self.pin_mgr.restore_last_closed(gpu, &self.config) {
                            self.tray.show_balloon("恢复失败", &e);
                        }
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
            TrayAction::Exit => self.exit_application(),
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
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS, WM_RENDERFORMAT,
    };
    match msg {
        WM_RENDERFORMAT | WM_RENDERALLFORMATS | WM_DESTROYCLIPBOARD => {
            lumipin::win::clipboard::handle_clipboard_message(hwnd, msg, wparam.0 as u32);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == lumipin::pin::window::HISTORY_TIMER => {
            push_host_cmd(hwnd, HostCommand::PruneHistory);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == GPU_IDLE_TIMER => {
            push_host_cmd(hwnd, HostCommand::ReleaseIdleGpu);
            LRESULT(0)
        }
        WM_HOTKEY => {
            if lumipin::record::snapshot_hotkey(wparam.0 as i32) {
                return LRESULT(0);
            }
            match wparam.0 as i32 {
                HOTKEY_ID_RECORD => push_host_cmd(hwnd, HostCommand::Record),
                HOTKEY_ID_PAUSE => push_host_cmd(hwnd, HostCommand::PauseRecord),
                HOTKEY_ID_TRANSLATE => push_host_cmd(hwnd, HostCommand::StartTranslate),
                HOTKEY_ID_CAPTURE => push_host_cmd(hwnd, HostCommand::StartCapture),
                HOTKEY_ID_PIN => push_host_cmd(hwnd, HostCommand::PinClipboard),
                HOTKEY_ID_TOGGLE_PINS => push_host_cmd(hwnd, HostCommand::ToggleAllPins),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            // 左键单击、右键抬起或 Win11 溢出区上下文菜单均可靠唤醒外层循环并弹出托盘菜单。
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP || ev == WM_CONTEXTMENU {
                push_host_cmd(hwnd, HostCommand::ShowTrayMenu);
            }
            LRESULT(0)
        }
        WM_APP_PIN_EVENT => {
            push_host_cmd(hwnd, HostCommand::DrainPinEvents);
            LRESULT(0)
        }
        WM_APP_WAKE_EXISTING => {
            push_host_cmd(hwnd, HostCommand::WakeExisting);
            LRESULT(0)
        }
        WM_APP_WAKE_LOOP => LRESULT(0),
        windows::Win32::UI::WindowsAndMessaging::WM_CLOSE => {
            push_host_cmd(hwnd, HostCommand::Exit);
            LRESULT(0)
        }
        WM_DESTROY => {
            unregister_global_hotkey(hwnd, HOTKEY_ID_RECORD);
            unregister_global_hotkey(hwnd, HOTKEY_ID_PAUSE);
            unregister_global_hotkey(hwnd, HOTKEY_ID_TRANSLATE);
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
            WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            hinst,
            None,
        ) else {
            return;
        };
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 0, LWA_ALPHA);
        h
    };

    let Ok(hicon) = create_app_icon() else {
        return;
    };
    let Ok(tray) = TrayIcon::new(hwnd, hicon) else {
        return;
    };

    lumipin::win::clipboard::bind_clipboard_owner(hwnd);
    let mut host = AppHost {
        hwnd,
        paths,
        config,
        tray,
        gpu: None,
        pin_mgr: PinWindowManager::new(hwnd),
        recent_selections: Vec::new(),
        capturing: false,
        recorder: None,
        scroll_session: None,
        exit_after_recording: false,
        settings_open: false,
        exiting: false,
        gpu_idle_timer_armed: false,
        clipboard_rx: None,
    };

    host.register_all_hotkeys();
    if lumipin::config::key_unavailable(&host.config.translate_api)
        || lumipin::config::key_unavailable(&host.config.vision_ocr_api)
    {
        host.tray.show_balloon(
            "无法解密 API 密钥",
            "已保留原密文。请使用原 Windows 账户或在设置中重新输入密钥。",
        );
    } else if !lumipin::record::pending().is_empty() {
        host.tray.show_balloon(
            "有未保存的录屏",
            "可从托盘菜单恢复上次未保存的录屏，未正常封尾的文件可能无法播放。",
        );
    } else {
        host.tray.show_balloon(
            "LumiPin 已在后台运行",
            &format!(
                "按 {} 截屏，按 {} 贴图；点击右下角托盘图标可设置或退出",
                host.config.hotkey_capture, host.config.hotkey_pin
            ),
        );
    }
    trim_working_set_only();

    unsafe {
        let mut msg = MSG::default();
        while !host.exiting {
            host.bind_pin_context();
            if GetMessageW(&mut msg, HWND::default(), 0, 0).0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            // 在 DispatchMessageW 返回后无任何 WndProc 活跃借用时统一消费顶层命令，彻底根除嵌套模态 UB。
            PinWindowManager::unbind_thread_context();
            HOST_BUSY.with(|b| b.set(true));
            host.process_pending_commands();
            host.update_recorder();
            host.update_scroll();

            HOST_BUSY.with(|b| b.set(false));
            host.sync_gpu_idle_timer();
        }
        PinWindowManager::unbind_thread_context();
        host.disarm_gpu_idle_timer();
        if let Some(gpu) = host.gpu.take() {
            gpu.release_and_reclaim();
        }
        lumipin::win::clipboard::handle_clipboard_message(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::WM_RENDERALLFORMATS,
            0,
        );
        lumipin::win::jobs::IO.flush();
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::should_release_idle_gpu;

    #[test]
    fn idle_gpu_release_guard_checks_all_busy_states() {
        // 仅在持有 GPU、无存活贴图且无任何活动会话/待回包剪贴板任务时允许休眠释放。
        assert!(should_release_idle_gpu(true, 0, false, false, false, false));
        assert!(!should_release_idle_gpu(
            false, 0, false, false, false, false
        ));
        assert!(!should_release_idle_gpu(
            true, 1, false, false, false, false
        ));
        assert!(!should_release_idle_gpu(true, 0, true, false, false, false));
        assert!(!should_release_idle_gpu(true, 0, false, true, false, false));
        assert!(!should_release_idle_gpu(true, 0, false, false, true, false));
        assert!(!should_release_idle_gpu(true, 0, false, false, false, true));
    }
}
