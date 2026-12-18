//! DWM 顶层窗口 Z-Order 边界收集与后台 UI Automation 细粒度子控件探测。

use crate::coords::{PointPx, RectPx};
use crate::win::WM_APP_UIA_HIT;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextW, IsIconic, IsWindowVisible,
    PostMessageW, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

/// 可见顶层窗口的物理像素扩展边界（Z-Order 由前到后）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRect {
    pub hwnd_raw: isize,
    pub rect_px: RectPx,
    pub title: String,
}

/// 按 Z-Order 从前到后查找命中点 `p` 的最顶层窗口边界。
pub fn hit_test_window_rect(windows: &[WindowRect], p: PointPx) -> Option<RectPx> {
    windows.iter().find(|w| w.rect_px.contains(p)).map(|w| w.rect_px)
}

/// 对探测到的父子控件边界链做去重、有效过滤与按面积升序排列（最细子控件在前，大容器在后）。
pub fn normalize_candidate_hierarchy(rects: Vec<RectPx>, desktop_bounds: RectPx) -> Vec<RectPx> {
    let mut cleaned: Vec<RectPx> = rects
        .into_iter()
        .map(|r| r.intersect(desktop_bounds))
        .filter(|r| r.width() >= 8 && r.height() >= 8)
        .collect();
    cleaned.sort_by_key(|r| (r.width() as i64) * (r.height() as i64));
    cleaned.dedup();
    cleaned
}

/// 枚举当前桌面全部可见顶层窗口的 DWM 真实扩展边界（剔除不可见、最小化、Cloaked 幽灵 UWP 窗与排除句柄）。
pub fn collect_visible_window_rects(exclude_hwnds: &[isize]) -> Vec<WindowRect> {
    struct EnumCtx<'a> {
        exclude: &'a [isize],
        out: Vec<WindowRect>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx<'_>);
        let raw = hwnd.0 as isize;
        if ctx.exclude.contains(&raw) {
            return BOOL(1);
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        // 过滤 UWP 挂起/虚拟桌面隐藏的 Cloaked 幽灵窗口。
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        let mut rc = RECT::default();
        let has_dwm = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !has_dwm && GetWindowRect(hwnd, &mut rc).is_err() {
            return BOOL(1);
        }

        let rect_px = RectPx::new(rc.left, rc.top, rc.right, rc.bottom);
        if rect_px.width() < 16 || rect_px.height() < 16 {
            return BOOL(1);
        }

        let mut title_buf = [0u16; 128];
        let len = GetWindowTextW(hwnd, &mut title_buf) as usize;
        let title = String::from_utf16_lossy(&title_buf[..len]);

        ctx.out.push(WindowRect {
            hwnd_raw: raw,
            rect_px,
            title,
        });
        BOOL(1)
    }

    let mut ctx = EnumCtx {
        exclude: exclude_hwnds,
        out: Vec::with_capacity(64),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx<'_> as isize));
    }
    ctx.out
}

/// 异步 UIA 控件探测返回结果。
#[derive(Debug, Clone)]
pub struct UiaProbeResult {
    pub version: u64,
    pub rects: Vec<RectPx>,
}

/// 截屏会话期间按需运行的轻量后台 UI Automation 子控件探测线程（会话结束即通知后台退出，绝不阻塞 UI 线程）。
pub struct UiaProbeWorker {
    tx: Option<mpsc::Sender<(u64, PointPx)>>,
    latest: Arc<Mutex<Option<UiaProbeResult>>>,
    cancelled: Arc<AtomicBool>,
}

impl UiaProbeWorker {
    pub fn spawn(notify_hwnd: isize, desktop_bounds: RectPx) -> Self {
        let (tx, rx) = mpsc::channel::<(u64, PointPx)>();
        let latest = Arc::new(Mutex::new(None));
        let latest_bg = Arc::clone(&latest);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancelled);

        let _ = thread::spawn(move || unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            // 显式内层作用域确保全部 COM 接口在 CoUninitialize() 前析构，杜绝 COM Release UB。
            {
                let automation: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let walker = automation.as_ref().and_then(|a| a.RawViewWalker().ok());

                while let Ok(mut item) = rx.recv() {
                    if cancel_bg.load(Ordering::Acquire) {
                        break;
                    }
                    while let Ok(newer) = rx.try_recv() {
                        item = newer;
                    }
                    let (ver, pt) = item;
                    let mut found = Vec::new();
                    if let Some(ref uia) = automation {
                        if let Ok(mut elem) = uia.ElementFromPoint(POINT { x: pt.x, y: pt.y }) {
                            for _ in 0..4 {
                                if cancel_bg.load(Ordering::Acquire) {
                                    break;
                                }
                                if let Ok(r) = elem.CurrentBoundingRectangle() {
                                    found.push(RectPx::new(r.left, r.top, r.right, r.bottom));
                                }
                                let Some(ref w) = walker else {
                                    break;
                                };
                                match w.GetParentElement(&elem) {
                                    Ok(parent) => elem = parent,
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                    if cancel_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let normalized = normalize_candidate_hierarchy(found, desktop_bounds);
                    if let Ok(mut guard) = latest_bg.lock() {
                        *guard = Some(UiaProbeResult {
                            version: ver,
                            rects: normalized,
                        });
                    }
                    if notify_hwnd != 0 && !cancel_bg.load(Ordering::Acquire) {
                        let _ = PostMessageW(
                            HWND(notify_hwnd as *mut c_void),
                            WM_APP_UIA_HIT,
                            WPARAM(ver as usize),
                            LPARAM(0),
                        );
                    }
                }
            }
            if com_ok {
                CoUninitialize();
            }
        });

        Self {
            tx: Some(tx),
            latest,
            cancelled,
        }
    }

    pub fn request_probe(&self, version: u64, pt: PointPx) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send((version, pt));
        }
    }

    pub fn take_latest(&self) -> Option<UiaProbeResult> {
        self.latest.lock().ok().and_then(|mut g| g.take())
    }
}

impl Drop for UiaProbeWorker {
    fn drop(&mut self) {
        // 先置取消标志再关闭通道，后台线程完成当前 COM 调用后自然退出，绝不在 UI 线程同步阻塞 join。
        self.cancelled.store(true, Ordering::Release);
        self.tx.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_window_z_order_hit_test() {
        let wins = vec![
            WindowRect {
                hwnd_raw: 1,
                rect_px: RectPx::new(100, 100, 300, 300),
                title: "Top".to_string(),
            },
            WindowRect {
                hwnd_raw: 2,
                rect_px: RectPx::new(0, 0, 500, 500),
                title: "Bottom".to_string(),
            },
        ];
        assert_eq!(
            hit_test_window_rect(&wins, PointPx::new(150, 150)),
            Some(RectPx::new(100, 100, 300, 300))
        );
        assert_eq!(
            hit_test_window_rect(&wins, PointPx::new(50, 50)),
            Some(RectPx::new(0, 0, 500, 500))
        );
    }

    #[test]
    fn test_normalize_candidate_hierarchy_dedups_and_orders_small_to_large() {
        let desk = RectPx::new(0, 0, 1920, 1080);
        let raw = vec![
            RectPx::new(0, 0, 1000, 800),
            RectPx::new(10, 10, 120, 40),
            RectPx::new(10, 10, 120, 40),
            RectPx::new(0, 0, 2, 2),
            RectPx::new(0, 0, 500, 400),
        ];
        let chain = normalize_candidate_hierarchy(raw, desk);
        assert_eq!(
            chain,
            vec![
                RectPx::new(10, 10, 120, 40),
                RectPx::new(0, 0, 500, 400),
                RectPx::new(0, 0, 1000, 800),
            ]
        );
    }
}
