//! 轻量非模态控制条。窗口过程只提交操作，所有生命周期变更回到宿主外层。
use super::Action;
use crate::coords::{PointPx, RectPx};
use std::{cell::RefCell, collections::VecDeque};
use windows::{
    core::{w, Result},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, RemoteDesktop::*},
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

#[derive(Clone, Default, PartialEq)]
pub(super) struct View {
    pub title: String,
    pub buttons: Vec<(Action, String)>,
    pub video: Option<(u32, u32)>,
    pub progress: u16,
    pub marks: Option<(u16, u16)>,
    pub compact: bool,
    pub small: bool,
}
#[derive(Default)]
struct State {
    view: View,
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
fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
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

fn buttons(hwnd: HWND, v: &View) -> Vec<(RECT, Action)> {
    let r = client(hwnd);
    let count = v.buttons.len().max(1) as i32;
    let left = if v.small { px(hwnd, 105) } else { px(hwnd, 7) };
    let width = (r.right - left - px(hwnd, 7)).max(1);
    v.buttons
        .iter()
        .enumerate()
        .map(|(i, (a, _))| {
            let i = i as i32;
            (
                rect(
                    left + width * i / count + px(hwnd, 2),
                    r.bottom - px(hwnd, 38),
                    left + width * (i + 1) / count - px(hwnd, 2),
                    r.bottom - px(hwnd, 6),
                ),
                *a,
            )
        })
        .collect()
}

unsafe fn fill(dc: HDC, r: RECT, color: u32, radius: i32) {
    let b = CreateSolidBrush(COLORREF(color));
    if radius > 0 {
        let old = SelectObject(dc, b);
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(dc, pen);
        SelectObject(dc, old);
    } else {
        FillRect(dc, &r, b);
    }
    let _ = DeleteObject(b);
}

unsafe fn label(dc: HDC, mut r: RECT, s: &str, color: u32, center: bool) {
    if s.is_empty() {
        return;
    }
    SetTextColor(dc, COLORREF(color));
    let flags = DT_SINGLELINE
        | DT_VCENTER
        | DT_NOPREFIX
        | DT_END_ELLIPSIS
        | if center { DT_CENTER } else { DT_LEFT };
    DrawTextW(dc, &mut s.encode_utf16().collect::<Vec<_>>(), &mut r, flags);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let paint = BeginPaint(hwnd, &mut ps);
    let v = STATE.with(|s| s.borrow().view.clone());
    let r = client(hwnd);
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = ScreenToClient(hwnd, &mut pt);
    // 仅为控制区域创建短位图，视频由 Media Engine 绘制。
    let offset = if v.video.is_some() {
        (r.bottom - px(hwnd, 82)).max(0)
    } else {
        0
    };
    let dc = CreateCompatibleDC(paint);
    let bitmap = CreateCompatibleBitmap(paint, r.right.max(1), (r.bottom - offset).max(1));
    let old = SelectObject(dc, bitmap);
    let _ = SetViewportOrgEx(dc, 0, -offset, None);
    fill(dc, r, 0x00fffaf7, 0);
    let font = CreateFontW(
        -px(hwnd, 13),
        0,
        0,
        0,
        500,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        w!("Microsoft YaHei UI"),
    );
    let prev = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT);
    let title_rect = if v.small {
        rect(px(hwnd, 12), 0, px(hwnd, 105), r.bottom)
    } else {
        rect(
            px(hwnd, 14),
            offset + if v.video.is_some() { px(hwnd, 9) } else { 0 },
            r.right - px(hwnd, 8),
            r.bottom - px(hwnd, 40),
        )
    };
    let red = v.title.starts_with('●');
    label(
        dc,
        title_rect,
        &v.title,
        if red { 0x003838d9 } else { 0x00503620 },
        false,
    );
    if v.video.is_some() {
        let line = rect(0, offset + px(hwnd, 2), r.right, offset + px(hwnd, 7));
        fill(dc, line, 0x00e9e1d8, 0);
        fill(
            dc,
            rect(0, line.top, r.right * v.progress as i32 / 1000, line.bottom),
            0x00dd7223,
            0,
        );
    }
    if let Some((a, b)) = v.marks {
        let l = r.right * a as i32 / 1000;
        let h = r.right * b as i32 / 1000;
        fill(
            dc,
            rect(l, offset + px(hwnd, 8), h, offset + px(hwnd, 11)),
            0x00b58c11,
            0,
        );
        for x in [l, h] {
            fill(
                dc,
                rect(
                    x - px(hwnd, 4),
                    offset,
                    x + px(hwnd, 4),
                    offset + px(hwnd, 13),
                ),
                0x00996600,
                px(hwnd, 4),
            );
        }
    }
    for (i, (area, a)) in buttons(hwnd, &v).into_iter().enumerate() {
        let hot = inside(area, pt);
        let (bg, fg) = match a {
            Action::Start | Action::Stop => (if hot { 0x002626c2 } else { 0x003c40e3 }, 0xffffff),
            Action::Copy | Action::Play => (if hot { 0x00bb4e0c } else { 0x00df6415 }, 0xffffff),
            Action::Close => (if hot { 0x00e6e6ff } else { 0x00f5f0ec }, 0x003530a6),
            _ => (if hot { 0x00ffe7ce } else { 0x00faeee3 }, 0x0056351e),
        };
        fill(dc, area, bg, px(hwnd, 12));
        label(dc, area, &v.buttons[i].1, fg, true);
    }
    let _ = BitBlt(
        paint,
        0,
        offset,
        r.right,
        r.bottom - offset,
        dc,
        0,
        offset,
        SRCCOPY,
    );
    SelectObject(dc, prev);
    let _ = DeleteObject(font);
    SelectObject(dc, old);
    let _ = DeleteObject(bitmap);
    let _ = DeleteDC(dc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => paint(hwnd),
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
        WM_DPICHANGED | WM_SIZE => post(Action::Resize),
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
            if p.x < edge || p.x >= r.right - edge {
                let left = p.x < edge;
                if p.y < edge {
                    return LRESULT(if left { HTTOPLEFT } else { HTTOPRIGHT } as isize);
                }
                if p.y >= r.bottom - edge {
                    return LRESULT(if left { HTBOTTOMLEFT } else { HTBOTTOMRIGHT } as isize);
                }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_SIZING => {
            post(Action::ManualResize);
            if let Some((w, h)) = STATE.with(|s| s.borrow().view.video) {
                let r = &mut *(lp.0 as *mut RECT);
                let width = (r.right - r.left).clamp(px(hwnd, 390), px(hwnd, 3840));
                let height = (width as i64 * h as i64 / w.max(1) as i64) as i32 + px(hwnd, 82);
                if matches!(wp.0 as u32, WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
                    r.left = r.right - width
                } else {
                    r.right = r.left + width
                }
                if matches!(wp.0 as u32, WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
                    r.top = r.bottom - height
                } else {
                    r.bottom = r.top + height
                }
            }
            return LRESULT(1);
        }
        WM_RBUTTONUP => post(Action::More),
        WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP => {
            let p = point(lp);
            let v = STATE.with(|s| s.borrow().view.clone());
            let r = client(hwnd);
            if msg == WM_MOUSEMOVE && v.compact && v.small {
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
                && p.y < r.bottom - px(hwnd, 82)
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
                    && (p.y - r.bottom + px(hwnd, 78)).abs() < px(hwnd, 10))
            {
                if !seek {
                    let mark = v.marks.and_then(|(a, b)| {
                        let left = (p.x - r.right * a as i32 / 1000).abs();
                        let right = (p.x - r.right * b as i32 / 1000).abs();
                        (left.min(right) <= px(hwnd, 9)).then_some(left < right)
                    });
                    STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        s.seek = true;
                        s.mark = mark;
                    });
                    SetCapture(hwnd);
                }
                let at = (p.x * 1000 / r.right.max(1)).clamp(0, 1000) as u16;
                match STATE.with(|s| s.borrow().mark) {
                    Some(left) => post(Action::Mark(left, Some(at))),
                    None => post(Action::Seek(at)),
                }
                if msg == WM_LBUTTONUP {
                    let _ = ReleaseCapture();
                    STATE.with(|s| s.borrow_mut().seek = false);
                }
            } else if msg == WM_LBUTTONDOWN {
                if let Some((_, a)) = buttons(hwnd, &v).into_iter().find(|(rc, _)| inside(*rc, p)) {
                    post(a)
                } else {
                    let _ = SendMessageW(
                        hwnd,
                        WM_NCLBUTTONDOWN,
                        WPARAM(HTCAPTION as usize),
                        LPARAM(0),
                    );
                }
            } else if msg == WM_MOUSEMOVE {
                let _ = InvalidateRect(hwnd, None, false);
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
    pub hwnd: HWND,
    pub child: HWND,
    frame: HWND,
    pub excluded: bool,
    pub scale: std::cell::Cell<f32>,
    clipped: std::cell::Cell<bool>,
}
impl Window {
    pub unsafe fn new() -> Result<Self> {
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
        let excluded = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok();
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        crate::win::gpu::apply_lumina_acrylic_style(hwnd, true);
        SetTimer(hwnd, 1, 75, None);
        Ok(Self {
            hwnd,
            excluded,
            scale: std::cell::Cell::new(0.),
            clipped: std::cell::Cell::new(false),
            child: HWND::default(),
            frame: HWND::default(),
        })
    }

    pub unsafe fn view(&self, view: View) {
        let changed = STATE.with(|s| {
            let mut s = s.borrow_mut();
            if s.view == view {
                return false;
            }
            s.view = view;
            true
        });
        if changed {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }
    pub unsafe fn outline(&mut self, r: RectPx) {
        if !self.frame.0.is_null() {
            return;
        }
        let (w, h) = (r.width() + 2, r.height() + 2);
        if let Ok(frame) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            w!("STATIC"),
            None,
            WS_POPUP | WINDOW_STYLE(0x00000005),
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
    pub unsafe fn position(
        &self,
        region: RectPx,
        work: RectPx,
        scale: f32,
        small: bool,
        focus: bool,
    ) {
        let w = (((if small { 194. } else { 532. }) * scale) as i32).min(work.width());
        let h = ((if small { 44. } else { 78. }) * scale) as i32;
        let x = region.left + (region.width() - w) / 2;
        let y = if region.bottom + h + 10 <= work.bottom {
            region.bottom + 8
        } else if region.top - h - 10 >= work.top {
            region.top - h - 8
        } else {
            work.top + 8
        };
        let r = RectPx::new(x, y, x + w, y + h).clamp_within(work);
        let _ = SetWindowPos(
            self.hwnd,
            HWND_TOPMOST,
            r.left,
            r.top,
            w,
            h,
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );
        if focus {
            let _ = SetForegroundWindow(self.hwnd);
        }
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
            CreateRectRgn(0, 0, r.right, (r.bottom - px(self.hwnd, 82)).max(1))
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
        let h = (r.bottom - px(self.hwnd, 82)).max(1);
        let _ = SetWindowPos(self.child, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        (w, h)
    }

    pub unsafe fn zoom(&self, dimensions: (u32, u32), kind: i8, initial: RectPx) {
        let (w, h) = (dimensions.0.max(1) as f32, dimensions.1.max(1) as f32);
        let mut old = RECT::default();
        let _ = GetWindowRect(self.hwnd, &mut old);
        let mut mouse = POINT::default();
        let _ = GetCursorPos(&mut mouse);
        let desktop = crate::win::enumerate_virtual_desktop();
        let wa = if kind == 3 {
            initial
        } else {
            desktop
                .monitor_at(PointPx::new(
                    (old.left + old.right) / 2,
                    (old.top + old.bottom) / 2,
                ))
                .map_or(initial, |m| m.work_area_px)
        };
        let bh = px(self.hwnd, 82);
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
            self.hide_frame();
            let _ = WTSUnRegisterSessionNotification(self.hwnd);
            let _ = KillTimer(self.hwnd, 1);
            let _ = DestroyWindow(self.hwnd);
            STATE.with(|s| *s.borrow_mut() = State::default());
        }
    }
}
