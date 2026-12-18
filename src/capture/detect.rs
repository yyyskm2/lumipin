//! DWM 顶层窗口 + 子窗口收集、绕过遮罩窗的异步 UIA 控件树缓存，以及冻结画面视觉边缘自动选框检测。

use crate::capture::DesktopSnapshot;
use crate::coords::{PointPx, RectPx};
use crate::win::WM_APP_UIA_HIT;
use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, UIA_BoundingRectanglePropertyId,
    UIA_IsOffscreenPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextW, IsIconic,
    IsWindowVisible, PostMessageW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

/// 可见顶层窗口的物理像素扩展边界（Z-Order 由前到后），附带截屏前同步采集到的可见子窗口矩形。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRect {
    pub hwnd_raw: isize,
    pub rect_px: RectPx,
    pub title: String,
    pub child_rects: Vec<RectPx>,
}

/// 按 Z-Order 从前到后查找命中点 `p` 的最顶层窗口引用。
pub fn hit_test_window_entry(windows: &[WindowRect], p: PointPx) -> Option<&WindowRect> {
    windows.iter().find(|w| w.rect_px.contains(p))
}

/// 按 Z-Order 从前到后查找命中点 `p` 的最顶层窗口边界。
pub fn hit_test_window_rect(windows: &[WindowRect], p: PointPx) -> Option<RectPx> {
    hit_test_window_entry(windows, p).map(|w| w.rect_px)
}

/// 对探测到的父子控件边界链做去重、相近套娃合并、有效过滤与按面积升序排列（最细控件在前，大容器在后）。
pub fn normalize_candidate_hierarchy(rects: Vec<RectPx>, desktop_bounds: RectPx) -> Vec<RectPx> {
    let mut cleaned: Vec<RectPx> = rects
        .into_iter()
        .map(|r| r.intersect(desktop_bounds))
        .filter(|r| r.width() >= 10 && r.height() >= 10)
        .collect();
    cleaned.sort_by_key(|r| (r.width() as i64) * (r.height() as i64));
    cleaned.dedup();
    // 剔除四边误差都在 4px 以内的重叠套娃壳子，让 Tab/滚轮每次切换都有明显层级跃迁。
    let mut distinct: Vec<RectPx> = Vec::with_capacity(cleaned.len());
    for r in cleaned {
        let near_dup = distinct.last().is_some_and(|prev| {
            (r.left - prev.left).abs() <= 4
                && (r.top - prev.top).abs() <= 4
                && (r.right - prev.right).abs() <= 4
                && (r.bottom - prev.bottom).abs() <= 4
        });
        if !near_dup {
            distinct.push(r);
        }
    }
    distinct
}

/// 枚举单个可见顶层窗口的可见子窗口（在全屏遮罩窗创建前极速执行，0 跨进程 COM 开销）。
fn collect_child_window_rects(parent: HWND, parent_rect: RectPx) -> Vec<RectPx> {
    struct ChildCtx {
        parent_rect: RectPx,
        out: Vec<RectPx>,
    }
    unsafe extern "system" fn child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut ChildCtx);
        if ctx.out.len() >= 180 {
            return BOOL(0);
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_ok() {
            let r = RectPx::new(rc.left, rc.top, rc.right, rc.bottom).intersect(ctx.parent_rect);
            if r.width() >= 12 && r.height() >= 12 && r != ctx.parent_rect {
                ctx.out.push(r);
            }
        }
        BOOL(1)
    }
    let mut ctx = ChildCtx {
        parent_rect,
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumChildWindows(
            parent,
            Some(child_proc),
            LPARAM(&mut ctx as *mut ChildCtx as isize),
        );
    }
    ctx.out
}

/// 枚举当前桌面全部可见顶层窗口的 DWM 真实扩展边界与 Win32 可见子控件（剔除不可见、最小化、Cloaked 幽灵 UWP 窗与排除句柄）。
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
        // 排除全屏鼠标穿透透明覆盖层，防止其占据 Z-Order 顶部遮挡真实应用窗口。
        if (ex_style & WS_EX_LAYERED.0) != 0 && (ex_style & WS_EX_TRANSPARENT.0) != 0 {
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
        let child_rects = collect_child_window_rects(hwnd, rect_px);

        ctx.out.push(WindowRect {
            hwnd_raw: raw,
            rect_px,
            title,
            child_rects,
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

/// 基于冻结桌面图像的极速局部视觉边界矩形检测（<0.3ms，纯 Rust 零分配）：
/// 补齐浏览器图片、Canvas、自定义绘制卡片等无 UIA 节点的细粒度自动吸附。
pub fn detect_visual_box_at(
    snapshot: &DesktopSnapshot,
    pt: PointPx,
    bound: RectPx,
) -> Option<RectPx> {
    let b = bound.intersect(snapshot.desktop.bounds_px);
    if !b.contains(pt) || b.width() < 40 || b.height() < 40 {
        return None;
    }
    let ox = snapshot.desktop.bounds_px.left;
    let oy = snapshot.desktop.bounds_px.top;
    let img_w = snapshot.image.width as i32;
    let img_h = snapshot.image.height as i32;
    let stride = snapshot.image.width as usize;
    let pix = &snapshot.image.pixels;

    let sample = |vx: i32, vy: i32| -> (i32, i32, i32) {
        let x = (vx - ox).clamp(0, img_w - 1) as usize;
        let y = (vy - oy).clamp(0, img_h - 1) as usize;
        let idx = (y * stride + x) * 4;
        (pix[idx + 2] as i32, pix[idx + 1] as i32, pix[idx] as i32)
    };
    let diff = |a: (i32, i32, i32), c: (i32, i32, i32)| -> i32 {
        (a.0 - c.0).abs() + (a.1 - c.1).abs() + (a.2 - c.2).abs()
    };

    const EDGE_THR: i32 = 30;
    const MIN_OFFSET: i32 = 6;
    let max_scan_x = (b.width() * 3 / 4).min(900);
    let max_scan_y = (b.height() * 3 / 4).min(700);

    // 沿左右上下十字射线找第一条明显的色差跳变边界（并结合锚点色确认非文字噪点）
    let mut left_x = None;
    let mut x = pt.x - MIN_OFFSET;
    let min_x = (pt.x - max_scan_x).max(b.left + 1);
    while x > min_x {
        if diff(sample(x, pt.y), sample(x - 1, pt.y)) >= EDGE_THR {
            left_x = Some(x);
            break;
        }
        x -= 1;
    }

    let mut right_x = None;
    let mut x = pt.x + MIN_OFFSET;
    let max_x = (pt.x + max_scan_x).min(b.right - 2);
    while x < max_x {
        if diff(sample(x, pt.y), sample(x + 1, pt.y)) >= EDGE_THR {
            right_x = Some(x + 1);
            break;
        }
        x += 1;
    }

    let mut top_y = None;
    let mut y = pt.y - MIN_OFFSET;
    let min_y = (pt.y - max_scan_y).max(b.top + 1);
    while y > min_y {
        if diff(sample(pt.x, y), sample(pt.x, y - 1)) >= EDGE_THR {
            top_y = Some(y);
            break;
        }
        y -= 1;
    }

    let mut bottom_y = None;
    let mut y = pt.y + MIN_OFFSET;
    let max_y = (pt.y + max_scan_y).min(b.bottom - 2);
    while y < max_y {
        if diff(sample(pt.x, y), sample(pt.x, y + 1)) >= EDGE_THR {
            bottom_y = Some(y + 1);
            break;
        }
        y += 1;
    }

    let (l, r, t, bot) = (left_x?, right_x?, top_y?, bottom_y?);
    let cand = RectPx::new(l, t, r, bot);
    if cand.width() < 24 || cand.height() < 24 {
        return None;
    }
    let cand_area = (cand.width() as i64) * (cand.height() as i64);
    let bound_area = (b.width() as i64) * (b.height() as i64);
    if cand_area * 100 >= bound_area * 90 {
        return None;
    }

    // 校验 4 条边是否具有真实连续的矩形轮廓（均匀采样 10 点，防止文字/杂图误触发）
    let samples = 10_i32;
    let mut h_top_hits = 0;
    let mut h_bot_hits = 0;
    for i in 1..=samples {
        let sx = l + (cand.width() * i) / (samples + 1);
        if diff(sample(sx, t), sample(sx, t - 1)) >= EDGE_THR - 4 {
            h_top_hits += 1;
        }
        if diff(sample(sx, bot - 1), sample(sx, bot)) >= EDGE_THR - 4 {
            h_bot_hits += 1;
        }
    }
    let mut v_left_hits = 0;
    let mut v_right_hits = 0;
    for i in 1..=samples {
        let sy = t + (cand.height() * i) / (samples + 1);
        if diff(sample(l, sy), sample(l - 1, sy)) >= EDGE_THR - 4 {
            v_left_hits += 1;
        }
        if diff(sample(r - 1, sy), sample(r, sy)) >= EDGE_THR - 4 {
            v_right_hits += 1;
        }
    }
    let good_sides = [h_top_hits, h_bot_hits, v_left_hits, v_right_hits]
        .iter()
        .filter(|&&h| h >= 5)
        .count();
    let total_hits = h_top_hits + h_bot_hits + v_left_hits + v_right_hits;
    if good_sides >= 3 && total_hits >= 22 {
        Some(cand)
    } else {
        None
    }
}

/// 异步 UIA 目标窗口控件树缓存结果。
#[derive(Debug, Clone)]
pub struct UiaWindowTreeResult {
    pub hwnd_raw: isize,
    pub rects: Vec<RectPx>,
}

/// 截屏会话期间按需运行的后台 UI Automation 光标导向深层钻取器。
/// 核心优势：
/// 1. 直接基于真实窗口句柄调用 `ElementFromHandleBuildCache(HWND)`，彻底绕开全屏遮罩窗拦截；
/// 2. 沿「包含当前光标 `pt` 的分支」剪枝直钻最深 24 层（攻克 Chrome/Electron/VS Code/微信等超深 UIA 树）；
/// 3. 顺手缓存沿途每一层的全部可见兄弟控件，鼠标滑过按钮栏 0ms 本地命中、120Hz 丝滑跟手！
pub struct UiaProbeWorker {
    tx: Option<mpsc::Sender<(isize, RectPx, PointPx)>>,
    ready_trees: Arc<Mutex<Vec<UiaWindowTreeResult>>>,
    cancelled: Arc<AtomicBool>,
}

impl UiaProbeWorker {
    pub fn spawn(notify_hwnd: isize, desktop_bounds: RectPx) -> Self {
        let (tx, rx) = mpsc::channel::<(isize, RectPx, PointPx)>();
        let ready_trees = Arc::new(Mutex::new(Vec::new()));
        let ready_bg = Arc::clone(&ready_trees);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancelled);

        let _ = thread::spawn(move || unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            {
                let automation: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let walker = automation.as_ref().and_then(|a| a.ControlViewWalker().ok());
                let cache_req = automation.as_ref().and_then(|a| {
                    let req = a.CreateCacheRequest().ok()?;
                    let _ = req.AddProperty(UIA_BoundingRectanglePropertyId);
                    let _ = req.AddProperty(UIA_IsOffscreenPropertyId);
                    Some(req)
                });
                let mut shallow_done: HashSet<isize> = HashSet::new();

                while let Ok(mut item) = rx.recv() {
                    if cancel_bg.load(Ordering::Acquire) {
                        break;
                    }
                    // 合并抖动，始终优先响应最新光标位置
                    while let Ok(newer) = rx.try_recv() {
                        item = newer;
                    }
                    let (target_hwnd, win_bound, cursor_pt) = item;
                    if target_hwnd == 0 {
                        continue;
                    }
                    let mut collected = Vec::new();
                    if let (Some(ref uia), Some(ref w), Some(ref creq)) =
                        (&automation, &walker, &cache_req)
                    {
                        if let Ok(root) =
                            uia.ElementFromHandleBuildCache(HWND(target_hwnd as *mut c_void), creq)
                        {
                            let clip_bound = win_bound.intersect(desktop_bounds);
                            // 阶段 1：沿包含光标的分支深层剪枝直钻（直抵 24 层最细按钮/卡片，同时收集沿途所有兄弟控件）
                            drill_uia_at_point(
                                &root,
                                w,
                                creq,
                                cursor_pt,
                                clip_bound,
                                &cancel_bg,
                                &mut collected,
                            );
                            // 阶段 2：首次进入该窗口时顺手做一轮轻量 3 层浅层广度预热，让面板切换零等待
                            if shallow_done.insert(target_hwnd) && !cancel_bg.load(Ordering::Acquire) {
                                collect_uia_subtree_bfs(
                                    &root,
                                    w,
                                    creq,
                                    clip_bound,
                                    &cancel_bg,
                                    &mut collected,
                                );
                            }
                        }
                    }
                    if cancel_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if !collected.is_empty() {
                        if let Ok(mut guard) = ready_bg.lock() {
                            guard.push(UiaWindowTreeResult {
                                hwnd_raw: target_hwnd,
                                rects: collected,
                            });
                        }
                        if notify_hwnd != 0 && !cancel_bg.load(Ordering::Acquire) {
                            let _ = PostMessageW(
                                HWND(notify_hwnd as *mut c_void),
                                WM_APP_UIA_HIT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            }
            if com_ok {
                CoUninitialize();
            }
        });

        Self {
            tx: Some(tx),
            ready_trees,
            cancelled,
        }
    }

    /// 请求后台绕过遮罩窗沿光标位置钻取目标窗口的细粒度 UIA 控件树。
    pub fn request_drill_at(&self, hwnd_raw: isize, window_bounds: RectPx, pt: PointPx) {
        if hwnd_raw != 0 {
            if let Some(ref tx) = self.tx {
                let _ = tx.send((hwnd_raw, window_bounds, pt));
            }
        }
    }

    /// 取出后台已抓取完成的窗口 UIA 控件树列表。
    pub fn drain_ready_trees(&self) -> Vec<UiaWindowTreeResult> {
        self.ready_trees
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

/// 沿包含 `cursor_pt` 的分支逐层深挖（最深 24 层），同时把沿途每一层的可见兄弟元素顺手入库缓存，
/// 彻底解决 Chrome/Edge/Electron/VS Code 超深 DOM 控件树广度遍历钻不到底的问题。
unsafe fn drill_uia_at_point(
    root: &IUIAutomationElement,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    creq: &windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
    cursor_pt: PointPx,
    clip_bound: RectPx,
    cancelled: &AtomicBool,
    out: &mut Vec<RectPx>,
) {
    const MAX_DRILL_DEPTH: u8 = 24;
    let deadline = Instant::now() + Duration::from_millis(120);
    let mut cur = root.clone();

    for _depth in 0..MAX_DRILL_DEPTH {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            break;
        }
        let Ok(mut child) = walker.GetFirstChildElementBuildCache(&cur, creq) else {
            break;
        };
        let mut best_next: Option<(IUIAutomationElement, i64)> = None;
        let mut sibs = 0usize;
        loop {
            if cancelled.load(Ordering::Acquire) || sibs >= 160 || Instant::now() >= deadline {
                break;
            }
            sibs += 1;
            let offscreen = child
                .CachedIsOffscreen()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            if !offscreen {
                if let Ok(r) = child.CachedBoundingRectangle() {
                    let rect = RectPx::new(r.left, r.top, r.right, r.bottom).intersect(clip_bound);
                    if rect.width() >= 10 && rect.height() >= 10 {
                        if rect != clip_bound {
                            out.push(rect);
                        }
                        if rect.contains(cursor_pt) {
                            let area = (rect.width() as i64) * (rect.height() as i64);
                            if best_next.as_ref().is_none_or(|(_, a)| area < *a) {
                                best_next = Some((child.clone(), area));
                            }
                        }
                    }
                }
            }
            match walker.GetNextSiblingElementBuildCache(&child, creq) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
        match best_next {
            Some((next_elem, _)) => cur = next_elem,
            None => break,
        }
    }
}

/// 轻量 3 层广度预热抓取目标窗口主框架/侧栏/工具条可见控件（最多 200 节点，预算 100ms）。
unsafe fn collect_uia_subtree_bfs(
    root: &IUIAutomationElement,
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    creq: &windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
    clip_bound: RectPx,
    cancelled: &AtomicBool,
    out: &mut Vec<RectPx>,
) {
    const MAX_NODES: usize = 200;
    const MAX_DEPTH: u8 = 4;
    let deadline = Instant::now() + Duration::from_millis(100);

    let mut queue: VecDeque<(IUIAutomationElement, u8)> = VecDeque::with_capacity(64);
    queue.push_back((root.clone(), 0));
    let mut visited = 0usize;

    while let Some((elem, depth)) = queue.pop_front() {
        if cancelled.load(Ordering::Acquire)
            || visited >= MAX_NODES
            || Instant::now() >= deadline
        {
            break;
        }
        visited += 1;

        let is_offscreen = elem.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
        if is_offscreen && depth > 0 {
            continue;
        }
        if let Ok(r) = elem.CachedBoundingRectangle() {
            let rect = RectPx::new(r.left, r.top, r.right, r.bottom).intersect(clip_bound);
            if rect.width() >= 10 && rect.height() >= 10 && rect != clip_bound {
                out.push(rect);
            }
        }

        if depth >= MAX_DEPTH {
            continue;
        }
        let Ok(mut child) = walker.GetFirstChildElementBuildCache(&elem, creq) else {
            continue;
        };
        let mut sib_count = 0usize;
        loop {
            if cancelled.load(Ordering::Acquire)
                || visited + queue.len() >= MAX_NODES
                || sib_count >= 64
                || Instant::now() >= deadline
            {
                break;
            }
            sib_count += 1;
            queue.push_back((child.clone(), depth + 1));
            match walker.GetNextSiblingElementBuildCache(&child, creq) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
}

impl Drop for UiaProbeWorker {
    fn drop(&mut self) {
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
                child_rects: Vec::new(),
            },
            WindowRect {
                hwnd_raw: 2,
                rect_px: RectPx::new(0, 0, 500, 500),
                title: "Bottom".to_string(),
                child_rects: Vec::new(),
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
    fn test_detect_visual_box_finds_embedded_card_without_uia() {
        use crate::capture::DesktopSnapshot;
        use crate::coords::{MonitorInfo, VirtualDesktop};
        use crate::win::clipboard::BgraImage;

        let mut img = BgraImage::new_solid(320, 240, 245, 247, 250, 255);
        for y in 40..140 {
            for x in 60..220 {
                let idx = ((y * 320 + x) * 4) as usize;
                img.pixels[idx] = 48;
                img.pixels[idx + 1] = 35;
                img.pixels[idx + 2] = 28;
                img.pixels[idx + 3] = 255;
            }
        }
        let mon = MonitorInfo {
            bounds_px: RectPx::new(0, 0, 320, 240),
            work_area_px: RectPx::new(0, 0, 320, 240),
            dpi: 96,
            is_primary: true,
        };
        let snap = DesktopSnapshot {
            desktop: VirtualDesktop::from_monitors(vec![mon]),
            image: img,
            hdr_detected: false,
        };
        let found = detect_visual_box_at(&snap, PointPx::new(120, 90), RectPx::new(0, 0, 320, 240))
            .expect("应检测到内部清晰视觉卡片框");
        assert!((found.left - 60).abs() <= 2 && (found.right - 220).abs() <= 2);
        assert!((found.top - 40).abs() <= 2 && (found.bottom - 140).abs() <= 2);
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
