//! 单屏区域录制，UI 和媒体线程只通过值类型命令与事件通信。
mod audio;
mod bar;
mod clip;
mod hdr;
mod media;
mod player;
mod session;
mod source;
mod ui;
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Tick,
    Start,
    Stop,
    Close,
    Primary,
    Pause,
    ToggleAudio,
    ToggleCursor,
    Snapshot,
    EndSnapshot,
    ToggleSnapshotVisibility,
    Fps,
    Codec,
    Play,
    Skip(i8),
    Seek(u32),
    Nudge(i8),
    Zoom(i8),
    Copy,
    Save,
    Speed,
    Volume,
    Top,
    Interrupted,
    Resize,
    ManualResize,
    Pan(i32, i32),
    Expand,
    More,
    Mark(bool, Option<u32>),
    Reset,
    Gif(u32),
    Drag,
    PrepareDrag,
    Folder,
    CancelExport,
}
fn fit(w: f32, h: f32, work: RectPx, bar: i32) -> f32 {
    1f32.min(work.width() as f32 * 0.68 / w)
        .min((work.height() as f32 * 0.68 - bar as f32).max(1.) / h)
}
mod storage;

use crate::coords::{MonitorInfo, RectPx};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

const SECOND: i64 = 10_000_000;
const TRACK: u32 = 1_000_000;
fn now() -> i64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    });
    let mut ticks = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut ticks);
    }
    (ticks as i128 * SECOND as i128 / freq as i128) as i64
}

pub fn region(mut rect: RectPx, monitors: &[MonitorInfo]) -> Result<(RectPx, MonitorInfo), String> {
    let screen = monitors
        .iter()
        .find(|m| m.bounds_px.intersect(rect) == rect)
        .ok_or("录屏选区不能跨屏，请调整到同一块显示器内")?;
    rect.right -= rect.width() & 1;
    rect.bottom -= rect.height() & 1;
    if rect.width() < 16 || rect.height() < 16 {
        return Err("录制区域太小，请至少选择 16 × 16 像素".into());
    }
    Ok((rect, *screen))
}

#[derive(Clone, Copy)]
struct Options {
    region: RectPx,
    screen: RectPx,
    fps: u32,
    sound: bool,
    cursor: bool,
    hevc: bool,
}
impl Options {
    fn size(&self) -> (u32, u32) {
        (self.region.width() as u32, self.region.height() as u32)
    }
}

#[cfg(test)]
mod tests;

use crate::{
    config::{resolve_default_save_dir, save_config, AppConfig, DataPaths},
    win::{clipboard, hotkey::*, to_wide_null, tray::TrayIcon},
};
pub use session::{snapshot_hotkey, SnapshotControls};
use session::{Command, Event, Job};
use std::{path::PathBuf, sync::mpsc::Receiver};
pub use storage::pending;
pub(crate) use ui::interrupted;
use windows::{
    core::PCWSTR,
    Win32::{Foundation::HWND, Graphics::Direct3D11::ID3D11Device, UI::WindowsAndMessaging::*},
};

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Setup,
    Starting,
    Live,
    Paused,
    Finishing,
    Preview,
}
impl Phase {
    fn tray_action(self) -> Action {
        match self {
            Self::Starting => Action::Close,
            Self::Live | Self::Paused => Action::Stop,
            _ => Action::Primary,
        }
    }
    fn should_stop(self, action: Action, ignore_primary_until: i64, at: i64) -> bool {
        matches!(self, Self::Live | Self::Paused)
            && (action == Action::Stop || (action == Action::Primary && at >= ignore_primary_until))
    }
}
struct Export {
    receiver: Receiver<std::io::Result<storage::Published>>,
    copy: bool,
    close: bool,
    gif: bool,
    clip: bool,
    transfer: std::sync::Arc<storage::Transfer>,
}
pub struct Recorder {
    player: Option<player::Player>,
    window: ui::Window,
    dev: ID3D11Device,
    host: HWND,
    monitor: MonitorInfo,
    opts: Options,
    phase: Phase,
    job: Option<Job>,
    source: Option<PathBuf>,
    saved: Option<storage::Published>,
    marks: Option<clip::Range>,
    selected_file: Option<storage::Published>,
    export: Option<Export>,
    status: String,
    status_until: i64,
    ignore_primary_until: i64,
    clock: (i64, i64),
    small: bool,
    muted: bool,
    sound_ok: bool,
    hardware: Option<bool>,
    hevc_supported: bool,
    top: bool,
    ready_at: i64,
    pan: (i32, i32),
    video_ready: bool,
}
fn duration(t: i64) -> String {
    let s = t.max(0) / SECOND;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}
fn choice(hwnd: HWND, message: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe {
        MessageBoxW(
            hwnd,
            PCWSTR(to_wide_null(message).as_ptr()),
            windows::core::w!("LumiPin 录屏"),
            flags | MB_TOPMOST,
        )
    }
}

/// 保留原来的快速恢复入口，只有用户打开管理菜单时才读取列表详情。
pub fn manage_pending(hwnd: HWND) -> Result<Option<PathBuf>, String> {
    let files = pending();
    if files.is_empty() {
        return Ok(None);
    }
    let id = unsafe { ui::choose_pending(hwnd, &files) }.map_err(|e| e.to_string())?;
    if id == 1 {
        unsafe {
            if windows::Win32::UI::Shell::ShellExecuteW(
                hwnd,
                windows::core::w!("open"),
                &windows::core::HSTRING::from(storage::root().as_os_str()),
                None,
                None,
                SW_SHOWNORMAL,
            )
            .0 as isize
                <= 32
            {
                return Err("无法打开暂存目录".into());
            }
        }
    } else if id >= 2 {
        let Some(path) = files.get((id - 2) / 2) else {
            return Ok(None);
        };
        if id % 2 == 0 {
            return Ok(Some(path.clone()));
        }
        let selected = storage::Published::pending_file(path.clone()).map_err(|e| e.to_string())?;
        if choice(
            hwnd,
            &format!(
                "永久删除这份暂存录屏吗？此操作无法撤销。\n{}",
                path.display()
            ),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
        {
            selected.delete_pending().map_err(|e| e.to_string())?;
        }
    }
    Ok(None)
}
impl Recorder {
    pub fn new(
        host: HWND,
        gpu: &crate::win::gpu::SharedGpu,
        rect: RectPx,
        cfg: &AppConfig,
    ) -> Result<Self, String> {
        let (region, monitor) = region(rect, &crate::win::enumerate_virtual_desktop().monitors)?;
        let opts = Options {
            region,
            screen: monitor.bounds_px,
            fps: if cfg.record_fps == 30 { 30 } else { 60 },
            sound: cfg.record_audio,
            cursor: cfg.record_cursor,
            hevc: false,
        };
        let mut r = Self::base(host, gpu, monitor, opts)?;
        r.job = Some(Job::new(r.dev.clone(), opts)?);
        unsafe {
            if !r.full() {
                r.window.outline(region);
            }
            r.position(true);
            r.refresh(cfg.record_snapshot_visible);
        }
        Ok(r)
    }
    fn base(
        host: HWND,
        gpu: &crate::win::gpu::SharedGpu,
        monitor: MonitorInfo,
        opts: Options,
    ) -> Result<Self, String> {
        let window = unsafe { ui::Window::new(gpu) }.map_err(|e| e.to_string())?;
        Ok(Self {
            player: None,
            window,
            dev: gpu.d3d_device.clone(),
            host,
            monitor,
            opts,
            phase: Phase::Setup,
            job: None,
            source: None,
            saved: None,
            marks: None,
            selected_file: None,
            export: None,
            status: String::new(),
            status_until: 0,
            ignore_primary_until: 0,
            clock: (0, 0),
            small: false,
            muted: false,
            sound_ok: true,
            hardware: None,
            hevc_supported: false,
            top: false,
            ready_at: 0,
            pan: (0, 0),
            video_ready: false,
        })
    }
    pub fn recover(
        host: HWND,
        gpu: &crate::win::gpu::SharedGpu,
        path: PathBuf,
    ) -> Result<Self, String> {
        let _com =
            crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)?;
        let _mf = media::Runtime::new().map_err(|e| e.to_string())?;
        let (w, h) = unsafe { media::inspect(&path) }
            .map_err(|_| format!("文件未正常封尾，请从目录检查 {}", path.display()))?;
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return Err("异常视频尺寸".into());
        }
        let monitor = crate::win::enumerate_virtual_desktop()
            .monitors
            .into_iter()
            .max_by_key(|m| m.is_primary)
            .ok_or("无可用显示器")?;
        let opts = Options {
            region: RectPx::new(0, 0, w as i32, h as i32),
            screen: monitor.bounds_px,
            fps: 60,
            sound: true,
            cursor: true,
            hevc: false,
        };
        let mut r = Self::base(host, gpu, monitor, opts)?;
        unsafe {
            r.preview(path);
            r.refresh(false);
        }
        Ok(r)
    }
    pub fn saving(&self) -> bool {
        self.export.is_some()
    }
    pub fn request_exit(&mut self) {
        if let Some(job) = self.export.as_mut() {
            job.close = true;
        } else if self.previewing() {
            self.action(Action::Close);
        } else {
            self.action(Action::Interrupted);
        }
    }
    pub fn allows_snapshot(&self) -> bool {
        matches!(self.phase, Phase::Live | Phase::Paused)
    }
    pub fn snapshot_controls(&self) -> Option<SnapshotControls> {
        if !self.allows_snapshot() {
            return None;
        }
        Some(self.job.as_ref()?.bind(self.phase == Phase::Paused))
    }
    pub fn tray_primary(&self) {
        self.action(self.phase.tray_action());
    }
    pub fn previewing(&self) -> bool {
        self.phase == Phase::Preview
    }
    pub fn menu(&self) -> (&'static str, Option<&'static str>) {
        match self.phase {
            Phase::Setup => ("开始录屏", None),
            Phase::Starting => ("取消准备", None),
            Phase::Live => ("停止并预览", Some("暂停录制")),
            Phase::Paused => ("停止并预览", Some("继续录制")),
            Phase::Finishing => ("正在生成视频…", None),
            Phase::Preview => ("显示视频预览", None),
        }
    }
    pub fn action(&self, a: Action) {
        ui::post(a);
    }
    fn full(&self) -> bool {
        self.opts.region == self.opts.screen
    }
    unsafe fn position(&mut self, focus: bool) {
        self.window.position(
            self.opts.region,
            self.monitor.work_area_px,
            self.monitor.scale_factor(),
            focus,
        )
    }
    fn send(&self, c: Command) {
        if let Some(job) = &self.job {
            job.send(c)
        }
    }
    fn stop(&mut self, discard: bool) {
        if matches!(self.phase, Phase::Preview | Phase::Finishing) {
            return;
        }
        self.phase = Phase::Finishing;
        self.send(if discard {
            Command::Discard
        } else {
            Command::Stop(now())
        });
        unregister_global_hotkey(self.host, HOTKEY_ID_PAUSE);
        unsafe {
            self.window.hide_frame();
        }
    }
    unsafe fn preview(&mut self, path: PathBuf) {
        self.source = Some(path.clone());
        self.phase = Phase::Preview;
        self.small = false;
        self.window.hide_frame();
        let size = self.opts.size();
        self.window.zoom(size, 3, self.monitor.work_area_px);
        let hwnd = self.window.hwnd;
        let _ = SetForegroundWindow(hwnd);
        if let Err(e) = self.window.video() {
            self.status = format!("无法打开预览，可另存原片 {e}");
            return;
        }
        self.window.resize_child();
        match player::Player::new(&self.dev, self.window.child, &path) {
            Ok(player) => {
                self.player = Some(player);
                self.ready_at = now();
            }
            Err(e) => self.status = format!("可直接保存。{e}"),
        }
    }
    fn selected(&self) -> Option<&storage::Published> {
        if self.marks.is_some() {
            self.selected_file.as_ref()
        } else {
            self.saved.as_ref()
        }
    }
    fn copy(&mut self) {
        if let Some(path) = self.selected() {
            let Some(_lock) = path.verified() else {
                self.status = "成片已改变或被占用，请重新另存".into();
                return;
            };
            let status = match clipboard::copy_video_file(self.window.hwnd, &path.path) {
                Ok(()) => "视频文件已复制，可关闭预览后粘贴".into(),
                Err(e) => format!("已保存，复制失败。{e}"),
            };
            self.status = status;
            self.status_until = now() + 4 * SECOND;
        }
    }
    unsafe fn marker(&mut self, left: bool, at: Option<u32>) {
        if self.export.is_some() {
            return;
        }
        if let Some(p) = &self.player {
            let d = (p.engine.GetDuration() * SECOND as f64) as i64;
            if d < 1_000_000 {
                return;
            }
            let mut range = self.marks.unwrap_or(clip::Range { start: 0, end: d });
            let t = at.map_or_else(
                || (p.engine.GetCurrentTime() * SECOND as f64) as i64,
                |v| (i128::from(v) * i128::from(d) / i128::from(TRACK)) as i64,
            );
            if left {
                range.start = t.clamp(0, range.end - 1_000_000)
            } else {
                range.end = t.clamp(range.start + 1_000_000, d)
            }
            if at.is_some() {
                let _ = p.engine.Pause();
                p.seek(if left { range.start } else { range.end } as f64 / SECOND as f64);
            }
            self.marks = Some(range);
            self.status.clear();
            self.selected_file = None;
        }
    }
    fn export(&mut self, cfg: &AppConfig, choose: bool, copy: bool, close: bool) {
        self.deliver(cfg, choose, copy, close, None);
    }
    fn deliver(
        &mut self,
        cfg: &AppConfig,
        choose: bool,
        copy: bool,
        close: bool,
        gif: Option<u32>,
    ) {
        if self.export.is_some() {
            return;
        }
        let Some(src) = self.source.clone() else {
            return;
        };
        if !choose
            && self
                .selected()
                .and_then(storage::Published::verified)
                .is_some()
        {
            if copy {
                self.copy()
            }
            return;
        }
        let dir = resolve_default_save_dir(&cfg.last_save_dir);
        let mut name = storage::default_name();
        let mut range = if close { None } else { self.marks };
        if let Some(limit) = gif {
            let Some(p) = &self.player else { return };
            let end = unsafe { (p.engine.GetDuration() * SECOND as f64) as i64 };
            if end <= 0 {
                return;
            }
            let section = *range.get_or_insert(clip::Range { start: 0, end });
            if (section.end - section.start > 10 * SECOND || limit > 1080)
                && choice(
                    self.window.hwnd,
                    "较长或原尺寸 GIF 可能占用大量磁盘空间。仍要导出吗？",
                    MB_YESNO | MB_DEFBUTTON2,
                ) != IDYES
            {
                return;
            }
            name = name.replace(".mp4", ".gif");
        } else if range.is_some() {
            name = name.replace(".mp4", "_选段.mp4");
        }
        let dest = if choose {
            let Some(p) = clipboard::show_save_dialog(self.window.hwnd, Some(&dir), &name, true)
            else {
                return;
            };
            let ext = if gif.is_some() { "gif" } else { "mp4" };
            if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
                self.status = format!("请选择 .{ext} 扩展名");
                return;
            }
            p
        } else if dir.is_absolute() {
            dir.join(name)
        } else {
            std::env::current_dir()
                .unwrap_or_default()
                .join(dir)
                .join(name)
        };
        let (tx, receiver) = std::sync::mpsc::channel();
        let transfer = std::sync::Arc::new(storage::Transfer::default());
        let stop = transfer.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("LumiPin-SaveVideo".into())
            .spawn(move || {
                let _ = tx.send(if let Some(section) = range {
                    clip::export(&src, &dest, section, gif, choose, &stop)
                } else {
                    storage::save(&src, &dest, choose, &stop)
                });
            })
        {
            self.status = format!("无法保存 {e}");
            return;
        }
        self.export = Some(Export {
            receiver,
            copy,
            close,
            clip: range.is_some(),
            gif: gif.is_some(),
            transfer,
        });
        self.status_until = 0;
        self.status = "正在保存，请稍候…".into();
    }
    unsafe fn close(&mut self, cfg: &AppConfig) -> bool {
        if let Some(ex) = self.export.as_mut() {
            ex.close = !ex.close;
            return false;
        }
        let hwnd = self.window.hwnd;
        match self.phase {
            Phase::Setup | Phase::Starting => self.stop(true),
            Phase::Finishing => {}
            Phase::Live | Phase::Paused => {
                let was_live = self.phase == Phase::Live;
                if was_live {
                    self.send(Command::Pause(now()));
                }
                let answer = choice(
                    hwnd,
                    "要丢弃本次录屏吗？\n选择“是”丢弃，“否”停止并预览，“取消”返回。",
                    MB_YESNOCANCEL | MB_DEFBUTTON3 | MB_ICONWARNING,
                );
                if answer == IDYES {
                    self.stop(true)
                } else if answer == IDNO {
                    self.stop(false)
                } else if was_live {
                    self.send(Command::Resume)
                }
            }
            Phase::Preview => {
                let delivery = self.saved.as_ref().and_then(storage::Published::verified);
                if delivery.is_none() {
                    if let Some(p) = &self.player {
                        let _ = p.engine.Pause();
                    }
                    let answer = choice(
                        hwnd,
                        if self.saved.is_some() {
                            "已保存的文件发生变化、不可访问或被占用。重新保存完整原片吗？\n选择“否”会丢弃原片，选择“取消”返回预览。"
                        } else {
                            "保存完整录屏原片吗？\n选择“否”会丢弃原片，选择“取消”返回预览。"
                        },
                        MB_YESNOCANCEL | MB_ICONQUESTION,
                    );
                    if answer == IDYES {
                        self.export(cfg, true, false, true);
                        return false;
                    }
                    if answer != IDNO {
                        return false;
                    }
                }
                self.player.take();
                if let Some(path) = self.source.take() {
                    storage::discard(&path)
                }
                return true;
            }
        }
        false
    }

    /// 消费媒体事件和窗口命令。仅在宿主消息派发已经返回后执行。
    pub fn pump(&mut self, cfg: &mut AppConfig, paths: &DataPaths, tray: &TrayIcon) -> bool {
        unsafe { self.update(cfg, paths, tray) }
    }
    unsafe fn update(&mut self, cfg: &mut AppConfig, paths: &DataPaths, tray: &TrayIcon) -> bool {
        while let Some(event) = self.job.as_ref().and_then(|j| j.rx.try_recv().ok()) {
            match event {
                Event::Ready(hw, hevc) => {
                    self.hardware = Some(hw);
                    self.hevc_supported = hevc;
                }
                Event::Running(start, base, hw) if self.phase != Phase::Finishing => {
                    self.phase = Phase::Live;
                    self.clock = (start, base);
                    self.hardware = Some(hw);
                    if self.full() && self.window.excluded {
                        self.small = true;
                        self.position(false);
                    }
                }
                Event::Paused(base) if self.phase != Phase::Finishing => {
                    self.phase = Phase::Paused;
                    self.clock = (0, base);
                }
                Event::Sound(ok) => self.sound_ok = ok,
                Event::DefaultInterval => tray.show_balloon(
                    "录屏使用系统默认采集间隔",
                    "当前系统无法调整采集间隔，实际帧率可能低于所选上限。",
                ),
                Event::Finishing => {
                    if !self.window.excluded {
                        self.position(false);
                    }
                    self.phase = Phase::Finishing;
                    unregister_global_hotkey(self.host, HOTKEY_ID_PAUSE);
                }
                Event::Error(e) => {
                    tray.show_balloon("无法完成录屏", &e);
                    return true;
                }
                Event::Done(None) => return true,
                Event::Done(Some((path, msg, _handoff))) => {
                    self.job.take();
                    if !msg.is_empty() {
                        tray.show_balloon("录屏已停止", &msg);
                    }
                    self.preview(path);
                    if cfg.record_auto_save {
                        self.export(cfg, false, false, false);
                    }
                }
                _ => {}
            }
        }
        if let Some(export) = &self.export {
            match export.receiver.try_recv() {
                Ok(Ok(path)) => {
                    let (copy, close) = (export.copy, export.close);
                    let (is_clip, gif) = (export.clip, export.gif);
                    self.export = None;
                    self.status_until = now() + 4 * SECOND;
                    let bytes = std::fs::metadata(&path.path).map_or(0, |m| m.len());
                    self.status = format!(
                        "已保存 {:.2} MB · {}",
                        bytes as f64 / 1e6,
                        path.path.display()
                    );
                    if !gif {
                        if is_clip {
                            if self.saved.as_ref().is_some_and(|f| {
                                f.path
                                    .as_os_str()
                                    .eq_ignore_ascii_case(path.path.as_os_str())
                            }) {
                                self.saved = None;
                            }
                            self.selected_file = Some(path)
                        } else {
                            if self.selected_file.as_ref().is_some_and(|f| {
                                f.path
                                    .as_os_str()
                                    .eq_ignore_ascii_case(path.path.as_os_str())
                            }) {
                                self.selected_file = None;
                            }
                            self.saved = Some(path)
                        }
                    }
                    if copy {
                        self.copy()
                    }
                    if close {
                        return self.close(cfg);
                    }
                }
                Ok(Err(e)) => {
                    self.status = if export
                        .transfer
                        .cancelled
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        "导出已取消，原片已保留".into()
                    } else {
                        format!("保存失败，原片已保留。{e}")
                    };
                    self.export = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.status = "保存中断，原片已保留".into();
                    self.export = None;
                }
                _ => {}
            }
        }
        let hwnd = self.window.hwnd;
        while let Some(a) = ui::pop() {
            use Action::*;
            if a == Close {
                if self.close(cfg) {
                    return true;
                }
                continue;
            }
            if self.previewing() {
                if a == Tick {
                    let hide = self.export.is_none()
                        && self.video_ready
                        && self.player.as_ref().is_some_and(|p| {
                            !p.engine.IsPaused().as_bool() && !p.engine.IsEnded().as_bool()
                        })
                        && !self.window.hover();
                    self.window.hide_controls(hide);
                }
                match a {
                    Primary => {
                        self.window
                            .ensure_visible(self.opts.size(), self.monitor.work_area_px);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    Interrupted => self
                        .window
                        .ensure_visible(self.opts.size(), self.monitor.work_area_px),
                    More => {
                        self.window.hide_tip();
                        let _ = ui::more(hwnd);
                    }
                    Mark(left, at) => self.marker(left, at),
                    Reset if self.export.is_none() => {
                        self.status.clear();
                        self.marks = None;
                        self.selected_file = None;
                    }
                    Gif(limit) => self.deliver(cfg, true, false, false, Some(limit)),
                    CancelExport => {
                        if let Some(ex) = &self.export {
                            ex.transfer
                                .cancelled
                                .store(true, std::sync::atomic::Ordering::Release);
                            self.status = "正在取消导出…".into();
                        }
                    }
                    PrepareDrag => self.export(cfg, false, false, false),
                    Folder => {
                        let dir = self
                            .selected()
                            .and_then(|p| p.path.parent())
                            .map(|p| p.to_owned())
                            .unwrap_or_else(|| resolve_default_save_dir(&cfg.last_save_dir));
                        if !dir.is_dir()
                            || windows::Win32::UI::Shell::ShellExecuteW(
                                hwnd,
                                windows::core::w!("open"),
                                &windows::core::HSTRING::from(dir.as_os_str()),
                                None,
                                None,
                                SW_SHOWNORMAL,
                            )
                            .0 as isize
                                <= 32
                        {
                            self.status = "无法打开保存目录，请先另存文件".into()
                        }
                    }
                    Drag => {
                        if let Some(path) = self.selected() {
                            let Some(_lock) = path.verified() else {
                                self.status = "成片已改变或被占用，请重新另存".into();
                                continue;
                            };
                            if let Err(e) = ui::drag(hwnd, &path.path) {
                                self.status = format!("拖放未完成 {e}");
                            }
                        }
                    }
                    Copy => self.export(cfg, false, true, false),
                    Save => self.export(cfg, true, false, false),
                    Top => {
                        self.top = !self.top;
                        let _ = SetWindowPos(
                            hwnd,
                            if self.top {
                                HWND_TOPMOST
                            } else {
                                HWND_NOTOPMOST
                            },
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                    Zoom(k) => {
                        self.pan = (0, 0);
                        self.window
                            .zoom(self.opts.size(), k, self.monitor.work_area_px);
                    }
                    ManualResize => {
                        self.window.scale.set(0.);
                        self.pan = (0, 0);
                    }
                    Pan(x, y) => {
                        self.pan.0 += x;
                        self.pan.1 += y;
                        ui::post(Resize);
                    }
                    Tick if !self.video_ready
                        && self
                            .player
                            .as_ref()
                            .is_some_and(|p| p.engine.GetReadyState() >= 2) =>
                    {
                        self.video_ready = true;
                        ui::post(Resize);
                    }
                    Resize if self.player.is_some() => {
                        let (w, h) = self.window.resize_child();
                        if let Some(p) = &self.player {
                            p.resize(w, h, self.window.scale.get(), &mut self.pan);
                        }
                    }
                    _ => {
                        if let Some(p) = &self.player {
                            match a {
                                Play => p.toggle(),
                                Skip(d) => p.seek(p.engine.GetCurrentTime() + d as f64),
                                Seek(x) => p.seek(x as f64 * p.engine.GetDuration() / TRACK as f64),
                                Nudge(d) => {
                                    let _ = p.engine.Pause();
                                    p.seek(p.engine.GetCurrentTime() + d as f64 / 10.);
                                }
                                Speed => {
                                    let next = match p.engine.GetPlaybackRate() {
                                        1. => 1.5,
                                        1.5 => 2.,
                                        _ => 1.,
                                    };
                                    let _ = p.engine.SetPlaybackRate(next);
                                }
                                Volume => {
                                    let vol = p.engine.GetVolume();
                                    let _ = p.engine.SetVolume(if vol <= 0.01 {
                                        1.
                                    } else {
                                        (vol - 0.25).max(0.)
                                    });
                                }
                                Tick if p.failed()
                                    || (!self.video_ready
                                        && now() - self.ready_at > 8 * SECOND) =>
                                {
                                    self.status = "预览解码失败，仍可保存原片".into();
                                    self.player.take();
                                }
                                _ => {}
                            }
                        }
                    }
                }
                continue;
            }
            match a {
                Interrupted => {
                    self.stop(self.phase == Phase::Setup);
                    tray.show_balloon("录屏已停止", "屏幕或会话发生变化");
                }
                Primary | Start if self.phase == Phase::Setup => {
                    if !cfg.hotkey_record_pause.is_empty() {
                        if let Err(e) = register_global_hotkey(
                            self.host,
                            HOTKEY_ID_PAUSE,
                            &cfg.hotkey_record_pause,
                        ) {
                            tray.show_balloon("暂停快捷键不可用", &e);
                        }
                    }
                    cfg.record_audio = self.opts.sound;
                    cfg.record_cursor = self.opts.cursor;
                    cfg.record_fps = self.opts.fps.min(60);
                    if let Err(e) = save_config(paths, cfg) {
                        tray.show_balloon("录屏选项未保存", &e);
                    }
                    if !self.window.excluded {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                        tray.show_balloon("录屏控制条已隐藏", "可使用托盘菜单或已注册的热键停止。");
                    }
                    self.phase = Phase::Starting;
                    // 只抑制连按同一主操作。停止按钮、托盘和中断命令始终可用。
                    self.ignore_primary_until = if a == Primary { now() + SECOND / 4 } else { 0 };
                    self.send(Command::Start(self.opts));
                }
                Primary | Stop if self.phase.should_stop(a, self.ignore_primary_until, now()) => {
                    self.stop(false)
                }
                ToggleSnapshotVisibility
                    if self.phase == Phase::Setup || self.allows_snapshot() =>
                {
                    self.window.hide_tip();
                    cfg.record_snapshot_visible = !cfg.record_snapshot_visible;
                    if let Err(e) = save_config(paths, cfg) {
                        tray.show_balloon("截图入画选项未保存", &e);
                    }
                }
                Snapshot if self.allows_snapshot() => {
                    self.window.hide_tip();
                    let _ = PostMessageW(
                        self.host,
                        WM_HOTKEY,
                        windows::Win32::Foundation::WPARAM(HOTKEY_ID_CAPTURE as usize),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
                Pause if self.phase == Phase::Live => self.send(Command::Pause(now())),
                Pause if self.phase == Phase::Paused => self.send(Command::Resume),
                ToggleAudio if self.phase == Phase::Setup => self.opts.sound = !self.opts.sound,
                ToggleAudio
                    if self.opts.sound && matches!(self.phase, Phase::Paused | Phase::Live) =>
                {
                    self.muted = !self.muted;
                    self.send(Command::Mute(now(), self.muted));
                }
                Codec if self.phase == Phase::Setup && self.hevc_supported => {
                    if let Some(value) = self.window.pick(
                        Codec,
                        &[("H.264", 0), ("HEVC", 1)],
                        u32::from(self.opts.hevc),
                    ) {
                        self.opts.hevc = value == 1;
                    }
                }
                ToggleCursor if self.phase == Phase::Setup => self.opts.cursor = !self.opts.cursor,
                Fps if self.phase == Phase::Setup => {
                    let choices = [("30 fps", 30), ("60 fps", 60), ("120 fps", 120)];
                    let count =
                        if self.hardware == Some(true) && source::high_refresh(self.opts.region) {
                            3
                        } else {
                            2
                        };
                    if let Some(rate) = self.window.pick(Fps, &choices[..count], self.opts.fps) {
                        self.opts.fps = rate
                    }
                }
                Expand if self.small => {
                    self.small = false;
                    self.position(false);
                }
                Tick if self.full()
                    && self.window.excluded
                    && !self.small
                    && matches!(self.phase, Phase::Live | Phase::Paused)
                    && !self.window.hover() =>
                {
                    self.small = true;
                    self.position(false);
                }
                _ => {}
            }
        }
        self.refresh(cfg.record_snapshot_visible);
        false
    }

    unsafe fn refresh(&mut self, snapshot_visible: bool) {
        use bar::{Mode, View};
        let (w, h) = self.opts.size();
        let mut v = View {
            snapshot_visible,
            ..Default::default()
        };
        let hw = match self.hardware {
            Some(true) => "硬件编码",
            Some(false) => "兼容模式 30 fps",
            None => "正在准备编码器",
        };
        match self.phase {
            Phase::Setup => {
                v.title = format!("{w} × {h}");
                v.detail = format!("{hw} · 固定区域，经过的窗口和通知都会入画");
                v.mode = Mode::Setup {
                    fps: self.opts.fps,
                    hevc: self.hevc_supported.then_some(self.opts.hevc),
                    cursor: self.opts.cursor,
                    sound: self.opts.sound,
                };
            }
            Phase::Starting => {
                v.mode = Mode::Starting;
                v.title = "正在准备录制…".into();
                v.detail = "红点出现后开始计时".into();
            }
            Phase::Finishing => {
                v.title = "正在生成 MP4…".into();
            }
            Phase::Live | Phase::Paused => {
                let paused = self.phase == Phase::Paused;
                let t = self.clock.1 + if paused { 0 } else { now() - self.clock.0 };
                v.title = duration(t);
                v.detail = format!(
                    "{} · {w} × {h} · {hw} · {}",
                    if paused { "已暂停" } else { "录制中" },
                    if !self.opts.sound {
                        "无声视频"
                    } else if !self.sound_ok {
                        "音频设备断开"
                    } else if self.muted {
                        "已静音"
                    } else {
                        "系统音已开启"
                    }
                );
                v.mode = Mode::Live {
                    paused,
                    audio: self.opts.sound.then_some(!self.muted),
                    disconnected: !self.sound_ok,
                };
                v.small = self.small;
                v.compact = self.full();
            }
            Phase::Preview => {
                v.video = Some((w, h));
                v.title = "正在载入视频…".into();
                let (mut playing, mut speed, mut volume) = (None, 1., None);
                if let Some(p) = &self.player {
                    let d = p.engine.GetDuration();
                    let t = p.engine.GetCurrentTime();
                    if d > 0. && d.is_finite() {
                        let pos =
                            |secs: f64| ((secs / d).clamp(0., 1.) * TRACK as f64).round() as u32;
                        v.progress = pos(t);
                        let time = |s: f64| {
                            let text = duration((s * SECOND as f64).round() as i64);
                            if d < 3600. {
                                text[3..].to_owned()
                            } else {
                                text
                            }
                        };
                        v.title = format!("{} / {}", time(t), time(d));
                        if p.engine.IsPaused().as_bool() {
                            v.title = format!(
                                "{}.{:01} / {}",
                                time(t),
                                (t * 10.).floor() as u64 % 10,
                                time(d)
                            );
                        }
                        if let Some(r) = self.marks {
                            let ticks = (d * SECOND as f64) as i64;
                            if ticks > 0 {
                                v.marks = Some((
                                    pos(r.start as f64 / SECOND as f64),
                                    pos(r.end as f64 / SECOND as f64),
                                ));
                                v.title = format!(
                                    "{:.2} – {:.2} s",
                                    r.start as f64 / 1e7,
                                    r.end as f64 / 1e7
                                );
                            }
                        }
                    }
                    playing = Some(!p.engine.IsPaused().as_bool() && !p.engine.IsEnded().as_bool());
                    speed = p.engine.GetPlaybackRate();
                    if p.engine.HasAudio().as_bool() {
                        volume = Some((p.engine.GetVolume() * 100.).round() as u8);
                    }
                }
                v.detail = if v.marks.is_some() {
                    "拖动端点 · Shift + ←/→ 微调后按 I/O · R 清除".into()
                } else {
                    format!("{w} × {h} · 滚轮缩放 · 0 适应 · 1 原大 · Alt 拖动查看")
                };
                if self.status_until > 0 && now() >= self.status_until {
                    self.status.clear();
                    self.status_until = 0;
                }
                if !self.status.is_empty() {
                    v.detail = self.status.clone();
                    v.title = self
                        .status
                        .split(" · ")
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                }
                if let Some(ex) = &self.export {
                    let progress = ex
                        .transfer
                        .percent
                        .load(std::sync::atomic::Ordering::Relaxed);
                    if !ex
                        .transfer
                        .cancelled
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        v.title = format!(
                            "{} {progress}%{}",
                            if ex.clip { "导出" } else { "保存" },
                            if ex.close { " · 完成后关闭" } else { "" }
                        );
                    }
                    v.detail = "Esc 切换完成后关闭 · 保存期间暂不可修改选段".into();
                }
                v.mode = Mode::Preview {
                    playing,
                    speed,
                    volume,
                    saved: self.selected().is_some(),
                    exporting: self.export.is_some(),
                };
            }
        }
        self.window.view(v);
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        unregister_global_hotkey(self.host, HOTKEY_ID_PAUSE);
    }
}
