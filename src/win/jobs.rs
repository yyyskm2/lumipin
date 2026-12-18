//! 有界后台队列。按需启动，空闲阻塞等待，关闭或改选后跳过尚未开始的任务。
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
type Job = Box<dyn FnOnce() + Send + 'static>;
struct State {
    running: bool,
    active: bool,
    queue: VecDeque<(Option<Ticket>, Job)>,
}
pub struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}
pub static OCR: Queue = Queue::new();
pub static TRANSLATE: Queue = Queue::new();
pub static IO: Queue = Queue::new();
impl Queue {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                running: false,
                active: false,
                queue: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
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
        self.enqueue(None, Box::new(f))
    }
    pub fn latest(
        &'static self,
        ticket: &Ticket,
        f: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.enqueue(Some(ticket.clone()), Box::new(f))
    }
    fn enqueue(&'static self, ticket: Option<Ticket>, job: Job) -> Result<(), String> {
        let mut s = self.state.lock().map_err(|_| "后台队列不可用")?;
        s.queue
            .retain(|(t, _)| t.as_ref().is_none_or(Ticket::valid));
        if s.queue.len() >= 4 {
            return Err("后台队列已满，请稍后重试".into());
        }
        if !s.running {
            std::thread::Builder::new()
                .name("LumiPin".into())
                .spawn(move || self.run())
                .map_err(|e| e.to_string())?;
            s.running = true;
        }
        s.queue.push_back((ticket, job));
        self.changed.notify_all();
        Ok(())
    }
    fn run(&self) {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some((t, job)) = s.queue.pop_front() {
                s.active = true;
                drop(s);
                if t.as_ref().is_none_or(Ticket::valid) {
                    job();
                }
                s = self.state.lock().unwrap();
                s.active = false;
                self.changed.notify_all();
            } else {
                let (guard, timeout) = self
                    .changed
                    .wait_timeout(s, std::time::Duration::from_secs(15))
                    .unwrap();
                s = guard;
                // 在同一把锁下判断空闲并交还启动权，避免任务进入已退出的队列。
                if timeout.timed_out() && s.queue.is_empty() {
                    s.running = false;
                    return;
                }
            }
        }
    }
}
#[test]
fn busy_queue_keeps_last_language() {
    static TEST: Queue = Queue::new();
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
