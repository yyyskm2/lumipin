//! 轻量非模态控制条。窗口过程只提交操作，所有生命周期变更回到宿主外层。
use super::{Action, TRACK};
use crate::coords::{PointPx, RectPx};
use std::{cell::RefCell, collections::VecDeque};
use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
use windows::{
    core::{w, Result},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, RemoteDesktop::*},
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

use super::bar::{Canvas, Fonts, Layout, View, PREVIEW_HEIGHT, TRACK_MARGIN, TRACK_Y};
use crate::coords::RectDip;
use crate::win::{
    gpu::{rgba, SharedGpu, WindowRenderSurface},
    toolbar,
};
use std::time::{Duration, Instant};
#[derive(Default)]
struct State {
    view: View,
    layout: Layout,
    offset: i32,
    scale: f32,
    commands: VecDeque<Action>,
    seek: bool,
    mark: Option<bool>,
    pan: Option<(i32, i32)>,
}
thread_local! {static STATE:RefCell<State>=RefCell::new(State::default());}

pub(super) fn post(a: Action) {
    STATE.with(|cell| {
        let mut s = cell.borrow_mut();
        if matches!(a, Action::Seek(_)) && matches!(s.commands.back(), Some(Action::Seek(_))) {
            s.commands.pop_back();
        }
        if a == Action::Tick && s.commands.contains(&Action::Tick) {
            return;
        }
        s.commands.push_back(a)
    });
}
pub(super) fn pop() -> Option<Action> {
    STATE.with(|s| s.borrow_mut().commands.pop_front())
}

fn client(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    r
}
fn px(hwnd: HWND, n: i32) -> i32 {
    unsafe { (GetDpiForWindow(hwnd).max(96) as i32 * n + 48) / 96 }
}

fn point(lp: LPARAM) -> POINT {
    POINT {
        x: lp.0 as i16 as i32,
        y: (lp.0 >> 16) as i16 as i32,
    }
}
fn inside(r: RECT, p: POINT) -> bool {
    r.left <= p.x && r.right > p.x && r.top <= p.y && r.bottom > p.y
}

fn hit(p: POINT) -> Option<Action> {
    STATE.with(|s| {
        let s = s.borrow();
        let i = s
            .layout
            .hit(p.x as f32 / s.scale, (p.y - s.offset) as f32 / s.scale)?;
        s.layout.items[i].action
    })
}
fn track_pos(x: i32, width: i32, margin: i32) -> u32 {
    (((x - margin) as i64 * TRACK as i64) / (width - 2 * margin).max(1) as i64)
        .clamp(0, TRACK as i64) as u32
}
fn track_x(pos: u32, width: i32, margin: i32) -> i32 {
    margin
        + (((width - 2 * margin).max(1) as i64 * pos as i64 + TRACK as i64 / 2) / TRACK as i64)
            as i32
}
fn preview_bounds(
    proposed: RECT,
    edge: u32,
    video: (u32, u32),
    work: RectPx,
    min_width: i32,
    bar: i32,
) -> RectPx {
    let (w, h) = video;
    let max_w = ((work.height() - bar).max(1) as i64 * w as i64 / h.max(1) as i64)
        .min(work.width() as i64) as i32;
    let raw_width = if matches!(edge, WMSZ_TOP | WMSZ_BOTTOM) {
        let vh = (proposed.bottom - proposed.top - bar).max(1) as i64;
        (vh * w as i64 / h.max(1) as i64) as i32
    } else {
        proposed.right - proposed.left
    };
    let width = raw_width
        .clamp(min_width, max_w.max(min_width))
        .min(work.width());
    let height = ((width as i64 * h as i64 / w.max(1) as i64).max(1) + bar as i64)
        .min(work.height() as i64) as i32;
    let x = if matches!(edge, WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT | WMSZ_LEFT) {
        proposed.right - width
    } else if matches!(edge, WMSZ_TOP | WMSZ_BOTTOM) {
        proposed.left + (proposed.right - proposed.left - width) / 2
    } else {
        proposed.left
    };
    let y = if matches!(edge, WMSZ_TOPLEFT | WMSZ_TOPRIGHT | WMSZ_TOP) {
        proposed.bottom - height
    } else if matches!(edge, WMSZ_LEFT | WMSZ_RIGHT) {
        proposed.top + (proposed.bottom - proposed.top - height) / 2
    } else {
        proposed.top
    };
    RectPx::new(x, y, x + width, y + height).clamp_within(work)
}

struct Tip {
    hwnd: HWND,
    surface: WindowRenderSurface,
}
impl Tip {
    unsafe fn new(gpu: &SharedGpu, owner: HWND) -> Option<Self> {
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_TRANSPARENT
                | WS_EX_NOREDIRECTIONBITMAP,
            w!("STATIC"),
            None,
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner,
            None,
            GetModuleHandleW(None).ok()?,
            None,
        )
        .ok()?;
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() {
            if let Ok(surface) = gpu.create_surface(hwnd, 1, 1, 96.) {
                return Some(Self { hwnd, surface });
            }
        }
        let _ = DestroyWindow(hwnd);
        None
    }
    unsafe fn show(&mut self, gpu: &SharedGpu, owner: HWND, x: i32, top: i32, tip: &str) {
        let mut parent = RECT::default();
        if GetWindowRect(owner, &mut parent).is_err() {
            return;
        }
        let dpi = GetDpiForWindow(owner).max(96) as f32;
        let scale = dpi / 96.;
        let units = tip
            .chars()
            .map(|c| if c.is_ascii() { 6.7 } else { 11.5 })
            .sum::<f32>();
        let w = ((units + 23.).clamp(68., 430.) * scale).ceil() as i32;
        let h = (26. * scale).round() as i32;
        let x = parent.left + x;
        let work = crate::win::enumerate_virtual_desktop()
            .monitor_at(PointPx::new(x, parent.top + top))
            .map(|m| m.work_area_px);
        let Some(work) = work else { return };
        let y = if parent.top + top - h - px(owner, 6) >= work.top {
            parent.top + top - h - px(owner, 6)
        } else {
            parent.bottom + px(owner, 6)
        };
        let area = RectPx::new(x - w / 2, y, x - w / 2 + w, y + h).clamp_within(work);
        if self.surface.resize(w as u32, h as u32, dpi).is_err() {
            return;
        }
        let dc = &self.surface.dc;
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.)));
        toolbar::draw_dark_tooltip(
            dc,
            &gpu.dwrite_factory,
            RectDip::new(0., 0., w as f32 / scale, h as f32 / scale),
            tip,
        );
        if dc.EndDraw(None, None).is_ok() && self.surface.present(gpu).is_ok() {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                area.left,
                area.top,
                w,
                h,
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
        }
    }
}
impl Drop for Tip {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
// 仅绘制选区外侧 1 px 的窗口区域，内部保持透明，避免遮挡或扩大采集范围。
const OUTLINE_BLUE: COLORREF = COLORREF(0x00f69c51);
unsafe extern "system" fn outline_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            SetDCBrushColor(dc, OUTLINE_BLUE);
            FillRect(dc, &ps.rcPaint, HBRUSH(GetStockObject(DC_BRUSH).0));
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
pub(crate) fn interrupted() -> bool {
    STATE.with(|s| {
        s.borrow()
            .commands
            .iter()
            .any(|a| matches!(a, Action::Interrupted | Action::EndSnapshot))
    })
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
        }
        WM_SETCURSOR if lp.0 as u16 == HTCLIENT as u16 => {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = ScreenToClient(hwnd, &mut p);
            let id = if hit(p).is_some() {
                IDC_HAND
            } else if p.x < px(hwnd, 18) && STATE.with(|s| p.y >= s.borrow().offset) {
                IDC_SIZEALL
            } else {
                IDC_ARROW
            };
            if let Ok(c) = LoadCursorW(None, id) {
                SetCursor(c);
            }
            return LRESULT(1);
        }
        WM_TIMER => post(Action::Tick),
        WM_CLOSE => post(Action::Close),
        WM_DISPLAYCHANGE | WM_QUERYENDSESSION => {
            post(Action::Interrupted);
            return LRESULT(1);
        }
        WM_WTSSESSION_CHANGE if wp.0 as u32 == WTS_SESSION_LOCK => post(Action::Interrupted),
        WM_POWERBROADCAST if wp.0 as u32 == PBT_APMSUSPEND => {
            post(Action::Interrupted);
            return LRESULT(1);
        }
        WM_DPICHANGED => {
            if lp.0 != 0 {
                let r = *(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            post(Action::Resize)
        }
        WM_SIZE => post(Action::Resize),
        WM_MOUSEWHEEL => post(Action::Zoom(if (wp.0 >> 16) as i16 > 0 { 1 } else { -1 })),
        WM_KEYDOWN if lp.0 & (1 << 30) == 0 => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let video = STATE.with(|s| s.borrow().view.video.is_some());
            match wp.0 as u16 {
                27 => post(Action::Close),
                13 => post(Action::Primary),
                32 => post(if video { Action::Play } else { Action::Pause }),
                73 if video => post(Action::Mark(true, None)),
                79 if video => post(Action::Mark(false, None)),
                82 if video => post(Action::Reset),
                71 if video => post(Action::Gif(800)),
                67 if ctrl => post(Action::Copy),
                83 if ctrl => post(Action::Save),
                48 => post(Action::Zoom(0)),
                49 => post(Action::Zoom(2)),
                37 | 39 if video && GetKeyState(VK_SHIFT.0 as i32) < 0 => {
                    post(Action::Nudge(if wp.0 == 37 { -1 } else { 1 }))
                }
                37 => post(Action::Skip(-5)),
                39 => post(Action::Skip(5)),
                _ => {}
            }
        }
        WM_NCHITTEST if STATE.with(|s| s.borrow().view.video.is_some()) => {
            let mut p = point(lp);
            let _ = ScreenToClient(hwnd, &mut p);
            let r = client(hwnd);
            let edge = px(hwnd, 9);
            let left = p.x < edge;
            let right = p.x >= r.right - edge;
            let top = p.y < edge;
            let bottom = p.y >= r.bottom - edge;
            let hit = match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, _, _, _) => HTLEFT,
                (_, true, _, _) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ => HTCLIENT,
            };
            return LRESULT(hit as isize);
        }
        WM_SIZING => {
            post(Action::ManualResize);
            if let Some((w, h)) = STATE.with(|s| s.borrow().view.video) {
                let r = &mut *(lp.0 as *mut RECT);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info)
                    .as_bool()
                {
                    let a = info.rcWork;
                    let b = preview_bounds(
                        *r,
                        wp.0 as u32,
                        (w, h),
                        RectPx::new(a.left, a.top, a.right, a.bottom),
                        px(hwnd, 390),
                        px(hwnd, PREVIEW_HEIGHT),
                    );
                    *r = RECT {
                        left: b.left,
                        top: b.top,
                        right: b.right,
                        bottom: b.bottom,
                    };
                }
            }
            return LRESULT(1);
        }
        WM_RBUTTONUP => post(Action::More),
        WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP => {
            let p = point(lp);
            let v = STATE.with(|s| s.borrow().view.clone());
            let r = client(hwnd);
            if msg == WM_MOUSEMOVE && v.compact && v.small && hit(p) != Some(Action::Stop) {
                post(Action::Expand);
            }
            let pan = STATE.with(|s| s.borrow().pan);
            if let Some((x, y)) = pan {
                post(Action::Pan(x - p.x, y - p.y));
                if msg == WM_LBUTTONUP {
                    let _ = ReleaseCapture();
                } else {
                    STATE.with(|s| s.borrow_mut().pan = Some((p.x, p.y)));
                }
                return LRESULT(0);
            }
            if msg == WM_LBUTTONDOWN
                && v.video.is_some()
                && p.y < r.bottom - px(hwnd, PREVIEW_HEIGHT)
                && GetKeyState(VK_MENU.0 as i32) < 0
            {
                STATE.with(|s| s.borrow_mut().pan = Some((p.x, p.y)));
                SetCapture(hwnd);
                return LRESULT(0);
            }
            let seek = STATE.with(|s| s.borrow().seek);
            if seek
                || (msg == WM_LBUTTONDOWN
                    && v.video.is_some()
                    && (p.y - r.bottom + px(hwnd, PREVIEW_HEIGHT - TRACK_Y)).abs() < px(hwnd, 10))
            {
                if !seek {
                    let mark = v.marks.and_then(|(a, b)| {
                        let left = (p.x - track_x(a, r.right, px(hwnd, TRACK_MARGIN))).abs();
                        let right = (p.x - track_x(b, r.right, px(hwnd, TRACK_MARGIN))).abs();
                        (left.min(right) <= px(hwnd, 9)).then_some(if left == right {
                            p.x <= track_x(a, r.right, px(hwnd, TRACK_MARGIN))
                        } else {
                            left < right
                        })
                    });
                    STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        s.seek = true;
                        s.mark = mark;
                    });
                    SetCapture(hwnd);
                }
                let at = track_pos(p.x, r.right, px(hwnd, TRACK_MARGIN));
                match STATE.with(|s| s.borrow().mark) {
                    Some(left) => post(Action::Mark(left, Some(at))),
                    None => post(Action::Seek(at)),
                }
                if msg == WM_LBUTTONUP {
                    let _ = ReleaseCapture();
                    STATE.with(|s| s.borrow_mut().seek = false);
                }
            } else if msg == WM_LBUTTONDOWN {
                if let Some(a) = hit(p) {
                    post(a)
                } else {
                    let _ = SendMessageW(
                        hwnd,
                        WM_NCLBUTTONDOWN,
                        WPARAM(HTCAPTION as usize),
                        LPARAM(0),
                    );
                }
            }
        }
        WM_CAPTURECHANGED => STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.seek = false;
            s.pan = None
        }),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

pub(super) struct Window {
    surface: WindowRenderSurface,
    fonts: Fonts,
    gpu: SharedGpu,
    anchor: Option<(RectPx, RectPx, f32, bool)>,
    last_width: i32,
    last_hot: Option<usize>,
    hover_since: Instant,
    tooltip: Option<Tip>,
    tip_open: bool,
    offset: i32,
    pub hwnd: HWND,
    pub child: HWND,
    frame: HWND,
    pub excluded: bool,
    pub scale: std::cell::Cell<f32>,
    clipped: std::cell::Cell<bool>,
}
impl Window {
    pub unsafe fn new(gpu: &SharedGpu) -> Result<Self> {
        let fonts = Fonts::new(gpu)?;
        STATE.with(|s| *s.borrow_mut() = State::default());
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("LumiPin_RecordPanel");
        RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("LumiPin 录屏"),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            None,
            None,
            instance,
            None,
        )?;
        let surface = match gpu.create_surface(hwnd, 1, 1, 96.) {
            Ok(s) => s,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(windows::core::Error::new(E_FAIL, e));
            }
        };
        let excluded = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok();
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        crate::win::gpu::apply_lumina_acrylic_style(hwnd, false);
        SetTimer(hwnd, 1, 75, None);
        Ok(Self {
            surface,
            fonts,
            gpu: gpu.clone(),
            anchor: None,
            last_width: 0,
            last_hot: None,
            hover_since: Instant::now(),
            tooltip: None,
            tip_open: false,
            offset: 0,
            hwnd,
            excluded,
            scale: std::cell::Cell::new(0.),
            clipped: std::cell::Cell::new(false),
            child: HWND::default(),
            frame: HWND::default(),
        })
    }

    pub unsafe fn view(&mut self, view: View) {
        let preview = view.video.is_some();
        let dpi = GetDpiForWindow(self.hwnd).max(96) as f32;
        let mut scale = dpi / 96.;
        let mut r = client(self.hwnd);
        let mut focus = false;
        // 内容宽度只随阶段变化。编码器探测完成、计时推进均不移动按钮。
        let same = STATE.with(|s| s.borrow().view == view);
        if !preview && (!same || self.anchor.is_some() || self.surface.dpi != dpi) {
            let natural = Layout::new(&view, 0.).width();
            let anchor = self.anchor.take();
            if let Some((_, _, s, _)) = anchor {
                scale = s
            }
            let width = (natural * scale).round() as i32;
            let height = (toolbar::HEIGHT * scale).round() as i32;
            if anchor.is_some() || self.last_width != width || r.bottom != height {
                let mut old = RECT::default();
                let _ = GetWindowRect(self.hwnd, &mut old);
                let (x, y, work) = if let Some((region, work, _, f)) = anchor {
                    focus = f;
                    let gap = (8. * scale).round() as i32;
                    let y = if region.bottom + height + gap <= work.bottom {
                        region.bottom + gap
                    } else if region.top - height - gap >= work.top {
                        region.top - height - gap
                    } else {
                        work.top + gap
                    };
                    (region.left + (region.width() - width) / 2, y, work)
                } else {
                    let p = PointPx::new((old.left + old.right) / 2, (old.top + old.bottom) / 2);
                    let desktop = crate::win::enumerate_virtual_desktop();
                    let Some(mon) = desktop.monitor_at(p).or_else(|| desktop.monitors.first())
                    else {
                        return;
                    };
                    (p.x - width / 2, old.top, mon.work_area_px)
                };
                let area = RectPx::new(x, y, x + width, y + height).clamp_within(work);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    area.left,
                    area.top,
                    width,
                    height,
                    SWP_NOACTIVATE,
                );
                self.last_width = width;
                r = client(self.hwnd);
            }
        }
        let dpi = GetDpiForWindow(self.hwnd).max(96) as f32;
        let scale = dpi / 96.;
        let width = r.right.max(1) as u32;
        let height = if preview {
            px(self.hwnd, PREVIEW_HEIGHT)
        } else {
            r.bottom
        }
        .max(1);
        let offset = (r.bottom - height).max(0);
        let size_changed = self.surface.width_px != width
            || self.surface.height_px != height as u32
            || self.surface.dpi != dpi
            || self.offset != offset;
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = ScreenToClient(self.hwnd, &mut p);
        let w = width as f32 / scale;
        let h = height as f32 / scale;
        let mut layout = None;
        if size_changed || !same {
            layout = Some(Layout::new(&view, w))
        }
        let hot = if self.clipped.get() || GetCapture() == self.hwnd {
            None
        } else {
            STATE.with(|s| {
                let s = s.borrow();
                layout
                    .as_ref()
                    .unwrap_or(&s.layout)
                    .hit(p.x as f32 / scale, (p.y - offset) as f32 / scale)
            })
        };
        let changed = hot != self.last_hot
            || size_changed
            || STATE.with(|s| {
                std::mem::discriminant(&s.borrow().view.mode) != std::mem::discriminant(&view.mode)
            });
        let tip_changed = hot.zip(layout.as_ref()).is_some_and(|(i, l)| {
            STATE.with(|s| {
                s.borrow()
                    .layout
                    .items
                    .get(i)
                    .is_none_or(|prev| prev.tip != l.items[i].tip)
            })
        });
        if changed || tip_changed {
            self.hide_tip();
        }
        if let Some(i) = hot {
            if !self.tip_open
                && self.hover_since.elapsed() >= Duration::from_millis(300)
                && IsWindowVisible(self.hwnd).as_bool()
            {
                let item =
                    STATE.with(|s| layout.as_ref().unwrap_or(&s.borrow().layout).items[i].clone());
                if !item.tip.is_empty() {
                    if self.tooltip.is_none() {
                        self.tooltip = Tip::new(&self.gpu, self.hwnd)
                    }
                    if let Some(t) = &mut self.tooltip {
                        t.show(
                            &self.gpu,
                            self.hwnd,
                            ((item.rc.left + item.rc.right) * 0.5 * scale) as i32,
                            offset,
                            &item.tip,
                        );
                    }
                }
                self.tip_open = true;
            }
        }
        if same && !changed {
            return;
        }
        if size_changed && self.surface.resize(width, height as u32, dpi).is_err() {
            return;
        }
        if self.offset != offset {
            let _ = self.surface.dcomp_visual.SetOffsetY2(offset as f32);
            let _ = self.gpu.dcomp_device.Commit();
            self.offset = offset;
        }
        self.last_hot = hot;
        let dc = &self.surface.dc;
        dc.BeginDraw();
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            if let Some(layout) = layout {
                s.layout = layout
            }
            s.scale = scale;
            s.offset = offset;
            s.view = view;
            Canvas {
                gpu: &self.gpu,
                dc,
                fonts: &self.fonts,
            }
            .draw(&s.view, &s.layout, w, h, hot);
        });
        if dc.EndDraw(None, None).is_ok() {
            let _ = self.surface.present(&self.gpu);
        }
        if focus {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetForegroundWindow(self.hwnd);
        } else if !preview
            && !self.excluded
            && STATE.with(|s| matches!(s.borrow().view.mode, super::bar::Mode::Finishing))
        {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }
    pub unsafe fn hide_tip(&mut self) {
        if self.tip_open {
            if let Some(t) = &self.tooltip {
                let _ = ShowWindow(t.hwnd, SW_HIDE);
            }
        }
        self.tip_open = false;
        self.hover_since = Instant::now();
    }
    pub unsafe fn pick(
        &mut self,
        action: Action,
        options: &[(&str, u32)],
        selected: u32,
    ) -> Option<u32> {
        let left = STATE.with(|s| {
            let state = s.borrow();
            state
                .layout
                .items
                .iter()
                .find(|item| item.action == Some(action))
                .map(|item| (item.rc.left * state.scale).round() as i32)
        })?;
        self.hide_tip();
        let mut rect = RECT::default();
        GetWindowRect(self.hwnd, &mut rect).ok()?;
        let menu = CreatePopupMenu().ok()?;
        for (i, (label, value)) in options.iter().enumerate() {
            let flags = if *value == selected {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, i + 1, &windows::core::HSTRING::from(*label));
        }
        let command = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            rect.left + left,
            rect.bottom + px(self.hwnd, 4),
            self.hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);
        options.get(command.checked_sub(1)?).map(|item| item.1)
    }
    pub unsafe fn outline(&mut self, r: RectPx) {
        if !self.frame.0.is_null() {
            return;
        }
        let (w, h) = (r.width() + 2, r.height() + 2);
        let class = w!("LumiPin_RecordingOutline");
        RegisterClassW(&WNDCLASSW {
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            lpfnWndProc: Some(outline_proc),
            lpszClassName: class,
            ..Default::default()
        });
        if let Ok(frame) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            class,
            None,
            WS_POPUP,
            r.left - 1,
            r.top - 1,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).unwrap_or_default(),
            None,
        ) {
            self.frame = frame;
            if SetWindowDisplayAffinity(frame, WDA_EXCLUDEFROMCAPTURE).is_err() {
                return;
            }
            let border = CreateRectRgn(0, 0, w, h);
            let hole = CreateRectRgn(1, 1, w - 1, h - 1);
            let ok = CombineRgn(border, border, hole, RGN_DIFF) != RGN_ERROR;
            let _ = DeleteObject(hole);
            if ok && SetWindowRgn(frame, border, true) != 0 {
                let _ = ShowWindow(frame, SW_SHOWNOACTIVATE);
            } else {
                let _ = DeleteObject(border);
            }
        }
    }
    pub unsafe fn hide_frame(&mut self) {
        if !self.frame.0.is_null() {
            let _ = DestroyWindow(self.frame);
            self.frame = HWND::default();
        }
    }
    pub fn position(&mut self, region: RectPx, work: RectPx, scale: f32, focus: bool) {
        self.anchor = Some((region, work, scale, focus));
    }
    pub unsafe fn video(&mut self) -> Result<()> {
        self.hide_frame();
        let _ = SetWindowDisplayAffinity(self.hwnd, WDA_NONE);
        self.child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            None,
            WS_CHILD | WS_VISIBLE | WS_DISABLED | WINDOW_STYLE(4),
            0,
            0,
            1,
            1,
            self.hwnd,
            None,
            GetModuleHandleW(None)?,
            None,
        )?;
        Ok(())
    }

    /// 播放时只裁去底部控制条，不改变视频目标矩形，也不让画面随进出窗口跳动。
    pub unsafe fn hide_controls(&self, hide: bool) {
        if self.clipped.get() == hide {
            return;
        }
        let r = client(self.hwnd);
        let mask = if hide {
            CreateRectRgn(
                0,
                0,
                r.right,
                (r.bottom - px(self.hwnd, PREVIEW_HEIGHT)).max(1),
            )
        } else {
            HRGN::default()
        };
        if SetWindowRgn(self.hwnd, mask, true) != 0 {
            self.clipped.set(hide)
        } else if hide {
            let _ = DeleteObject(mask);
        }
    }
    pub unsafe fn resize_child(&self) -> (i32, i32) {
        self.hide_controls(false);
        let r = client(self.hwnd);
        let w = r.right.max(1);
        let h = (r.bottom - px(self.hwnd, PREVIEW_HEIGHT)).max(1);
        let _ = SetWindowPos(self.child, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        (w, h)
    }

    pub unsafe fn ensure_visible(&self, dimensions: (u32, u32), initial: RectPx) {
        let mut rect = RECT::default();
        if GetWindowRect(self.hwnd, &mut rect).is_ok() {
            let r = RectPx::new(rect.left, rect.top, rect.right, rect.bottom);
            if !crate::win::enumerate_virtual_desktop()
                .monitors
                .iter()
                .any(|m| m.work_area_px.intersect(r) == r)
            {
                self.zoom(dimensions, 0, initial);
            }
        }
    }
    pub unsafe fn zoom(&self, dimensions: (u32, u32), kind: i8, initial: RectPx) {
        let (w, h) = (dimensions.0.max(1) as f32, dimensions.1.max(1) as f32);
        let mut old = RECT::default();
        let _ = GetWindowRect(self.hwnd, &mut old);
        let mut mouse = POINT::default();
        let _ = GetCursorPos(&mut mouse);
        let desktop = crate::win::enumerate_virtual_desktop();
        let center = if kind == 3 {
            PointPx::new(
                (initial.left + initial.right) / 2,
                (initial.top + initial.bottom) / 2,
            )
        } else {
            PointPx::new((old.left + old.right) / 2, (old.top + old.bottom) / 2)
        };
        let wa = desktop
            .monitor_at(center)
            .map_or(initial, |m| m.work_area_px);
        let bh = px(self.hwnd, PREVIEW_HEIGHT);
        let fit = super::fit(w, h, wa, bh);
        let previous = if self.scale.get() > 0. {
            self.scale.get()
        } else {
            ((old.right - old.left).max(1) as f32 / w)
                .min((old.bottom - old.top - bh).max(1) as f32 / h)
        };
        let factor = match kind {
            0 | 3 => fit,
            2 => 1.,
            _ => (previous * if kind > 0 { 1.12 } else { 1. / 1.12 }).clamp(fit.min(0.2), 2.),
        };
        self.scale.set(factor);
        post(Action::Resize);
        let (width, height) = (
            ((w * factor) as i32)
                .max(px(self.hwnd, 400))
                .min(wa.width()),
            (((h * factor) as i32).max(1) + bh).min(wa.height()),
        );
        let (x, y) = if kind.abs() == 1 {
            (
                mouse.x
                    - ((mouse.x - old.left) as i64 * width as i64
                        / (old.right - old.left).max(1) as i64) as i32,
                mouse.y
                    - ((mouse.y - old.top) as i64 * height as i64
                        / (old.bottom - old.top).max(1) as i64) as i32,
            )
        } else {
            (
                wa.left + (wa.width() - width) / 2,
                wa.top + (wa.height() - height) / 2,
            )
        };
        let r = RectPx::new(x, y, x + width, y + height).clamp_within(wa);
        let _ = SetWindowPos(
            self.hwnd,
            if kind == 3 {
                HWND_NOTOPMOST
            } else {
                HWND::default()
            },
            r.left,
            r.top,
            width,
            height,
            SWP_SHOWWINDOW
                | if kind == 3 {
                    SET_WINDOW_POS_FLAGS(0)
                } else {
                    SWP_NOZORDER
                },
        );
    }
    pub unsafe fn hover(&self) -> bool {
        let mut r = RECT::default();
        let mut p = POINT::default();
        let _ = GetWindowRect(self.hwnd, &mut r);
        let _ = GetCursorPos(&mut p);
        inside(r, p)
    }
}
pub(super) unsafe fn choose_pending(hwnd: HWND, files: &[std::path::PathBuf]) -> Result<usize> {
    use windows::core::HSTRING;
    let menu = CreatePopupMenu()?;
    let _ = AppendMenuW(menu, MF_STRING, 1, w!("打开暂存目录"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    for (i, path) in files.iter().enumerate() {
        let Ok(sub) = CreatePopupMenu() else { break };
        let _ = AppendMenuW(sub, MF_STRING, 2 + 2 * i, w!("恢复预览"));
        let _ = AppendMenuW(sub, MF_STRING, 3 + 2 * i, w!("永久删除…"));
        let label = if let Ok(meta) = std::fs::metadata(path) {
            let mins = meta
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map_or(0, |d| d.as_secs() / 60);
            let age = match mins {
                0 => "刚刚".into(),
                1..60 => format!("{mins} 分钟前"),
                60..1440 => format!("{} 小时前", mins / 60),
                _ => format!("{} 天前", mins / 1440),
            };
            format!(
                "#{}  {age}  ·  {:.2} MiB",
                i + 1,
                meta.len() as f64 / 1048576.
            )
        } else {
            format!("#{}  文件不可用", i + 1)
        };
        if AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(label)).is_err() {
            let _ = DestroyMenu(sub);
        }
    }
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    let id = TrackPopupMenuEx(
        menu,
        (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    )
    .0 as usize;
    let _ = ShowWindow(hwnd, SW_HIDE);
    let _ = DestroyMenu(menu);
    Ok(id)
}
pub(super) unsafe fn more(hwnd: HWND) -> Result<()> {
    let menu = CreatePopupMenu()?;
    let actions = [
        ("设为选段起点\tI", Action::Mark(true, None)),
        ("设为选段终点\tO", Action::Mark(false, None)),
        ("清除选段\tR", Action::Reset),
        ("导出 GIF · 800 px / 12 fps\tG", Action::Gif(800)),
        ("导出 GIF · 1080 px / 15 fps", Action::Gif(1080)),
        ("导出 GIF · 原尺寸 / 15 fps", Action::Gif(16384)),
        ("适应屏幕\t0", Action::Zoom(0)),
        ("原大查看\t1", Action::Zoom(2)),
        ("切换置顶", Action::Top),
        ("准备拖拽文件", Action::PrepareDrag),
        ("打开保存目录", Action::Folder),
    ];
    for (i, (s, _)) in actions.iter().enumerate() {
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            i + 1,
            windows::core::PCWSTR(crate::win::to_wide_null(s).as_ptr()),
        );
    }
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let id = TrackPopupMenuEx(
        menu,
        (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    )
    .0 as usize;
    let _ = DestroyMenu(menu);
    if let Some((_, a)) = actions.get(id.wrapping_sub(1)) {
        post(*a)
    }
    Ok(())
}

pub(super) unsafe fn drag(hwnd: HWND, path: &std::path::Path) -> Result<()> {
    use windows::{
        core::HSTRING,
        Win32::{
            System::{Com::IDataObject, Ole::*},
            UI::Shell::*,
        },
    };
    OleInitialize(None)?;
    let result = (|| {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
        SHDoDragDrop(hwnd, &data, None, DROPEFFECT_COPY)?;
        Ok(())
    })();
    OleUninitialize();
    result
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            self.tooltip.take();
            self.hide_frame();
            let _ = WTSUnRegisterSessionNotification(self.hwnd);
            let _ = KillTimer(self.hwnd, 1);
            let _ = DestroyWindow(self.hwnd);
            STATE.with(|s| *s.borrow_mut() = State::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::bar::Mode;
    use super::*;

    #[test]
    fn seek_track_respects_inset_and_endpoints() {
        for scale in [1.0_f32, 1.25, 1.5, 2.] {
            let width = (400. * scale) as i32;
            let margin = (TRACK_MARGIN as f32 * scale).round() as i32;
            assert_eq!(track_pos(0, width, margin), 0);
            assert_eq!(track_pos(width, width, margin), TRACK);
            for mark in [0, 112_000, 300_000, 500_000, 875_000, TRACK] {
                let x = track_x(mark, width, margin);
                assert!(track_pos(x, width, margin).abs_diff(mark) <= 2000);
            }
        }
        assert!(track_pos(502, 3840, 13) > track_pos(501, 3840, 13));
    }
    #[test]
    fn portrait_resize_never_loses_controls() {
        let work = RectPx::new(-1920, 0, 0, 1020);
        for edge in [
            WMSZ_TOPLEFT,
            WMSZ_TOPRIGHT,
            WMSZ_BOTTOMLEFT,
            WMSZ_BOTTOMRIGHT,
            WMSZ_LEFT,
            WMSZ_RIGHT,
            WMSZ_TOP,
            WMSZ_BOTTOM,
        ] {
            for video in [(360, 1080), (120, 960), (64, 800), (3840, 2160)] {
                let r = preview_bounds(
                    RECT {
                        left: -600,
                        top: 300,
                        right: -180,
                        bottom: 700,
                    },
                    edge,
                    video,
                    work,
                    488,
                    73,
                );
                assert_eq!(r.intersect(work), r);
                assert!(r.width() >= 488 && r.height() > 73);
            }
        }
    }

    #[test]
    #[ignore = "需要本机窗口与 D3D11，短暂显示合成的控制条，不启动录屏"]
    fn native_bar_interaction() {
        let _com =
            crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)
                .unwrap();
        crate::win::enable_per_monitor_dpi_v2();
        let gpu = SharedGpu::new().unwrap();
        let mon = crate::win::enumerate_virtual_desktop()
            .monitors
            .into_iter()
            .find(|m| m.is_primary)
            .unwrap();
        unsafe {
            let mut window = Window::new(&gpu).unwrap();
            let r = mon.work_area_px;
            window.outline(RectPx::new(
                r.left + 40,
                r.top + 45,
                r.left + 360,
                r.top + 225,
            ));
            assert!(IsWindowVisible(window.frame).as_bool());
            let _ = UpdateWindow(window.frame);
            let dc = GetDC(window.frame);
            let color = GetPixel(dc, 0, 40);
            ReleaseDC(window.frame, dc);
            assert_eq!(color, OUTLINE_BLUE);
            let region = CreateRectRgn(0, 0, 0, 0);
            let _ = GetWindowRgn(window.frame, region);
            assert!(!PtInRegion(region, 1, 1).as_bool());
            let _ = DeleteObject(region);
            window.hide_frame();
            window.position(mon.bounds_px, mon.work_area_px, mon.scale_factor(), true);
            let setup = View {
                title: "1920 × 1080".into(),
                mode: Mode::Setup {
                    fps: 60,
                    hevc: Some(false),
                    cursor: true,
                    sound: false,
                },
                ..Default::default()
            };
            window.view(setup);
            let hwnd = window.hwnd;
            assert!(IsWindowVisible(hwnd).as_bool());
            let at = |action| {
                STATE.with(|s| {
                    let s = s.borrow();
                    let item = s
                        .layout
                        .items
                        .iter()
                        .find(|i| i.action == Some(action))
                        .unwrap();
                    let x = ((item.rc.left + item.rc.right) * 0.5 * s.scale) as i32;
                    let y = ((item.rc.top + item.rc.bottom) * 0.5 * s.scale) as i32 + s.offset;
                    assert!(x < client(hwnd).right && y < client(hwnd).bottom);
                    LPARAM((x | (y << 16)) as isize)
                })
            };
            let trigger = |a| {
                while pop().is_some() {}
                let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(1), at(a));
                assert_eq!(pop(), Some(a));
            };
            trigger(Action::Start);
            trigger(Action::ToggleAudio);
            trigger(Action::ToggleCursor);
            trigger(Action::ToggleSnapshotVisibility);
            let live = View {
                mode: Mode::Live {
                    paused: false,
                    audio: Some(true),
                    disconnected: false,
                },
                title: "00:00:01".into(),
                compact: true,
                ..Default::default()
            };
            window.view(live.clone());
            trigger(Action::Snapshot);
            trigger(Action::ToggleSnapshotVisibility);
            trigger(Action::Pause);
            trigger(Action::Stop);
            window.view(View {
                small: true,
                ..live
            });
            while pop().is_some() {}
            let _ = SendMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), at(Action::Stop));
            assert_eq!(pop(), None);
            trigger(Action::Stop);
            let left = crate::win::enumerate_virtual_desktop().bounds_px.left;
            window.zoom((640, 360), 3, RectPx::new(left - 1920, 0, left, 1020));
            let mut actual = RECT::default();
            GetWindowRect(hwnd, &mut actual).unwrap();
            assert!(actual.right > left, "模拟拔屏后预览仍在屏幕外");
            window.zoom((640, 360), 3, mon.work_area_px);
            window.video().unwrap();
            let (_, h) = window.resize_child();
            window.view(View {
                title: "00:01 / 00:03".into(),
                video: Some((640, 360)),
                mode: Mode::Preview {
                    playing: Some(false),
                    volume: Some(100),
                    speed: 1.,
                    saved: true,
                    exporting: false,
                },
                ..Default::default()
            });
            assert_eq!(window.offset, h);
            assert_eq!(window.surface.height_px, px(hwnd, PREVIEW_HEIGHT) as u32);
            for a in [
                Action::Play,
                Action::Volume,
                Action::Speed,
                Action::Drag,
                Action::Copy,
                Action::Save,
                Action::Close,
                Action::More,
            ] {
                trigger(a)
            }
        }
    }
}
