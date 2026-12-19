//! 单屏区域录制，UI 和媒体线程只通过值类型命令与事件通信。
mod audio;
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
    Fps,
    Codec,
    Play,
    Skip(i8),
    Seek(u16),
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
    Mark(bool, Option<u16>),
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
use session::{Command, Event, Job};
use std::{path::PathBuf, sync::mpsc::Receiver};
pub use storage::pending;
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
struct Export {
    receiver: Receiver<std::io::Result<PathBuf>>,
    copy: bool,
    close: bool,
    gif: bool,
    clip: bool,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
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
    saved: Option<PathBuf>,
    marks: Option<clip::Range>,
    selected_file: Option<PathBuf>,
    export: Option<Export>,
    status: String,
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
impl Recorder {
    pub fn new(
        host: HWND,
        dev: ID3D11Device,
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
        let mut r = Self::base(host, dev, monitor, opts)?;
        r.job = Some(Job::new(r.dev.clone(), opts)?);
        unsafe {
            if !r.full() {
                r.window.outline(region);
            }
            r.position(true);
            r.refresh();
        }
        Ok(r)
    }
    fn base(
        host: HWND,
        dev: ID3D11Device,
        monitor: MonitorInfo,
        opts: Options,
    ) -> Result<Self, String> {
        let window = unsafe { ui::Window::new() }.map_err(|e| e.to_string())?;
        Ok(Self {
            player: None,
            window,
            dev,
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
    pub fn recover(host: HWND, dev: ID3D11Device, path: PathBuf) -> Result<Self, String> {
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
        let mut r = Self::base(host, dev, monitor, opts)?;
        unsafe {
            r.preview(path);
            r.refresh();
        }
        Ok(r)
    }
    pub fn saving(&self) -> bool {
        self.export.is_some()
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
    unsafe fn position(&self, focus: bool) {
        self.window.position(
            self.opts.region,
            self.monitor.work_area_px,
            self.monitor.scale_factor(),
            self.small,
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
    fn selected(&self) -> Option<&PathBuf> {
        if self.marks.is_some() {
            self.selected_file.as_ref()
        } else {
            self.saved.as_ref()
        }
    }
    fn copy(&mut self) {
        if let Some(path) = self.selected() {
            self.status = match clipboard::copy_video_file(self.window.hwnd, path) {
                Ok(()) => "视频文件已复制，可关闭预览后粘贴".into(),
                Err(e) => format!("已保存，复制失败。{e}"),
            };
        }
    }
    unsafe fn marker(&mut self, left: bool, at: Option<u16>) {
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
                |v| v as i64 * d / 1000,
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
        if !choose && self.selected().is_some_and(|p| p.is_file()) {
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
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = cancel.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("LumiPin-SaveVideo".into())
            .spawn(move || {
                let _ = tx.send(if let Some(section) = range {
                    clip::export(&src, &dest, section, gif, choose, &stop)
                } else {
                    storage::save(&src, &dest, choose)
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
            cancel,
        });
        self.status = "正在保存，请稍候…".into();
    }
    unsafe fn close(&mut self, cfg: &AppConfig) -> bool {
        if self.export.is_some() {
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
                if self.saved.as_ref().is_none_or(|p| !p.is_file()) {
                    if let Some(p) = &self.player {
                        let _ = p.engine.Pause();
                    }
                    let answer = choice(
                        hwnd,
                        "保存完整录屏原片吗？\n选择“否”会丢弃原片，选择“取消”返回预览。",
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
                Event::Done(Some((path, msg))) => {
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
                    let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
                    self.status =
                        format!("已保存 {:.2} MB · {}", bytes as f64 / 1e6, path.display());
                    if !gif {
                        if is_clip {
                            if self.saved.as_ref().is_some_and(|f| {
                                f.as_os_str().eq_ignore_ascii_case(path.as_os_str())
                            }) {
                                self.saved = None;
                            }
                            self.selected_file = Some(path)
                        } else {
                            if self.selected_file.as_ref().is_some_and(|f| {
                                f.as_os_str().eq_ignore_ascii_case(path.as_os_str())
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
                    self.status = if export.cancel.load(std::sync::atomic::Ordering::Acquire) {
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
                        let _ = SetForegroundWindow(hwnd);
                    }
                    More => {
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
                            ex.cancel.store(true, std::sync::atomic::Ordering::Release);
                            self.status = "正在取消导出…".into();
                        }
                    }
                    PrepareDrag => self.export(cfg, false, false, false),
                    Folder => {
                        let dir = self
                            .selected()
                            .and_then(|p| p.parent())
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
                            if let Err(e) = ui::drag(hwnd, path) {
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
                                Seek(x) => p.seek(x as f64 * p.engine.GetDuration() / 1000.),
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
                    self.send(Command::Start(self.opts));
                }
                Primary | Stop if matches!(self.phase, Phase::Live | Phase::Paused) => {
                    self.stop(false)
                }
                Primary if self.phase == Phase::Starting => self.stop(true),
                Pause if self.phase == Phase::Live => self.send(Command::Pause(now())),
                Pause if self.phase == Phase::Paused => self.send(Command::Resume),
                ToggleAudio if self.phase == Phase::Setup => self.opts.sound = !self.opts.sound,
                ToggleAudio
                    if self.opts.sound && matches!(self.phase, Phase::Paused | Phase::Live) =>
                {
                    self.muted = !self.muted;
                    self.send(Command::Mute(self.muted));
                }
                Codec if self.phase == Phase::Setup && self.hevc_supported => {
                    self.opts.hevc = !self.opts.hevc
                }
                ToggleCursor if self.phase == Phase::Setup => self.opts.cursor = !self.opts.cursor,
                Fps if self.phase == Phase::Setup => {
                    self.opts.fps = match self.opts.fps {
                        30 => 60,
                        60 if self.hardware == Some(true)
                            && source::high_refresh(self.opts.region) =>
                        {
                            120
                        }
                        _ => 30,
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
        self.refresh();
        false
    }

    unsafe fn refresh(&self) {
        use Action::*;
        let mut v = ui::View::default();
        let (w, h) = self.opts.size();
        let on = |b| if b { "开" } else { "关" };
        let hw = match self.hardware {
            Some(true) => "硬编",
            Some(false) => "兼容模式 30 fps",
            None => "正在准备",
        };
        match self.phase {
            Phase::Setup => {
                v.title = format!(
                    "{} × {}   ·   {}   ·   固定区域，含经过的窗口和通知{}",
                    w,
                    h,
                    hw,
                    if self.opts.sound {
                        "及默认输出设备声音"
                    } else {
                        ""
                    }
                );
                v.buttons = vec![
                    (Fps, format!("{} fps", self.opts.fps)),
                    (ToggleCursor, format!("指针 {}", on(self.opts.cursor))),
                    (ToggleAudio, format!("系统音 {}", on(self.opts.sound))),
                    (Start, "开始录制".into()),
                    (Close, "取消".into()),
                ];
                if self.hevc_supported {
                    v.buttons.insert(
                        1,
                        (Codec, if self.opts.hevc { "HEVC" } else { "H.264" }.into()),
                    );
                }
            }
            Phase::Starting | Phase::Finishing => {
                if self.phase == Phase::Starting {
                    v.title = "正在准备录制，红点出现后开始计时".into();
                    v.buttons.push((Close, "取消准备".into()));
                } else {
                    v.title = "录制已停止，正在生成 MP4…".into();
                }
            }
            Phase::Live | Phase::Paused => {
                let live = self.phase == Phase::Live;
                let t = self.clock.1 + if live { now() - self.clock.0 } else { 0 };
                v.small = self.small;
                v.compact = self.full();
                v.title = format!("{} {}", if live { "●" } else { "Ⅱ" }, duration(t));
                if !self.small {
                    v.title += &format!("   ·   {w} × {h}   ·   {hw}");
                    if self.opts.sound {
                        v.buttons.push((
                            ToggleAudio,
                            if !self.sound_ok {
                                "设备断开"
                            } else if self.muted {
                                "已静音"
                            } else {
                                "系统音 开"
                            }
                            .into(),
                        ))
                    }
                    v.buttons
                        .push((Pause, if live { "暂停" } else { "继续" }.into()));
                }
                v.buttons.push((Stop, "停止".into()));
                if !self.small {
                    v.buttons.push((Close, "丢弃…".into()));
                }
            }
            Phase::Preview => {
                v.video = Some((w, h));
                let mut title = format!("{w} × {h}");
                if let Some(p) = &self.player {
                    let d = p.engine.GetDuration();
                    let t = p.engine.GetCurrentTime();
                    if d > 0. && d.is_finite() {
                        v.progress = (t * 1000. / d).clamp(0., 1000.) as u16;
                        title = format!(
                            "{} / {}   ·   {title}",
                            duration((t * SECOND as f64) as i64),
                            duration((d * SECOND as f64).round() as i64)
                        );
                    } else {
                        title = "正在载入视频…".into()
                    }
                    v.buttons.push((
                        Play,
                        if p.engine.IsPaused().as_bool() || p.engine.IsEnded().as_bool() {
                            "播放"
                        } else {
                            "暂停"
                        }
                        .into(),
                    ));
                    v.buttons
                        .push((Speed, format!("{}×", p.engine.GetPlaybackRate())));
                    if p.engine.HasAudio().as_bool() {
                        v.buttons
                            .push((Volume, format!("音 {:.0}%", p.engine.GetVolume() * 100.)));
                    }
                }
                v.title = if self.status.is_empty() {
                    format!(
                        "{title}   ·   滚轮缩放 · 0 适应 · 1 原大 · Alt 拖动查看 · 复制会保存文件"
                    )
                } else {
                    self.status.clone()
                };
                v.buttons.extend([
                    (More, "更多".into()),
                    (
                        Copy,
                        if self.marks.is_some() {
                            "复制段"
                        } else {
                            "复制"
                        }
                        .into(),
                    ),
                    (
                        Save,
                        if self.marks.is_some() {
                            "存选段"
                        } else {
                            "另存为"
                        }
                        .into(),
                    ),
                    (Close, "关闭".into()),
                ]);
                if let (Some(r), Some(p)) = (self.marks, &self.player) {
                    let d = (p.engine.GetDuration() * SECOND as f64) as i64;
                    if d > 0 {
                        v.marks = Some(((r.start * 1000 / d) as u16, (r.end * 1000 / d) as u16));
                        if self.status.is_empty() {
                            v.title = format!(
                                "选段 {:.2} – {:.2} 秒 · 拖动绿色端点 · R 清除 · {}",
                                r.start as f64 / 1e7,
                                r.end as f64 / 1e7,
                                v.title
                            );
                        }
                    }
                }
                if self.selected().is_some() {
                    v.buttons
                        .insert(1.min(v.buttons.len()), (Drag, "拖出".into()));
                }
                if self.export.as_ref().is_some_and(|e| e.clip) {
                    v.buttons = vec![(CancelExport, "取消导出".into())]
                }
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
