//! 有界后台队列。按需启动，空闲超时自动退出，关闭或改选后跳过尚未开始的任务。
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

type Job = Box<dyn FnOnce() + Send + 'static>;
struct State {
    running: bool,
    active: bool,
    queue: VecDeque<(Option<Ticket>, Job, bool)>,
}
pub struct Queue {
    name: &'static str,
    idle_timeout: Duration,
    state: Mutex<State>,
    changed: Condvar,
}
pub static OCR: Queue = Queue::with_timeout("LumiPin-OCR", DEFAULT_IDLE_TIMEOUT);
// 快译不排在尚未返回的 AI 网络请求之后。
pub static QUICK: Queue = Queue::with_timeout("LumiPin-Quick", DEFAULT_IDLE_TIMEOUT);
pub static TRANSLATE: Queue = Queue::with_timeout("LumiPin-Trans", DEFAULT_IDLE_TIMEOUT);
pub static IO: Queue = Queue::with_timeout("LumiPin-IO", DEFAULT_IDLE_TIMEOUT);
impl Queue {
    pub const fn with_timeout(name: &'static str, idle_timeout: Duration) -> Self {
        Self {
            name,
            idle_timeout,
            state: Mutex::new(State {
                running: false,
                active: false,
                queue: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }
    /// 查询后台工作线程当前是否处于存活运行状态。
    pub fn is_running(&self) -> bool {
        self.state.lock().map(|s| s.running).unwrap_or(false)
    }
    pub fn flush(&self) {
        if let Ok(s) = self.state.lock() {
            drop(
                self.changed
                    .wait_while(s, |s| s.active || !s.queue.is_empty()),
            );
        }
    }
    pub fn submit(&'static self, f: impl FnOnce() + Send + 'static) -> Result<(), String> {
        self.enqueue(None, Box::new(f), false)
    }
    pub fn latest(
        &'static self,
        ticket: &Ticket,
        f: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.enqueue(Some(ticket.clone()), Box::new(f), false)
    }
    pub fn background(
        &'static self,
        ticket: &Ticket,
        f: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.enqueue(Some(ticket.clone()), Box::new(f), true)
    }
    fn enqueue(
        &'static self,
        ticket: Option<Ticket>,
        job: Job,
        background: bool,
    ) -> Result<(), String> {
        let mut s = self.state.lock().map_err(|_| "后台队列不可用")?;
        s.queue
            .retain(|(t, _, _)| t.as_ref().is_none_or(Ticket::valid));
        if !background && s.queue.len() >= 4 && s.queue.back().is_some_and(|entry| entry.2) {
            s.queue.pop_back();
        }
        if s.queue.len() >= 4 {
            return Err("后台队列已满，请稍后重试".into());
        }
        if !s.running {
            std::thread::Builder::new()
                .name(self.name.into())
                .spawn(move || self.run())
                .map_err(|e| e.to_string())?;
            s.running = true;
        }
        let i = if background {
            s.queue.len()
        } else {
            s.queue.iter().position(|e| e.2).unwrap_or(s.queue.len())
        };
        s.queue.insert(i, (ticket, job, background));
        self.changed.notify_all();
        Ok(())
    }
    fn run(&self) {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some((t, job, _)) = s.queue.pop_front() {
                s.active = true;
                drop(s);
                if t.as_ref().is_none_or(Ticket::valid) {
                    job();
                }
                s = self.state.lock().unwrap();
                s.active = false;
                self.changed.notify_all();
            } else {
                // 使用绝对截止时间等待，避免条件变量虚假唤醒无限重置空闲倒计时。
                let deadline = Instant::now() + self.idle_timeout;
                loop {
                    if !s.queue.is_empty() {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        // 在同一把锁下判断空闲并交还启动权，避免新任务进入已退出的队列。
                        s.running = false;
                        self.changed.notify_all();
                        return;
                    }
                    let (guard, _) = self.changed.wait_timeout(s, remaining).unwrap();
                    s = guard;
                }
            }
        }
    }
}
#[test]
fn busy_queue_keeps_last_language() {
    static TEST: Queue = Queue::with_timeout("LumiPin-Test", DEFAULT_IDLE_TIMEOUT);
    let (tx, rx) = std::sync::mpsc::channel();
    TEST.submit(move || {
        let _ = rx.recv();
    })
    .unwrap();
    let g = Generation::default();
    let result = Arc::new(AtomicU64::new(0));
    for i in 1..=12 {
        let value = result.clone();
        TEST.latest(&g.next(), move || {
            value.fetch_add(i, Ordering::Relaxed);
        })
        .unwrap();
    }
    tx.send(()).unwrap();
    TEST.flush();
    assert_eq!(result.load(Ordering::Relaxed), 12);
}

/// 只由界面所有者签发和撤销，后台持有轻量版本凭据。
#[derive(Default)]
pub struct Generation(Arc<AtomicU64>);
#[derive(Clone)]
pub struct Ticket(Arc<AtomicU64>, pub u64);
impl Ticket {
    pub fn valid(&self) -> bool {
        self.0.load(Ordering::Acquire) == self.1
    }
}
impl Generation {
    pub fn next(&self) -> Ticket {
        Ticket(self.0.clone(), self.0.fetch_add(1, Ordering::AcqRel) + 1)
    }
    pub fn cancel(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}
impl Drop for Generation {
    fn drop(&mut self) {
        self.cancel()
    }
}
#[test]
fn superseded_jobs_are_cancelled() {
    let version = Generation::default();
    let a = version.next();
    let b = version.next();
    assert!(!a.valid() && b.valid());
    drop(version);
    assert!(!b.valid());
}

#[test]
fn idle_worker_exits_and_restarts_cleanly() {
    static IDLE_TEST: Queue = Queue::with_timeout("LumiPin-IdleTest", Duration::from_millis(60));
    assert!(!IDLE_TEST.is_running());

    let done = Arc::new(AtomicU64::new(0));
    let done_first = done.clone();
    IDLE_TEST
        .submit(move || {
            done_first.fetch_add(1, Ordering::AcqRel);
        })
        .unwrap();
    IDLE_TEST.flush();
    assert_eq!(done.load(Ordering::Acquire), 1);

    let wait_start = Instant::now();
    while IDLE_TEST.is_running() && wait_start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !IDLE_TEST.is_running(),
        "工作线程在超过空闲超时后必须自动退出"
    );

    let done_second = done.clone();
    IDLE_TEST
        .submit(move || {
            done_second.fetch_add(1, Ordering::AcqRel);
        })
        .unwrap();
    IDLE_TEST.flush();
    assert_eq!(done.load(Ordering::Acquire), 2);
}
