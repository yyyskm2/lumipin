//! 单个媒体工作线程。WGC 的回调仅唤醒，不持有帧，不在 UI 上等待编码或写盘。
use super::{
    audio::Audio,
    media::{Runtime, Writer},
    now,
    source::{Converter, Source},
    storage, Options, SECOND,
};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    core::{Error, Result},
    Win32::{Foundation::E_FAIL, Graphics::Direct3D11::ID3D11Device, System::WinRT::*},
};

pub(super) enum Command {
    Start(Options),
    Pause(i64),
    Resume,
    Mute(i64, bool),
    Stop(i64),
    Discard,
}
pub(super) enum Event {
    Ready(bool, bool),
    Running(i64, i64, bool),
    Paused(i64),
    Sound(bool),
    DefaultInterval,
    Finishing,
    Done(Option<(PathBuf, String, Runtime)>),
    Error(String),
}
// 只有状态变化才唤醒宿主，避免首帧和封尾消息额外等待控制条计时器。
struct Events {
    tx: Sender<Event>,
    ui_thread: u32,
}
impl Events {
    fn send(&self, event: Event) -> std::result::Result<(), mpsc::SendError<Event>> {
        self.tx.send(event)?;
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_NULL};
            let _ = PostThreadMessageW(
                self.ui_thread,
                WM_NULL,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
        Ok(())
    }
}
pub(super) struct Job {
    tx: Sender<Command>,
    pub rx: Receiver<Event>,
    handle: JoinHandle<()>,
}
/// 截图与保存框各有自己的消息循环。这里只借用命令通道，避免重入宿主或等待弹窗返回。
struct Route {
    tx: Sender<Command>,
    worker: thread::Thread,
    paused: bool,
    stopped: bool,
}
thread_local! {
    static ROUTE: std::cell::RefCell<Option<Route>> = const {std::cell::RefCell::new(None)};
}
pub struct SnapshotControls(std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for SnapshotControls {
    fn drop(&mut self) {
        ROUTE.with(|r| r.take());
    }
}
#[test]
fn nested_hotkeys_reach_worker_immediately_and_expire() {
    use crate::win::hotkey::{HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD};
    let (tx, rx) = mpsc::channel();
    ROUTE.with(|r| {
        r.replace(Some(Route {
            tx,
            worker: thread::current(),
            paused: false,
            stopped: false,
        }))
    });
    let guard = SnapshotControls(std::marker::PhantomData);
    let begin = now();
    assert!(snapshot_hotkey(HOTKEY_ID_PAUSE));
    assert!(matches!(rx.try_recv(),Ok(Command::Pause(t)) if t>=begin));
    assert!(snapshot_hotkey(HOTKEY_ID_PAUSE));
    assert!(matches!(rx.try_recv(), Ok(Command::Resume)));
    assert!(snapshot_hotkey(HOTKEY_ID_RECORD));
    assert!(snapshot_hotkey(HOTKEY_ID_RECORD));
    assert!(matches!(rx.try_recv(),Ok(Command::Stop(t)) if t>=begin));
    assert!(rx.try_recv().is_err());
    drop(guard);
    assert!(!snapshot_hotkey(HOTKEY_ID_RECORD));
    while super::ui::pop().is_some() {}
}
#[test]
#[ignore = "短暂打开系统图片保存框，用同线程计时器验证暂停和停止，不保存文件"]
fn native_hotkeys_during_save_dialog() {
    use crate::win::hotkey::{HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD};
    use windows::Win32::{
        Foundation::HWND,
        System::Com::COINIT_APARTMENTTHREADED,
        UI::WindowsAndMessaging::{KillTimer, SetTimer},
    };
    thread_local! { static ID: std::cell::Cell<i32> = const { std::cell::Cell::new(0) }; }
    unsafe extern "system" fn trigger(_: HWND, _: u32, _: usize, _: u32) {
        snapshot_hotkey(ID.with(|id| id.get()));
    }
    let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED).unwrap();
    for id in [HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD] {
        let (tx, rx) = mpsc::channel();
        ROUTE.with(|r| {
            r.replace(Some(Route {
                tx,
                worker: thread::current(),
                paused: false,
                stopped: false,
            }))
        });
        let _guard = SnapshotControls(std::marker::PhantomData);
        ID.with(|active| active.set(id));
        let timer = unsafe { SetTimer(HWND::default(), 0, 500, Some(trigger)) };
        assert_ne!(timer, 0);
        let selected = crate::win::clipboard::show_save_dialog(
            HWND::default(),
            Some(&std::env::temp_dir()),
            "LumiPin-自动取消测试.png",
            false,
        );
        unsafe { KillTimer(HWND::default(), timer).unwrap() };
        assert!(selected.is_none());
        assert!(matches!(
            (rx.try_recv(), id),
            (Ok(Command::Pause(_)), HOTKEY_ID_PAUSE) | (Ok(Command::Stop(_)), HOTKEY_ID_RECORD)
        ));
        assert!(super::ui::interrupted());
        while super::ui::pop().is_some() {}
    }
}
pub fn snapshot_hotkey(id: i32) -> bool {
    use crate::win::hotkey::{HOTKEY_ID_PAUSE, HOTKEY_ID_RECORD};
    let sent = ROUTE.with(|r| {
        let mut route = r.borrow_mut();
        let Some(route) = route.as_mut() else {
            return false;
        };
        if !matches!(id, HOTKEY_ID_PAUSE | HOTKEY_ID_RECORD) {
            return false;
        }
        if !route.stopped {
            let cmd = if id == HOTKEY_ID_RECORD {
                route.stopped = true;
                Command::Stop(now())
            } else {
                route.paused = !route.paused;
                if route.paused {
                    Command::Pause(now())
                } else {
                    Command::Resume
                }
            };
            let _ = route.tx.send(cmd);
            route.worker.unpark();
        }
        true
    });
    if sent {
        super::ui::post(super::Action::EndSnapshot);
        crate::win::clipboard::cancel_image_dialog();
    }
    sent
}
impl Job {
    pub fn bind(&self, paused: bool) -> SnapshotControls {
        ROUTE.with(|r| {
            r.replace(Some(Route {
                tx: self.tx.clone(),
                worker: self.handle.thread().clone(),
                paused,
                stopped: false,
            }))
        });
        SnapshotControls(std::marker::PhantomData)
    }
    pub fn new(device: ID3D11Device, opts: Options) -> std::result::Result<Self, String> {
        let (tx, commands) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let events = Events {
            tx: events,
            ui_thread: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        };
        let handle = thread::Builder::new()
            .name("LumiPin-Record".into())
            .spawn(move || {
                let status = unsafe { worker(device, opts, commands, &events) };
                let _ = events.send(match status {
                    Ok(v) => Event::Done(v),
                    Err(e) => Event::Error(e.to_string()),
                });
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, rx, handle })
    }
    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
        self.handle.thread().unpark();
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.send(Command::Stop(now()));
    }
}

struct WinRt;
impl Drop for WinRt {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
struct Staging(PathBuf, bool);
impl Drop for Staging {
    fn drop(&mut self) {
        if !self.1 {
            storage::discard(&self.0)
        }
    }
}
fn fail(msg: &str) -> Error {
    Error::new(E_FAIL, msg)
}
unsafe fn prepare(
    dev: &ID3D11Device,
    mut opts: Options,
    file: &std::path::Path,
) -> Result<(Writer, Converter, Options)> {
    let convert = Converter::new(dev, &opts)?;
    if let Ok(writer) = Writer::open(dev, &opts, file, true) {
        if writer.hardware || (opts.fps == 30 && !opts.hevc) {
            return Ok((writer, convert, opts));
        }
        let _ = writer.finish();
    }
    if opts.hevc || opts.fps == 120 {
        return Err(fail(
            "本机无法硬编此尺寸和帧率，请选择 H.264 和 30 或 60 fps",
        ));
    }
    opts.fps = 30;
    let _ = std::fs::remove_file(file);
    Ok((Writer::open(dev, &opts, file, false)?, convert, opts))
}
unsafe fn worker(
    dev: ID3D11Device,
    initial: Options,
    rx: Receiver<Command>,
    tx: &Events,
) -> Result<Option<(PathBuf, String, Runtime)>> {
    RoInitialize(RO_INIT_MULTITHREADED)?;
    let _winrt = WinRt;
    let mf = Runtime::new()?;
    let mut file = Staging(storage::reserve().map_err(|e| fail(&e))?, false);
    if storage::available(&file.0)? < 384 * 1024 * 1024 {
        return Err(fail("暂存盘空间不足，请预留 384 MiB 以上空间"));
    }
    // 确认条打开后预建编码器和空帧池，收到开始前不启动抓屏或音频。
    let (mut writer, mut converter, mut opts) = prepare(&dev, initial, &file.0)?;
    let mut capture = Source::prepare(&dev, &opts, &mut converter)?;
    let _ = tx.send(Event::Ready(
        writer.hardware,
        super::media::hevc_available(),
    ));
    let Ok(Command::Start(chosen)) = rx.recv() else {
        let _ = writer.finish();
        return Ok(None);
    };
    if chosen.fps != initial.fps || chosen.sound != initial.sound || chosen.hevc != initial.hevc {
        let _ = writer.finish();
        let _ = std::fs::remove_file(&file.0);
        drop(capture);
        (writer, converter, opts) = prepare(&dev, chosen, &file.0)?;
        capture = Source::prepare(&dev, &opts, &mut converter)?;
    }
    opts.cursor = chosen.cursor;
    let audio = if opts.sound {
        Some(
            Audio::start()
                .map_err(|e| Error::new(e.code(), "无法打开系统音频回环，可关闭系统音后重试"))?,
        )
    } else {
        None
    };
    let mut session = Session {
        dev: &dev,
        opts,
        rx,
        tx,
        writer: &writer,
        converter,
        audio,
        base: 0,
        origin: None,
        edge: 0,
    };
    let result = session.record(&file.0, capture);
    let audio_warning = session
        .audio
        .as_ref()
        .and_then(|a| a.warning(writer.longest_write.get()));
    let has_frames = session.edge > 0;
    drop(session);
    let _ = tx.send(Event::Finishing);
    if matches!(result, Ok(true)) {
        let _ = writer.finish();
        return Ok(None);
    }
    file.1 = has_frames;
    let finalize = writer.finish();
    if !has_frames {
        result?;
        return Err(fail("未获得有效视频帧，录制已结束"));
    }
    finalize.map_err(|e| {
        Error::new(
            e.code(),
            format!("封尾失败，已保留临时文件 {}", file.0.display()),
        )
    })?;
    super::media::inspect(&file.0).map_err(|e| {
        Error::new(
            e.code(),
            format!("无法读取视频，保留在 {}", file.0.display()),
        )
    })?;
    Ok(Some((
        file.0.clone(),
        result
            .err()
            .map(|e| format!("录制中断，已保留可用部分。{e}"))
            .or(audio_warning)
            .unwrap_or_default(),
        // 保持媒体平台到预览接手，避免在封尾和播放之间卸载后立即重新初始化。
        mf,
    )))
}

struct Session<'a> {
    dev: &'a ID3D11Device,
    opts: Options,
    rx: Receiver<Command>,
    tx: &'a Events,
    writer: &'a Writer,
    converter: Converter,
    audio: Option<Audio>,
    base: i64,
    origin: Option<i64>,
    edge: i64,
}
impl Session<'_> {
    unsafe fn cut(&mut self, at: i64) -> Result<()> {
        if let Some(origin) = self.origin.take() {
            let end = (self.base + at - origin).max(self.edge + 1);
            self.writer.video(&self.converter.last, self.edge, end)?;
            if let Some(a) = self.audio.as_mut() {
                a.drain(origin, self.base);
                a.write_to(self.writer, end, true)?;
                a.paused();
            }
            self.edge = end;
            self.base = end;
        }
        Ok(())
    }
    unsafe fn record(&mut self, path: &std::path::Path, capture: Source) -> Result<bool> {
        let mut begin = now();
        let mut source = Some(capture.start(&self.opts)?);
        if source.as_ref().is_some_and(|s| s.default_interval) {
            let _ = self.tx.send(Event::DefaultInterval);
        }
        let mut last_disk = begin;
        let mut tick = 0;
        let mut sound = true;
        let period = SECOND / self.opts.fps as i64;
        loop {
            let command = if source.is_none() {
                Some(self.rx.recv().unwrap_or(Command::Stop(now())))
            } else {
                match self.rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(mpsc::TryRecvError::Disconnected) => Some(Command::Stop(now())),
                    Err(_) => None,
                }
            };
            match command {
                Some(Command::Stop(t)) => {
                    self.cut(t)?;
                    return Ok(false);
                }
                Some(Command::Discard) => return Ok(true),
                Some(Command::Pause(t)) if source.is_some() => {
                    source.take();
                    self.cut(t)?;
                    let _ = self.tx.send(Event::Paused(self.base));
                    continue;
                }
                Some(Command::Resume) if source.is_none() => {
                    if let Some(a) = self.audio.as_mut() {
                        a.reconnect_if_needed();
                    }
                    begin = now();
                    source = Some(
                        Source::prepare(self.dev, &self.opts, &mut self.converter)?
                            .start(&self.opts)?,
                    );
                    tick = 0;
                    continue;
                }
                Some(Command::Mute(at, value)) => {
                    if let Some(a) = self.audio.as_mut() {
                        a.switch(
                            self.base + self.origin.map_or(0, |t| (at - t).max(0)),
                            value,
                        );
                    }
                    continue;
                }
                _ => {}
            }
            let Some(source) = source.as_ref() else {
                continue;
            };
            let clock = now();
            if clock - last_disk >= 5 * SECOND {
                last_disk = clock;
                if storage::available(path)? < 256 * 1024 * 1024 {
                    self.cut(clock)?;
                    return Err(fail("暂存盘可用空间不足 256 MiB"));
                }
                self.dev.GetDeviceRemovedReason()?;
            }
            if self.origin.is_none() && clock - begin > 5 * SECOND {
                return Err(fail("5 秒内未收到画面，请检查捕获权限或屏幕状态"));
            }
            // 最多取本次帧池容量，画面落后时只保留更新的一帧。
            let mut newest = None;
            for _ in 0..2 {
                if let Some(frame) = source.next(&self.opts)? {
                    newest = Some(frame)
                } else {
                    break;
                }
            }
            if let Some(frame) = newest {
                let t = frame.time()?;
                if t >= begin {
                    if let Some(origin) = self.origin {
                        let pts = self.base + t - origin;
                        if pts > self.edge
                            && t - origin + period / 8 >= tick * SECOND / self.opts.fps as i64
                        {
                            self.writer.video(&self.converter.last, self.edge, pts)?;
                            self.edge = pts;
                            self.converter.convert(&frame.texture()?)?;
                            tick = ((t - origin + period / 8) * self.opts.fps as i64 / SECOND) + 1;
                        }
                    } else {
                        self.converter.convert(&frame.texture()?)?;
                        self.origin = Some(t);
                        tick = 1;
                        let _ = self
                            .tx
                            .send(Event::Running(t, self.base, self.writer.hardware));
                    }
                }
            }
            if let Some(origin) = self.origin {
                let end = self.base + clock - origin;
                let limit = if self.edge == self.base {
                    period
                } else {
                    SECOND / 2
                };
                if end - self.edge >= limit {
                    self.writer
                        .video(&self.converter.last, self.edge, self.edge + limit)?;
                    self.edge += limit;
                }
                if let Some(a) = self.audio.as_mut() {
                    a.drain(origin, self.base);
                    if a.ready() != sound {
                        sound = a.ready();
                        let _ = self.tx.send(Event::Sound(sound));
                    }
                    a.write_to(self.writer, end - 800_000, false)?;
                }
            }
            thread::park_timeout(Duration::from_millis(if self.audio.is_some() {
                10
            } else if self.origin.is_none() || self.edge == self.base {
                16
            } else {
                100
            }));
        }
    }
}
