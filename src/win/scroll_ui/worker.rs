use super::*;

/// 启动后台抓帧与拼接工作线程（复用 `RegionCapturer`，零 UI 阻塞）。
pub(super) fn spawn_capture_worker(
    host_hwnd_raw: isize,
    region_px: RectPx,
    ignore_right: u32,
    exclude_hwnds: [isize; 3],
    stitcher: Arc<Mutex<ScrollStitcher>>,
    ctrl: Arc<WorkerControl>,
    tx: mpsc::Sender<WorkerEvent>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut capturer = match RegionCapturer::new(region_px) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(WorkerEvent::CaptureError(e));
                wake_host(host_hwnd_raw);
                return;
            }
        };
        let mut last_fp: Option<u64> = None;
        let mut last_auto_pulse = Instant::now() - Duration::from_secs(1);

        while !ctrl.stop.load(Ordering::Relaxed) {
            if !ctrl.capturing.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(60));
                continue;
            }
            if ctrl.reset_fp.swap(false, Ordering::Relaxed) {
                last_fp = None;
            }

            let auto = ctrl.auto_scroll.load(Ordering::Relaxed);
            let speed = AutoSpeed::from_u8(ctrl.speed.load(Ordering::Relaxed));
            let sleep_ms = if auto {
                // 自动滚动时略快于脉冲周期做检测，避免漏过平滑滚动过渡帧。
                (speed.interval_ms() / 2).clamp(65, 120)
            } else {
                // 手动模式高频轻量指纹检测（70ms），告别手滚过快丢帧。
                70
            };

            match capturer.capture_if_changed(&mut last_fp, ignore_right) {
                Ok(Some(frame)) => {
                    let outcome = {
                        let Ok(mut st) = stitcher.lock() else {
                            break;
                        };
                        let res = st.push_frame(frame);
                        let fc = st.frame_count;
                        let undo = st.can_undo();
                        let th = st.total_height();
                        (res, fc, undo, th)
                    };
                    match outcome.0 {
                        StitchFrameOutcome::Appended { total_height, .. } => {
                            ctrl.no_change_streak.store(0, Ordering::Relaxed);
                            let _ = tx.send(WorkerEvent::Appended {
                                total_height,
                                frame_count: outcome.1,
                                can_undo: outcome.2,
                            });
                            wake_host(host_hwnd_raw);
                        }
                        StitchFrameOutcome::Prepended { total_height, .. } => {
                            ctrl.no_change_streak.store(0, Ordering::Relaxed);
                            let _ = tx.send(WorkerEvent::Prepended {
                                total_height,
                                frame_count: outcome.1,
                                can_undo: outcome.2,
                            });
                            wake_host(host_hwnd_raw);
                        }
                        StitchFrameOutcome::MovedInCanvas { total_height } => {
                            ctrl.no_change_streak.store(0, Ordering::Relaxed);
                            let _ = tx.send(WorkerEvent::MovedInCanvas { total_height });
                            wake_host(host_hwnd_raw);
                        }
                        StitchFrameOutcome::ScrolledTooFast => {
                            ctrl.auto_scroll.store(false, Ordering::Relaxed);
                            let _ = tx.send(WorkerEvent::ScrolledTooFast {
                                total_height: outcome.3,
                            });
                            wake_host(host_hwnd_raw);
                        }
                        StitchFrameOutcome::ReachedHeightLimit { total_height } => {
                            ctrl.auto_scroll.store(false, Ordering::Relaxed);
                            ctrl.capturing.store(false, Ordering::Relaxed);
                            let _ = tx.send(WorkerEvent::ReachedLimit { total_height });
                            wake_host(host_hwnd_raw);
                        }
                        StitchFrameOutcome::NoChange | StitchFrameOutcome::Initialized => {}
                    }
                }
                Ok(None) => {
                    if auto
                        && last_auto_pulse.elapsed() >= Duration::from_millis(speed.interval_ms())
                    {
                        let streak = ctrl.no_change_streak.fetch_add(1, Ordering::Relaxed) + 1;
                        if streak >= 5 {
                            ctrl.auto_scroll.store(false, Ordering::Relaxed);
                            let th = stitcher.lock().map_or(0, |st| st.total_height());
                            let _ = tx.send(WorkerEvent::AutoPausedNoChange { total_height: th });
                            wake_host(host_hwnd_raw);
                        }
                    }
                }
                Err(e) => {
                    ctrl.auto_scroll.store(false, Ordering::Relaxed);
                    let _ = tx.send(WorkerEvent::CaptureError(e));
                    wake_host(host_hwnd_raw);
                }
            }

            if ctrl.capturing.load(Ordering::Relaxed)
                && ctrl.auto_scroll.load(Ordering::Relaxed)
                && last_auto_pulse.elapsed() >= Duration::from_millis(speed.interval_ms())
            {
                let streak = ctrl.no_change_streak.load(Ordering::Relaxed);
                let compat = ctrl.compat_mode.load(Ordering::Relaxed);
                let scroll_up = ctrl.scroll_up.load(Ordering::Relaxed);
                let wheel_delta = adaptive_wheel_delta(region_px.height(), speed, scroll_up);
                unsafe {
                    send_smart_auto_scroll(region_px, &exclude_hwnds, wheel_delta, streak, compat);
                }
                last_auto_pulse = Instant::now();
            }

            thread::sleep(Duration::from_millis(sleep_ms));
        }
    })
}

pub(super) fn wake_host(host_hwnd_raw: isize) {
    unsafe {
        let _ = PostMessageW(
            HWND(host_hwnd_raw as *mut c_void),
            WM_APP_WAKE_LOOP,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// 根据选区高度、速度档位与滚动方向计算自适应滚轮增量（向下为负、向上为正）。
pub(super) fn adaptive_wheel_delta(region_h: i32, speed: AutoSpeed, scroll_up: bool) -> i16 {
    let mag = if region_h < 320 {
        match speed {
            AutoSpeed::Slow => 60,
            AutoSpeed::Medium => 80,
            AutoSpeed::Fast => 100,
        }
    } else if region_h > 950 {
        match speed {
            AutoSpeed::Slow => 120,
            AutoSpeed::Medium => 120,
            AutoSpeed::Fast => 180,
        }
    } else {
        120
    };
    if scroll_up {
        mag
    } else {
        -mag
    }
}

#[cfg(test)]
pub(super) fn wheel_params(pt: POINT) -> (WPARAM, LPARAM) {
    wheel_params_with_delta(pt, -120)
}

pub(super) fn wheel_params_with_delta(pt: POINT, delta: i16) -> (WPARAM, LPARAM) {
    let xy = pt.x as u16 as u32 | ((pt.y as u16 as u32) << 16);
    (WPARAM((delta as u16 as usize) << 16), LPARAM(xy as isize))
}

/// 避开自身控制条/侧边条/边框窗口，寻找选区下真正属于外部应用的目标窗口与安全点。
pub(super) unsafe fn find_external_scroll_target(
    region_px: RectPx,
    exclude_hwnds: &[isize],
) -> Option<(HWND, POINT)> {
    let my_pid = GetCurrentProcessId();
    let is_self_wnd = |h: HWND| -> bool {
        if h.is_invalid() {
            return true;
        }
        let root = GetAncestor(h, GA_ROOT);
        if exclude_hwnds
            .iter()
            .any(|&ex| ex != 0 && (ex == h.0 as isize || ex == root.0 as isize))
        {
            return true;
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(h, Some(&mut pid));
        pid == my_pid
    };

    let w = region_px.width();
    let h = region_px.height();
    let probe_points = [
        POINT {
            x: region_px.left + w / 2,
            y: region_px.top + h / 2,
        },
        POINT {
            x: region_px.left + w / 3,
            y: region_px.top + h / 2,
        },
        POINT {
            x: region_px.left + (w * 2) / 3,
            y: region_px.top + h / 2,
        },
        POINT {
            x: region_px.left + w / 2,
            y: region_px.top + (h * 2) / 3,
        },
        POINT {
            x: region_px.left + w / 2,
            y: region_px.top + h / 3,
        },
    ];

    for pt in probe_points {
        let target = WindowFromPoint(pt);
        if !is_self_wnd(target) {
            return Some((target, pt));
        }
    }

    // 所有探测点均被本进程浮窗覆盖时，枚举系统 Z 序找到选区中心下方第一个可见外部窗口。
    let center = probe_points[0];
    struct EnumCtx {
        pt: POINT,
        my_pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == ctx.my_pid {
            return BOOL(1);
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_ok()
            && ctx.pt.x >= rc.left
            && ctx.pt.x < rc.right
            && ctx.pt.y >= rc.top
            && ctx.pt.y < rc.bottom
        {
            ctx.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut ctx = EnumCtx {
        pt: center,
        my_pid,
        found: None,
    };
    let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut EnumCtx as isize));
    ctx.found.map(|h| (h, center))
}

pub(super) unsafe fn send_smart_auto_scroll(
    region_px: RectPx,
    exclude_hwnds: &[isize],
    wheel_delta: i16,
    no_change_streak: u8,
    compat_mode: bool,
) {
    if compat_mode {
        // 兼容模式：直接注入真实系统滚轮事件（要求用户将指针置于目标滚动区，不强行抢移动鼠标）。
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: wheel_delta as i32 as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    ..Default::default()
                },
            },
        };
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        return;
    }

    let Some((target, pt)) = find_external_scroll_target(region_px, exclude_hwnds) else {
        return;
    };
    let (w, l) = wheel_params_with_delta(pt, wheel_delta);
    let _ = PostMessageW(target, WM_MOUSEWHEEL, w, l);

    // 若连续 2 轮无响应，追加向顶层根窗口投递 WM_MOUSEWHEEL 与方向对应的 WM_VSCROLL 提升兼容性。
    if no_change_streak >= 2 {
        let root = GetAncestor(target, GA_ROOT);
        if !root.is_invalid() && root != target {
            let _ = PostMessageW(root, WM_MOUSEWHEEL, w, l);
        }
        let vscroll = if wheel_delta > 0 {
            SB_LINEUP.0 as usize
        } else {
            SB_LINEDOWN.0 as usize
        };
        let _ = PostMessageW(target, WM_VSCROLL, WPARAM(vscroll), LPARAM(0));
    }
}
