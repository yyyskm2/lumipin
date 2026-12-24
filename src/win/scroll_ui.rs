//! 滚动长截图非模态现代交互会话：
//! - Lumina 磨砂悬浮控制条（复用 Direct2D/DirectComposition 与统一矢量图标）
//! - 穿透选区状态边框（蓝/绿/橙红/灰蓝实时反馈）
//! - 采集中可折叠实时缩略长图侧边条 + 完成后可滚动/上下裁剪预览画布（零整图内存拷贝）
//! - 后台复用抓帧器 + 高频手动变化探测 + 避开自身窗口的智能多级自动滚动 + 异步分块进度 OCR

use crate::capture::scroll::{ScrollStitchConfig, ScrollStitcher, StitchFrameOutcome};
use crate::capture::RegionCapturer;
use crate::config::{default_long_capture_filename, save_config, AppConfig, DataPaths};
use crate::coords::{clamp_floating_rect, PointPx, RectDip, RectPx};
use crate::translate::http::CurrentTransport;
use crate::win::clipboard::{
    copy_image_to_clipboard, copy_text_to_clipboard, save_image_wic, show_save_image_dialog,
    BgraImage,
};
use crate::win::gpu::{rgba, SharedGpu, WindowRenderSurface};
use crate::win::jobs::{Generation, OCR};
use crate::win::toolbar::{
    button_face, draw_dark_tooltip, draw_icon_toolbar_button, draw_lumina_panel, BUTTON, GAP,
    HEIGHT as BAR_HEIGHT, LEFT as BAR_LEFT, PAD_Y, RIGHT as BAR_RIGHT, SEPARATOR,
};
use crate::win::toolbar_icons::{draw_grip_dots, ToolbarIcon};
use crate::win::tray::TrayIcon;
use crate::win::{enumerate_virtual_desktop, to_wide_null, WM_APP_WAKE_LOOP};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    InvalidateRect, ScreenToClient, SetWindowRgn, HGDIOBJ, PAINTSTRUCT, RGN_DIFF, RGN_ERROR,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SendInput, SetCapture, TrackMouseEvent, UnregisterHotKey,
    HOT_KEY_MODIFIERS, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_WHEEL, MOUSEINPUT, TME_LEAVE,
    TRACKMOUSEEVENT, VK_ESCAPE, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetAncestor, GetClientRect,
    GetCursorPos, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassW, SetCursor, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, WindowFromPoint, GA_ROOT, HTCLIENT, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IDC_SIZENS,
    SB_LINEDOWN, SB_LINEUP, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_CAPTURECHANGED, WM_CLOSE,
    WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_TIMER, WM_VSCROLL, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const SCROLL_BAR_CLASS: &str = "LumiPin_ScrollBarClass";
const SCROLL_OUTLINE_CLASS: &str = "LumiPin_ScrollOutlineClass";
const SCROLL_STRIP_CLASS: &str = "LumiPin_ScrollStripClass";

const HOTKEY_SCROLL_STOP: i32 = 9101;
const HOTKEY_SCROLL_CANCEL: i32 = 9102;
const TIMER_UI_REFRESH: usize = 1;

const STRIP_W_DIP: f32 = 152.0;
const STRIP_HEADER_DIP: f32 = 28.0;
const STRIP_FOOTER_DIP: f32 = 24.0;
const PREVIEW_PAD_DIP: f32 = 10.0;
const PREVIEW_HEADER_DIP: f32 = 30.0;

/// 滚动长截图结束后交回宿主的结果。
pub enum ScrollSessionEnd {
    Closed,
    PinLongImage { image: Arc<BgraImage>, pos: PointPx },
}

/// 自动滚动速度档位（慢 / 中 / 快）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AutoSpeed {
    Slow = 0,
    Medium = 1,
    Fast = 2,
}

impl AutoSpeed {
    fn next(self) -> Self {
        match self {
            Self::Slow => Self::Medium,
            Self::Medium => Self::Fast,
            Self::Fast => Self::Slow,
        }
    }
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Slow,
            2 => Self::Fast,
            _ => Self::Medium,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Slow => "慢速",
            Self::Medium => "中速",
            Self::Fast => "快速",
        }
    }
    fn interval_ms(self) -> u64 {
        match self {
            Self::Slow => 300,
            Self::Medium => 200,
            Self::Fast => 135,
        }
    }
}

/// 选区状态边框语义颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutlineTone {
    Ready,
    Appended,
    Warning,
    Paused,
}

impl OutlineTone {
    fn colorref(self) -> COLORREF {
        // COLORREF 为 0x00BBGGRR
        match self {
            Self::Ready => COLORREF(0x00EB_6325),    // #2563EB Lumina 蓝
            Self::Appended => COLORREF(0x0081_B910), // #10B981 翠绿
            Self::Warning => COLORREF(0x0044_44EF),  // #EF4444 警示红
            Self::Paused => COLORREF(0x008B_7464),   // #64748B 柔和灰蓝
        }
    }
}

/// 控制条按钮操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarAction {
    ToggleAuto,
    ToggleDirection,
    CycleSpeed,
    ToggleCompat,
    ToggleStrip,
    UndoFrame,
    FinishToPreview,
    ResumeCapture,
    ResetCapture,
    CopyImage,
    SaveImage,
    PinImage,
    RunOcr,
    ResetCrop,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarFace {
    Status,
    Separator,
    Icon(ToolbarIcon),
    Chip,
    PrimaryFinish,
}

#[derive(Clone)]
struct BarItem {
    rc: RectDip,
    action: Option<BarAction>,
    face: BarFace,
    label: String,
    tip: String,
    active: bool,
    enabled: bool,
}

#[derive(Default, Clone)]
struct BarLayout {
    items: Vec<BarItem>,
    width: f32,
    bar_top: f32,
}

impl BarLayout {
    fn hit(&self, x_dip: f32, y_dip: f32) -> Option<usize> {
        self.items
            .iter()
            .position(|it| it.face != BarFace::Separator && it.rc.contains(x_dip, y_dip))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionMode {
    Capturing,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Window {
        start_cursor: (i32, i32),
        start_win: (i32, i32),
    },
    CropTop,
    CropBottom,
    Scrollbar,
}

enum UiEvent {
    MouseMove(i32, i32),
    MouseLeave,
    MouseDown(i32, i32),
    MouseUp,
    Wheel(i16),
    Hotkey(i32),
    KeyDown(u32),
    DpiChanged(RECT),
    Tick,
    CloseRequested,
}

enum WorkerEvent {
    Appended {
        total_height: u32,
        frame_count: u32,
        can_undo: bool,
    },
    Prepended {
        total_height: u32,
        frame_count: u32,
        can_undo: bool,
    },
    MovedInCanvas {
        total_height: u32,
    },
    ScrolledTooFast {
        total_height: u32,
    },
    ReachedLimit {
        total_height: u32,
    },
    AutoPausedNoChange {
        total_height: u32,
    },
    CaptureError(String),
}

const PART_HEIGHT: u32 = 2400;
const PART_STEP: u32 = 2260;
type OcrPart = Vec<(RectPx, String)>;

fn join_ocr_parts(parts: Vec<Option<OcrPart>>) -> String {
    let mut rows: OcrPart = Vec::new();
    for part in parts.into_iter().flatten() {
        let prior = rows.len();
        for (r, text) in part {
            // 只比较跨分块且物理位置重复的同一行，保留不同数字和原文中的重复行。
            if !r.is_empty()
                && rows[..prior].iter().rev().any(|(p, t)| {
                    let common = r.intersect(*p);
                    !common.is_empty()
                        && common.height() * 2 >= r.height().min(p.height())
                        && common.width() * 2 >= r.width().min(p.width())
                        && t.trim() == text.trim()
                })
            {
                continue;
            }
            rows.push((r, text));
        }
    }
    rows.into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn keep_rows_outside_actual_overlap() {
    let row = |y, t: &str| (RectPx::new(0, y, 180, y + 20), t.to_owned());
    let s = join_ocr_parts(vec![
        Some(vec![row(0, "1"), row(40, "2")]),
        Some(vec![row(41, "2"), row(70, "2"), row(90, "3")]),
    ]);
    assert_eq!(s, "1\n2\n2\n3");
}
enum OcrMsg {
    Progress { done: usize, total: usize },
    Finished(Vec<Option<OcrPart>>),
}

/// 窗口过程与外层会话共享的轻量化只读/队列状态（杜绝 RefCell 重入风险）。
struct WndBridge {
    host_hwnd: HWND,
    outline_tone: OutlineTone,
    events: VecDeque<UiEvent>,
    scale: f32,
    layout: BarLayout,
    preview_rect: Option<RectDip>,
    crop_top_y: Option<f32>,
    crop_bottom_y: Option<f32>,
}

thread_local! {
    static BRIDGE: RefCell<Option<WndBridge>> = const { RefCell::new(None) };
}

fn push_ui_event(ev: UiEvent) {
    BRIDGE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(b) = guard.as_mut() {
                if matches!(ev, UiEvent::MouseMove(..))
                    && matches!(b.events.back(), Some(UiEvent::MouseMove(..)))
                {
                    b.events.pop_back();
                }
                b.events.push_back(ev);
                unsafe {
                    let _ = PostMessageW(b.host_hwnd, WM_APP_WAKE_LOOP, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn pop_ui_events() -> Vec<UiEvent> {
    BRIDGE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .map(|b| b.events.drain(..).collect())
            .unwrap_or_default()
    })
}

/// 独立无边框暗色 Tooltip 浮泡（与录屏/截图完全同款）。
struct TipWindow {
    hwnd: HWND,
    surface: WindowRenderSurface,
    visible: bool,
    last_text: String,
}

impl TipWindow {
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
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        match gpu.create_surface(hwnd, 1, 1, 96.0) {
            Ok(surface) => Some(Self {
                hwnd,
                surface,
                visible: false,
                last_text: String::new(),
            }),
            Err(_) => {
                let _ = DestroyWindow(hwnd);
                None
            }
        }
    }

    unsafe fn show(&mut self, gpu: &SharedGpu, owner: HWND, cx_px: i32, top_px: i32, text: &str) {
        if text.is_empty() {
            self.hide();
            return;
        }
        let mut parent = RECT::default();
        if GetWindowRect(owner, &mut parent).is_err() {
            return;
        }
        let dpi = GetDpiForWindow(owner).max(96) as f32;
        let scale = dpi / 96.0;
        let units: f32 = text
            .chars()
            .map(|c| if c.is_ascii() { 6.6 } else { 11.4 })
            .sum();
        let w = ((units + 22.0).clamp(64.0, 380.0) * scale).ceil() as i32;
        let h = (26.0 * scale).round() as i32;
        let ax = parent.left + cx_px;
        let ay = parent.top + top_px;
        let work = enumerate_virtual_desktop()
            .monitor_at(PointPx::new(ax, ay))
            .map(|m| m.work_area_px)
            .unwrap_or_else(|| RectPx::new(0, 0, 1920, 1080));
        let gap = (6.0 * scale).round() as i32;
        let y = if ay - h - gap >= work.top {
            ay - h - gap
        } else {
            parent.bottom + gap
        };
        let area = RectPx::new(ax - w / 2, y, ax - w / 2 + w, y + h).clamp_within(work);
        if self.surface.resize(w as u32, h as u32, dpi).is_err() {
            return;
        }
        let dc = &self.surface.dc;
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.0)));
        draw_dark_tooltip(
            dc,
            &gpu.dwrite_factory,
            RectDip::new(0.0, 0.0, w as f32 / scale, h as f32 / scale),
            text,
        );
        if dc.EndDraw(None, None).is_ok() {
            let _ = self.surface.present(gpu);
            let _ = SetWindowPos(
                self.hwnd,
                None,
                area.left,
                area.top,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            self.visible = true;
            self.last_text = text.to_string();
        }
    }

    unsafe fn hide(&mut self) {
        if self.visible {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            self.visible = false;
            self.last_text.clear();
        }
    }
}

impl Drop for TipWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// 采集中穿透选区状态边框（2px 镂空矩形，防入画）。
struct OutlineWindow {
    hwnd: HWND,
    visible: bool,
}

impl OutlineWindow {
    unsafe fn new(region_px: RectPx) -> Option<Self> {
        let thickness = 2;
        let w = region_px.width() + thickness * 2;
        let h = region_px.height() + thickness * 2;
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let cls = to_wide_null(SCROLL_OUTLINE_CLASS);
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(outline_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            PCWSTR(cls.as_ptr()),
            None,
            WS_POPUP,
            region_px.left - thickness,
            region_px.top - thickness,
            w,
            h,
            None,
            None,
            hinst,
            None,
        )
        .ok()?;
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        let outer = CreateRectRgn(0, 0, w, h);
        let inner = CreateRectRgn(thickness, thickness, w - thickness, h - thickness);
        let ok = CombineRgn(outer, outer, inner, RGN_DIFF) != RGN_ERROR;
        let _ = DeleteObject(inner);
        if ok && SetWindowRgn(hwnd, outer, true) != 0 {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Some(Self {
                hwnd,
                visible: true,
            })
        } else {
            let _ = DeleteObject(outer);
            let _ = DestroyWindow(hwnd);
            None
        }
    }

    unsafe fn set_tone(&self, tone: OutlineTone) {
        BRIDGE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                if let Some(b) = g.as_mut() {
                    b.outline_tone = tone;
                }
            }
        });
        let _ = InvalidateRect(self.hwnd, None, true);
    }

    unsafe fn set_visible(&mut self, show: bool) {
        if self.visible != show {
            let _ = ShowWindow(self.hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
            self.visible = show;
        }
    }
}

impl Drop for OutlineWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// 采集中侧边实时缩略长图窗口（防入画、不抢焦点）。
struct LiveStripWindow {
    hwnd: HWND,
    surface: WindowRenderSurface,
    visible: bool,
    width_px: i32,
    height_px: i32,
    dpi: f32,
}

impl LiveStripWindow {
    unsafe fn new(
        gpu: &SharedGpu,
        region_px: RectPx,
        work: RectPx,
        dpi_scale: f32,
    ) -> Option<Self> {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let cls = to_wide_null(SCROLL_STRIP_CLASS);
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(strip_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        });
        let dpi = (dpi_scale * 96.0).max(96.0);
        let w_px = (STRIP_W_DIP * dpi_scale).round() as i32;
        let h_dip = (region_px.height() as f32 / dpi_scale).clamp(200.0, 420.0);
        let h_px = (h_dip * dpi_scale).round() as i32;
        let gap = (12.0 * dpi_scale).round() as i32;

        // 优先停靠在选区右侧；空间不足放左侧；仍不足则靠右内夹。
        let x = if region_px.right + gap + w_px <= work.right {
            region_px.right + gap
        } else if region_px.left - gap - w_px >= work.left {
            region_px.left - gap - w_px
        } else {
            (work.right - w_px - gap).max(work.left)
        };
        let y = region_px
            .top
            .clamp(work.top + gap, (work.bottom - h_px - gap).max(work.top));

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_TRANSPARENT
                | WS_EX_NOREDIRECTIONBITMAP,
            PCWSTR(cls.as_ptr()),
            None,
            WS_POPUP,
            x,
            y,
            w_px,
            h_px,
            None,
            None,
            hinst,
            None,
        )
        .ok()?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        match gpu.create_surface(hwnd, w_px as u32, h_px as u32, dpi) {
            Ok(surface) => {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                Some(Self {
                    hwnd,
                    surface,
                    visible: true,
                    width_px: w_px,
                    height_px: h_px,
                    dpi,
                })
            }
            Err(_) => {
                let _ = DestroyWindow(hwnd);
                None
            }
        }
    }

    unsafe fn set_visible(&mut self, show: bool) {
        if self.visible != show {
            let _ = ShowWindow(self.hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
            self.visible = show;
        }
    }

    unsafe fn render(
        &mut self,
        gpu: &SharedGpu,
        thumb: Option<&BgraImage>,
        total_h: u32,
        frames: u32,
        anchor_top: bool,
    ) {
        if !self.visible {
            return;
        }
        let scale = self.dpi / 96.0;
        let w = self.width_px as f32 / scale;
        let h = self.height_px as f32 / scale;
        let dc = &self.surface.dc;
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.0)));
        draw_lumina_panel(dc, RectDip::new(0.0, 0.0, w, h), 11.0);

        // 标题栏
        draw_text(
            dc,
            gpu,
            RectDip::new(10.0, 4.0, w - 10.0, STRIP_HEADER_DIP),
            "实时长图预览",
            11.0,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            rgba(30, 41, 59, 0.90),
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );

        let body = RectDip::new(8.0, STRIP_HEADER_DIP, w - 8.0, h - STRIP_FOOTER_DIP);
        let body_bg = rgba(241, 245, 249, 0.95);
        let body_bd = rgba(15, 23, 42, 0.10);
        if let (Ok(bg_b), Ok(bd_b)) = (
            dc.CreateSolidColorBrush(&body_bg, None),
            dc.CreateSolidColorBrush(&body_bd, None),
        ) {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: body.left,
                    top: body.top,
                    right: body.right,
                    bottom: body.bottom,
                },
                radiusX: 6.0,
                radiusY: 6.0,
            };
            dc.FillRoundedRectangle(&rr, &bg_b);
            dc.DrawRoundedRectangle(&rr, &bd_b, 0.8, None);
        }

        if let Some(img) = thumb {
            if let Ok(bmp) = SharedGpu::create_bitmap_bgra(dc, img.width, img.height, &img.pixels) {
                let inner_w = (body.width() - 4.0).max(1.0);
                let inner_h = (body.height() - 4.0).max(1.0);
                let s = (inner_w / img.width.max(1) as f32).min(inner_h / img.height.max(1) as f32);
                let dw = img.width as f32 * s;
                let dh = img.height as f32 * s;
                let dx = body.left + (body.width() - dw) * 0.5;
                let dy = if anchor_top {
                    body.top + 2.0
                } else {
                    body.bottom - 2.0 - dh
                };
                let dst = D2D_RECT_F {
                    left: dx,
                    top: dy,
                    right: dx + dw,
                    bottom: dy + dh,
                };
                dc.DrawBitmap(
                    &bmp,
                    Some(&dst),
                    1.0,
                    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                    None,
                    None,
                );
            }
        }

        // 底部状态标尺
        draw_text(
            dc,
            gpu,
            RectDip::new(8.0, h - STRIP_FOOTER_DIP, w - 8.0, h - 2.0),
            &format!("{total_h} px · {frames} 帧"),
            10.5,
            DWRITE_FONT_WEIGHT_NORMAL,
            rgba(71, 85, 105, 0.92),
            DWRITE_TEXT_ALIGNMENT_CENTER,
        );

        if dc.EndDraw(None, None).is_ok() {
            let _ = self.surface.present(gpu);
        }
    }
}

impl Drop for LiveStripWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// 后台工作线程控制信号。
struct WorkerControl {
    stop: AtomicBool,
    capturing: AtomicBool,
    auto_scroll: AtomicBool,
    scroll_up: AtomicBool,
    speed: AtomicU8,
    compat_mode: AtomicBool,
    reset_fp: AtomicBool,
    no_change_streak: AtomicU8,
}

/// 非模态滚动长截图会话（由 `AppHost` 持有并驱动 `pump`，零阻塞主消息循环）。
pub struct ScrollSession {
    host_hwnd: HWND,
    gpu: SharedGpu,
    region_px: RectPx,
    dpi: f32,
    bar_hwnd: HWND,
    bar_surface: WindowRenderSurface,
    bar_pos: PointPx,
    bar_size_px: (i32, i32),
    outline: Option<OutlineWindow>,
    live_strip: Option<LiveStripWindow>,
    tip: Option<TipWindow>,

    stitcher: Arc<Mutex<ScrollStitcher>>,
    worker_ctrl: Arc<WorkerControl>,
    worker_rx: mpsc::Receiver<WorkerEvent>,
    worker_handle: Option<JoinHandle<()>>,

    mode: SessionMode,
    auto_scroll: bool,
    scroll_up: bool,
    last_grew_up: bool,
    speed: AutoSpeed,
    compat_mode: bool,
    strip_enabled: bool,
    hotkeys_registered: bool,

    total_height: u32,
    frame_count: u32,
    can_undo: bool,
    status_text: String,
    status_tone: OutlineTone,
    pulse_until: Option<Instant>,
    toast: Option<(String, Instant)>,

    // 预览与上下裁剪状态（像素坐标系，0..total_height）
    preview_scroll_src_y: f32,
    crop_top_px: u32,
    crop_bottom_px: u32,
    preview_rect_dip: Option<RectDip>,
    preview_img_rect_dip: Option<RectDip>,
    preview_visible_src_h: f32,

    layout: BarLayout,
    hovered_idx: Option<usize>,
    dragging: Option<DragTarget>,
    tracking_leave: bool,

    // 异步分块 OCR
    ocr_busy: bool,
    ocr_progress: Option<(usize, usize)>,
    ocr_rx: Option<mpsc::Receiver<OcrMsg>>,
    ocr_retry: Vec<Option<OcrPart>>,
    jobs: Generation,

    pending_end: Option<ScrollSessionEnd>,
    need_render: bool,
    need_strip_render: bool,
}

impl ScrollSession {
    /// 启动非模态滚动长截图会话。
    pub fn start(
        host_hwnd: HWND,
        gpu: SharedGpu,
        region_px: RectPx,
        cfg: &AppConfig,
    ) -> Result<Self, String> {
        let desktop = enumerate_virtual_desktop();
        let center = PointPx::new(
            (region_px.left + region_px.right) / 2,
            (region_px.top + region_px.bottom) / 2,
        );
        let mon_opt = desktop.monitor_at(center).copied();
        let dpi_scale = mon_opt.map_or(1.0, |m| m.scale_factor());
        let dpi = (dpi_scale * 96.0).max(96.0);
        let work = mon_opt
            .map(|m| m.work_area_px)
            .unwrap_or_else(|| RectPx::new(0, 0, 1920, 1080));

        let stitch_cfg = ScrollStitchConfig::for_dpi(cfg.max_scroll_height_px, dpi_scale);
        let mut stitcher = ScrollStitcher::new(stitch_cfg);
        if let Ok(mut cap) = RegionCapturer::new(region_px) {
            if let Ok(first) = cap.capture() {
                stitcher.push_frame(first);
            }
        }
        let total_height = stitcher.total_height();
        let frame_count = stitcher.frame_count;
        let stitcher = Arc::new(Mutex::new(stitcher));

        let (bar_hwnd, bar_surface, bar_pos, bar_size_px, outline, live_strip, tip) = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW 失败: {e}"))?
                .into();
            let cls = to_wide_null(SCROLL_BAR_CLASS);
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(scroll_bar_wnd_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            });

            let init_w_px = (470.0 * dpi_scale).round() as i32;
            let init_h_px = (BAR_HEIGHT * dpi_scale).round() as i32;
            let bar_rc = clamp_floating_rect(
                region_px,
                init_w_px,
                init_h_px,
                (10.0 * dpi_scale).round() as i32,
                work,
            );

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                PCWSTR(cls.as_ptr()),
                w!("LumiPin 滚动长截图"),
                WS_POPUP,
                bar_rc.left,
                bar_rc.top,
                init_w_px,
                init_h_px,
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("创建长截图控制条失败: {e}"))?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let surface = gpu.create_surface(hwnd, init_w_px as u32, init_h_px as u32, dpi)?;
            let outline = OutlineWindow::new(region_px);
            let live_strip = LiveStripWindow::new(&gpu, region_px, work, dpi_scale);
            let tip = TipWindow::new(&gpu, hwnd);

            BRIDGE.with(|cell| {
                *cell.borrow_mut() = Some(WndBridge {
                    host_hwnd,
                    outline_tone: OutlineTone::Ready,
                    events: VecDeque::new(),
                    scale: dpi_scale,
                    layout: BarLayout::default(),
                    preview_rect: None,
                    crop_top_y: None,
                    crop_bottom_y: None,
                });
            });

            let _ = ShowWindow(hwnd, SW_SHOW);
            (
                hwnd,
                surface,
                PointPx::new(bar_rc.left, bar_rc.top),
                (init_w_px, init_h_px),
                outline,
                live_strip,
                tip,
            )
        };

        let worker_ctrl = Arc::new(WorkerControl {
            stop: AtomicBool::new(false),
            capturing: AtomicBool::new(true),
            auto_scroll: AtomicBool::new(false),
            scroll_up: AtomicBool::new(false),
            speed: AtomicU8::new(AutoSpeed::Medium as u8),
            compat_mode: AtomicBool::new(false),
            reset_fp: AtomicBool::new(false),
            no_change_streak: AtomicU8::new(0),
        });
        let (worker_tx, worker_rx) = mpsc::channel();
        let ignore_right = stitch_cfg.ignore_right_scrollbar_px;
        let exclude_hwnds = [
            bar_hwnd.0 as isize,
            outline.as_ref().map_or(0, |o| o.hwnd.0 as isize),
            live_strip.as_ref().map_or(0, |s| s.hwnd.0 as isize),
        ];
        let worker_handle = spawn_capture_worker(
            host_hwnd.0 as isize,
            region_px,
            ignore_right,
            exclude_hwnds,
            stitcher.clone(),
            worker_ctrl.clone(),
            worker_tx,
        );

        let mut session = Self {
            host_hwnd,
            gpu,
            region_px,
            dpi,
            bar_hwnd,
            bar_surface,
            bar_pos,
            bar_size_px,
            outline,
            live_strip,
            tip,
            stitcher,
            worker_ctrl,
            worker_rx,
            worker_handle: Some(worker_handle),
            mode: SessionMode::Capturing,
            auto_scroll: false,
            scroll_up: false,
            last_grew_up: false,
            speed: AutoSpeed::Medium,
            compat_mode: false,
            strip_enabled: true,
            hotkeys_registered: false,
            total_height,
            frame_count,
            can_undo: false,
            status_text: format!("{}×{} · {}帧", region_px.width(), total_height, frame_count),
            status_tone: OutlineTone::Ready,
            pulse_until: None,
            toast: None,
            preview_scroll_src_y: 0.0,
            crop_top_px: 0,
            crop_bottom_px: total_height,
            preview_rect_dip: None,
            preview_img_rect_dip: None,
            preview_visible_src_h: total_height as f32,
            layout: BarLayout::default(),
            hovered_idx: None,
            dragging: None,
            tracking_leave: false,
            ocr_busy: false,
            ocr_progress: None,
            ocr_rx: None,
            ocr_retry: Vec::new(),
            jobs: Generation::default(),
            pending_end: None,
            need_render: true,
            need_strip_render: true,
        };
        session.register_capture_hotkeys();
        session.rebuild_layout_and_resize(false);
        session.render_all();
        Ok(session)
    }

    pub fn request_close(&mut self) {
        self.pending_end = Some(ScrollSessionEnd::Closed);
    }

    /// 每次主循环唤醒时推进状态机（处理后台拼接消息、OCR 进度、UI 事件与重绘）。
    pub fn pump(
        &mut self,
        cfg: &mut AppConfig,
        paths: &DataPaths,
        tray: &TrayIcon,
    ) -> Option<ScrollSessionEnd> {
        if let Some(end) = self.pending_end.take() {
            return Some(end);
        }

        // 1. 消费后台拼接工作线程事件。
        while let Ok(ev) = self.worker_rx.try_recv() {
            self.handle_worker_event(ev);
        }

        // 2. 消费异步分块 OCR 进度与完成结果。
        self.drain_ocr_events();

        // 3. 消费过期状态脉冲与 Toast（全清后立即停掉轻量刷新定时器，空闲 0 CPU）。
        let now = Instant::now();
        if let Some(until) = self.pulse_until {
            if now >= until {
                self.pulse_until = None;
                if self.status_tone == OutlineTone::Appended {
                    self.set_tone(OutlineTone::Ready);
                }
            }
        }
        if let Some((_, until)) = self.toast {
            if now >= until {
                self.toast = None;
                self.rebuild_layout_and_resize(false);
            }
        }
        if self.pulse_until.is_none() && self.toast.is_none() {
            unsafe {
                let _ = KillTimer(self.bar_hwnd, TIMER_UI_REFRESH);
            }
        }

        // 4. 消费窗口 UI 事件。
        for ev in pop_ui_events() {
            self.handle_ui_event(ev, cfg, paths, tray);
            if self.pending_end.is_some() {
                break;
            }
        }

        if let Some(end) = self.pending_end.take() {
            return Some(end);
        }

        if self.need_render || self.need_strip_render {
            self.render_all();
        }
        None
    }

    fn scale(&self) -> f32 {
        (self.dpi / 96.0).max(1.0)
    }

    fn register_capture_hotkeys(&mut self) {
        if self.hotkeys_registered {
            return;
        }
        unsafe {
            let ok1 = RegisterHotKey(
                self.bar_hwnd,
                HOTKEY_SCROLL_STOP,
                HOT_KEY_MODIFIERS(0),
                VK_SPACE.0 as u32,
            )
            .is_ok();
            let ok2 = RegisterHotKey(
                self.bar_hwnd,
                HOTKEY_SCROLL_CANCEL,
                HOT_KEY_MODIFIERS(0),
                VK_ESCAPE.0 as u32,
            )
            .is_ok();
            self.hotkeys_registered = ok1 || ok2;
        }
    }

    fn unregister_capture_hotkeys(&mut self) {
        if !self.hotkeys_registered {
            return;
        }
        unsafe {
            let _ = UnregisterHotKey(self.bar_hwnd, HOTKEY_SCROLL_STOP);
            let _ = UnregisterHotKey(self.bar_hwnd, HOTKEY_SCROLL_CANCEL);
        }
        self.hotkeys_registered = false;
    }

    fn set_tone(&mut self, tone: OutlineTone) {
        self.status_tone = tone;
        if let Some(ref outline) = self.outline {
            unsafe {
                outline.set_tone(tone);
            }
        }
        self.need_render = true;
    }

    fn arm_ui_refresh_timer(&self) {
        unsafe {
            let _ = SetTimer(self.bar_hwnd, TIMER_UI_REFRESH, 220, None);
        }
    }

    fn show_toast(&mut self, text: impl Into<String>, secs: u64) {
        self.toast = Some((text.into(), Instant::now() + Duration::from_secs(secs)));
        self.arm_ui_refresh_timer();
        self.rebuild_layout_and_resize(false);
    }

    fn handle_worker_event(&mut self, ev: WorkerEvent) {
        if self.mode != SessionMode::Capturing {
            return;
        }
        match ev {
            WorkerEvent::Appended {
                total_height,
                frame_count,
                can_undo,
            } => {
                self.total_height = total_height;
                self.frame_count = frame_count;
                self.can_undo = can_undo;
                self.last_grew_up = false;
                self.status_text = format!(
                    "↓ {}×{} · {}帧",
                    self.region_px.width(),
                    total_height,
                    frame_count
                );
                self.pulse_until = Some(Instant::now() + Duration::from_millis(360));
                self.arm_ui_refresh_timer();
                self.set_tone(OutlineTone::Appended);
                self.need_strip_render = true;
                self.rebuild_layout_and_resize(false);
            }
            WorkerEvent::Prepended {
                total_height,
                frame_count,
                can_undo,
            } => {
                self.total_height = total_height;
                self.frame_count = frame_count;
                self.can_undo = can_undo;
                self.last_grew_up = true;
                self.status_text = format!(
                    "↑ {}×{} · {}帧",
                    self.region_px.width(),
                    total_height,
                    frame_count
                );
                self.pulse_until = Some(Instant::now() + Duration::from_millis(360));
                self.arm_ui_refresh_timer();
                self.set_tone(OutlineTone::Appended);
                self.need_strip_render = true;
                self.rebuild_layout_and_resize(false);
            }
            WorkerEvent::MovedInCanvas { total_height } => {
                self.total_height = total_height;
                self.status_text = format!("已拼区内浏览 · {}px", total_height);
                self.set_tone(OutlineTone::Paused);
                self.rebuild_layout_and_resize(false);
            }
            WorkerEvent::ScrolledTooFast { total_height } => {
                self.auto_scroll = false;
                self.worker_ctrl.auto_scroll.store(false, Ordering::Relaxed);
                self.status_text = format!("过快无重叠，请回滚 · {}px", total_height);
                self.set_tone(OutlineTone::Warning);
                self.rebuild_layout_and_resize(false);
            }
            WorkerEvent::ReachedLimit { total_height } => {
                self.total_height = total_height;
                self.enter_preview_mode();
                self.show_toast(format!("已达安全上限 {total_height}px"), 3);
            }
            WorkerEvent::AutoPausedNoChange { total_height } => {
                self.auto_scroll = false;
                self.worker_ctrl.auto_scroll.store(false, Ordering::Relaxed);
                self.status_text = if self.compat_mode {
                    format!("已触底 · {}px", total_height)
                } else {
                    format!("已停(可点兼容/手滚) · {}px", total_height)
                };
                self.set_tone(OutlineTone::Paused);
                self.rebuild_layout_and_resize(false);
            }
            WorkerEvent::CaptureError(e) => {
                self.auto_scroll = false;
                self.worker_ctrl.auto_scroll.store(false, Ordering::Relaxed);
                self.status_text = format!("抓帧异常：{e}");
                self.set_tone(OutlineTone::Warning);
                self.rebuild_layout_and_resize(false);
            }
        }
    }

    fn drain_ocr_events(&mut self) {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(ref rx) = self.ocr_rx {
            loop {
                match rx.try_recv() {
                    Ok(m) => msgs.push(m),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for msg in msgs {
            match msg {
                OcrMsg::Progress { done, total } => {
                    self.ocr_progress = Some((done, total));
                    self.need_render = true;
                }
                OcrMsg::Finished(parts) => {
                    self.ocr_busy = false;
                    self.ocr_progress = None;
                    self.ocr_rx = None;
                    let n = parts.len();
                    let failed = parts.iter().filter(|p| p.is_none()).count();
                    let merged = if failed == 0 {
                        self.ocr_retry.clear();
                        join_ocr_parts(parts)
                    } else {
                        self.ocr_retry = parts;
                        String::new()
                    };
                    let res = complete_ocr(n, failed, &merged, |s| {
                        copy_text_to_clipboard(self.bar_hwnd, s)
                    });
                    match res {
                        Ok(ok_msg) => self.show_toast(ok_msg, 4),
                        Err(err_msg) => self.show_toast(err_msg, 5),
                    }
                    self.rebuild_layout_and_resize(false);
                }
            }
        }
        if disconnected {
            self.ocr_busy = false;
            self.ocr_progress = None;
            self.ocr_rx = None;
            self.need_render = true;
        }
    }

    fn handle_ui_event(
        &mut self,
        ev: UiEvent,
        cfg: &mut AppConfig,
        paths: &DataPaths,
        tray: &TrayIcon,
    ) {
        match ev {
            UiEvent::Tick => {}
            UiEvent::CloseRequested => {
                self.pending_end = Some(ScrollSessionEnd::Closed);
            }
            UiEvent::Hotkey(id) => match id {
                HOTKEY_SCROLL_STOP if self.mode == SessionMode::Capturing => {
                    self.enter_preview_mode();
                }
                HOTKEY_SCROLL_CANCEL => {
                    self.pending_end = Some(ScrollSessionEnd::Closed);
                }
                _ => {}
            },
            UiEvent::KeyDown(vk) => {
                if vk == VK_ESCAPE.0 as u32 {
                    self.pending_end = Some(ScrollSessionEnd::Closed);
                } else if vk == VK_SPACE.0 as u32 && self.mode == SessionMode::Capturing {
                    self.enter_preview_mode();
                }
            }
            UiEvent::DpiChanged(r) => {
                unsafe {
                    self.dpi = GetDpiForWindow(self.bar_hwnd).max(96) as f32;
                    let _ = SetWindowPos(
                        self.bar_hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.bar_pos = PointPx::new(r.left, r.top);
                self.rebuild_layout_and_resize(true);
            }
            UiEvent::Wheel(delta) => {
                if self.mode == SessionMode::Preview {
                    let step = (self.preview_visible_src_h * 0.22).max(48.0);
                    let max_scroll =
                        (self.total_height as f32 - self.preview_visible_src_h).max(0.0);
                    let dir = if delta > 0 { -1.0 } else { 1.0 };
                    self.preview_scroll_src_y =
                        (self.preview_scroll_src_y + dir * step).clamp(0.0, max_scroll);
                    self.need_render = true;
                }
            }
            UiEvent::MouseLeave => {
                self.tracking_leave = false;
                if self.hovered_idx.take().is_some() {
                    self.need_render = true;
                }
                if let Some(ref mut tip) = self.tip {
                    unsafe {
                        tip.hide();
                    }
                }
            }
            UiEvent::MouseDown(x_px, y_px) => {
                let scale = self.scale();
                let x_dip = x_px as f32 / scale;
                let y_dip = y_px as f32 / scale;

                // 优先检查预览裁剪线和滚动条命中。
                if self.mode == SessionMode::Preview {
                    if let Some(target) = self.hit_preview_control(x_dip, y_dip) {
                        self.dragging = Some(target);
                        unsafe {
                            SetCapture(self.bar_hwnd);
                        }
                        self.apply_preview_drag(target, y_dip);
                        return;
                    }
                }

                // 检查控制条按钮命中。
                if let Some(idx) = self.layout.hit(x_dip, y_dip) {
                    let item = &self.layout.items[idx];
                    if item.enabled {
                        if let Some(act) = item.action {
                            self.execute_action(act, cfg, paths, tray);
                            return;
                        }
                    }
                }

                // 其余区域（左侧拖拽点 / 状态胶囊 / 空白处）支持直接拖拽移动窗口。
                let mut cur = POINT::default();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut cur);
                    let _ = GetWindowRect(self.bar_hwnd, &mut wr);
                    SetCapture(self.bar_hwnd);
                }
                self.dragging = Some(DragTarget::Window {
                    start_cursor: (cur.x, cur.y),
                    start_win: (wr.left, wr.top),
                });
            }
            UiEvent::MouseUp => {
                if self.dragging.take().is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.need_render = true;
                }
            }
            UiEvent::MouseMove(x_px, y_px) => {
                if !self.tracking_leave {
                    self.tracking_leave = true;
                    unsafe {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: self.bar_hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                let scale = self.scale();
                let x_dip = x_px as f32 / scale;
                let y_dip = y_px as f32 / scale;

                if let Some(drag) = self.dragging {
                    match drag {
                        DragTarget::Window {
                            start_cursor: (cx0, cy0),
                            start_win: (wx0, wy0),
                        } => {
                            let mut cur = POINT::default();
                            unsafe {
                                let _ = GetCursorPos(&mut cur);
                            }
                            let nx = wx0 + (cur.x - cx0);
                            let ny = wy0 + (cur.y - cy0);
                            self.bar_pos = PointPx::new(nx, ny);
                            unsafe {
                                let _ = SetWindowPos(
                                    self.bar_hwnd,
                                    None,
                                    nx,
                                    ny,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                );
                            }
                            if let Some(ref mut tip) = self.tip {
                                unsafe {
                                    tip.hide();
                                }
                            }
                        }
                        other => self.apply_preview_drag(other, y_dip),
                    }
                    return;
                }

                let next_hover = self.layout.hit(x_dip, y_dip);
                if next_hover != self.hovered_idx {
                    self.hovered_idx = next_hover;
                    self.need_render = true;
                    if let Some(idx) = next_hover {
                        let item = &self.layout.items[idx];
                        if !item.tip.is_empty() {
                            if let Some(ref mut tip) = self.tip {
                                let cx =
                                    ((item.rc.left + item.rc.right) * 0.5 * scale).round() as i32;
                                let top = (item.rc.top * scale).round() as i32;
                                unsafe {
                                    tip.show(&self.gpu, self.bar_hwnd, cx, top, &item.tip);
                                }
                            }
                        } else if let Some(ref mut tip) = self.tip {
                            unsafe {
                                tip.hide();
                            }
                        }
                    } else if let Some(ref mut tip) = self.tip {
                        unsafe {
                            tip.hide();
                        }
                    }
                }
            }
        }
    }

    fn hit_preview_control(&self, x_dip: f32, y_dip: f32) -> Option<DragTarget> {
        let pr = self.preview_rect_dip?;
        if !pr.contains(x_dip, y_dip) {
            return None;
        }
        // 右侧 14 DIP 区域为滚动条轨道
        if x_dip >= pr.right - 14.0 {
            return Some(DragTarget::Scrollbar);
        }
        if let Some((top_y, bot_y)) = self.crop_line_ys_dip() {
            if (y_dip - top_y).abs() <= 8.0 {
                return Some(DragTarget::CropTop);
            }
            if (y_dip - bot_y).abs() <= 8.0 {
                return Some(DragTarget::CropBottom);
            }
        }
        None
    }

    fn crop_line_ys_dip(&self) -> Option<(f32, f32)> {
        let ir = self.preview_img_rect_dip?;
        if self.preview_visible_src_h <= 0.0 {
            return None;
        }
        let map_y = |src_px: u32| -> f32 {
            let rel = (src_px as f32 - self.preview_scroll_src_y) / self.preview_visible_src_h;
            ir.top + rel * ir.height()
        };
        let ty = map_y(self.crop_top_px).clamp(ir.top, ir.bottom);
        let by = map_y(self.crop_bottom_px).clamp(ir.top, ir.bottom);
        Some((ty, by))
    }

    fn invalidate_crop_ocr(&mut self) {
        self.jobs.cancel();
        self.ocr_rx = None;
        self.ocr_busy = false;
        self.ocr_progress = None;
        self.ocr_retry.clear();
    }
    fn apply_preview_drag(&mut self, drag: DragTarget, y_dip: f32) {
        let Some(ir) = self.preview_img_rect_dip else {
            return;
        };
        match drag {
            DragTarget::Scrollbar => {
                let pr = self.preview_rect_dip.unwrap_or(ir);
                let ratio = ((y_dip - pr.top) / pr.height().max(1.0)).clamp(0.0, 1.0);
                let max_scroll = (self.total_height as f32 - self.preview_visible_src_h).max(0.0);
                self.preview_scroll_src_y = ratio * max_scroll;
                self.need_render = true;
            }
            DragTarget::CropTop => {
                let rel = ((y_dip - ir.top) / ir.height().max(1.0)).clamp(0.0, 1.0);
                let px =
                    (self.preview_scroll_src_y + rel * self.preview_visible_src_h).round() as u32;
                let max_top = self.crop_bottom_px.saturating_sub(24);
                self.crop_top_px = px.min(max_top);
                self.invalidate_crop_ocr();
                self.need_render = true;
                self.rebuild_layout_and_resize(false);
            }
            DragTarget::CropBottom => {
                let rel = ((y_dip - ir.top) / ir.height().max(1.0)).clamp(0.0, 1.0);
                let px =
                    (self.preview_scroll_src_y + rel * self.preview_visible_src_h).round() as u32;
                let min_bot = (self.crop_top_px + 24).min(self.total_height);
                self.crop_bottom_px = px.clamp(min_bot, self.total_height);
                self.invalidate_crop_ocr();
                self.need_render = true;
                self.rebuild_layout_and_resize(false);
            }
            DragTarget::Window { .. } => {}
        }
    }

    fn execute_action(
        &mut self,
        act: BarAction,
        cfg: &mut AppConfig,
        paths: &DataPaths,
        tray: &TrayIcon,
    ) {
        if let Some(ref mut tip) = self.tip {
            unsafe {
                tip.hide();
            }
        }
        match act {
            BarAction::ToggleAuto => {
                self.auto_scroll = !self.auto_scroll;
                self.worker_ctrl
                    .auto_scroll
                    .store(self.auto_scroll, Ordering::Relaxed);
                self.worker_ctrl
                    .no_change_streak
                    .store(0, Ordering::Relaxed);
                if self.auto_scroll {
                    let dir = if self.scroll_up { "向上" } else { "向下" };
                    self.status_text = format!(
                        "自动{dir}({}) · {}px",
                        self.speed.label(),
                        self.total_height
                    );
                    self.set_tone(OutlineTone::Ready);
                } else {
                    self.status_text = format!(
                        "{}×{} · {}帧",
                        self.region_px.width(),
                        self.total_height,
                        self.frame_count
                    );
                    self.set_tone(OutlineTone::Paused);
                }
                self.rebuild_layout_and_resize(false);
            }
            BarAction::ToggleDirection => {
                self.scroll_up = !self.scroll_up;
                self.worker_ctrl
                    .scroll_up
                    .store(self.scroll_up, Ordering::Relaxed);
                self.worker_ctrl
                    .no_change_streak
                    .store(0, Ordering::Relaxed);
                self.show_toast(
                    if self.scroll_up {
                        "自动滚动方向：↑ 向上（手动双向均支持）"
                    } else {
                        "自动滚动方向：↓ 向下（手动双向均支持）"
                    },
                    2,
                );
                self.rebuild_layout_and_resize(false);
            }
            BarAction::CycleSpeed => {
                self.speed = self.speed.next();
                self.worker_ctrl
                    .speed
                    .store(self.speed as u8, Ordering::Relaxed);
                self.show_toast(format!("滚动速度：{}", self.speed.label()), 2);
                self.rebuild_layout_and_resize(false);
            }
            BarAction::ToggleCompat => {
                self.compat_mode = !self.compat_mode;
                self.worker_ctrl
                    .compat_mode
                    .store(self.compat_mode, Ordering::Relaxed);
                self.worker_ctrl
                    .no_change_streak
                    .store(0, Ordering::Relaxed);
                self.show_toast(
                    if self.compat_mode {
                        "已切兼容滚轮（适用 Electron/UWP）"
                    } else {
                        "已切标准滚轮（不移动鼠标）"
                    },
                    3,
                );
                self.rebuild_layout_and_resize(false);
            }
            BarAction::ToggleStrip => {
                self.strip_enabled = !self.strip_enabled;
                if let Some(ref mut strip) = self.live_strip {
                    unsafe {
                        strip
                            .set_visible(self.strip_enabled && self.mode == SessionMode::Capturing);
                    }
                }
                self.need_strip_render = self.strip_enabled;
                self.rebuild_layout_and_resize(false);
            }
            BarAction::UndoFrame => {
                let undone = self.stitcher.lock().ok().and_then(|mut st| {
                    st.undo_last()
                        .then(|| (st.total_height(), st.frame_count, st.can_undo()))
                });
                if let Some((th, fc, can_undo)) = undone {
                    self.total_height = th;
                    self.frame_count = fc;
                    self.can_undo = can_undo;
                    self.worker_ctrl.reset_fp.store(true, Ordering::Relaxed);
                    self.status_text = format!(
                        "已撤销 · {}×{} · {}帧",
                        self.region_px.width(),
                        self.total_height,
                        self.frame_count
                    );
                    self.set_tone(OutlineTone::Ready);
                    self.need_strip_render = true;
                    self.rebuild_layout_and_resize(false);
                }
            }
            BarAction::FinishToPreview => {
                self.enter_preview_mode();
            }
            BarAction::ResumeCapture => {
                self.resume_capture_mode();
            }
            BarAction::ResetCapture => {
                self.reset_and_recapture(cfg);
            }
            BarAction::ResetCrop => {
                self.crop_top_px = 0;
                self.crop_bottom_px = self.total_height;
                self.invalidate_crop_ocr();
                self.show_toast("已重置裁剪范围", 2);
                self.rebuild_layout_and_resize(false);
            }
            BarAction::CopyImage => {
                if let Some(img) = self.export_cropped_image() {
                    match copy_image_to_clipboard(self.bar_hwnd, &img) {
                        Ok(()) => {
                            self.show_toast("✓ 已复制长图（可继续保存/提取）", 3);
                            tray.show_balloon("滚动长截图", "长图已复制到剪贴板");
                        }
                        Err(e) => self.show_toast(format!("复制失败：{e}"), 4),
                    }
                }
            }
            BarAction::SaveImage => {
                if let Some(img) = self.export_cropped_image() {
                    let def_dir = if cfg.last_save_dir.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(&cfg.last_save_dir))
                    };
                    let def_name = default_long_capture_filename();
                    if let Some(path) =
                        show_save_image_dialog(self.bar_hwnd, def_dir.as_deref(), &def_name)
                    {
                        match save_image_wic(&img, &path) {
                            Ok(()) => {
                                if let Some(dir) = path.parent() {
                                    cfg.last_save_dir = dir.to_string_lossy().to_string();
                                    let _ = save_config(paths, cfg);
                                }
                                let fname =
                                    path.file_name().and_then(|s| s.to_str()).unwrap_or("PNG");
                                self.show_toast(format!("✓ 已保存 {fname}"), 4);
                                tray.show_balloon("滚动长截图", &format!("长图已保存：{fname}"));
                            }
                            Err(e) => self.show_toast(format!("保存失败：{e}"), 5),
                        }
                    }
                }
            }
            BarAction::PinImage => {
                if let Some(img) = self.export_cropped_image() {
                    self.pending_end = Some(ScrollSessionEnd::PinLongImage {
                        image: Arc::new(img),
                        pos: PointPx::new(self.region_px.left, self.region_px.top),
                    });
                }
            }
            BarAction::RunOcr => {
                if self.ocr_busy {
                    self.invalidate_crop_ocr();
                    self.show_toast("已取消本次识别", 2);
                    self.rebuild_layout_and_resize(false);
                    return;
                }
                let st = self.stitcher.clone();
                let top = self.crop_top_px;
                let bottom = self.crop_bottom_px;
                let total =
                    1 + bottom.saturating_sub(top + PART_HEIGHT).div_ceil(PART_STEP) as usize;
                self.ocr_busy = true;
                self.ocr_progress = Some((0, total));
                let cfg_clone = cfg.clone();
                let (tx, rx) = mpsc::channel();
                self.ocr_rx = Some(rx);
                let host = self.host_hwnd.0 as isize;
                let ticket = self.jobs.next();
                let prior = self.ocr_retry.clone();
                if let Err(e) = OCR.latest(&ticket.clone(), move || {
                    let mut pieces = Vec::with_capacity(total);
                    for index in 0..total {
                        if !ticket.valid() {
                            return;
                        }
                        let y = top + index as u32 * PART_STEP;
                        let end = (y + PART_HEIGHT).min(bottom);
                        let part = if let Some(Some(done)) = prior.get(index) {
                            Some(done.clone())
                        } else {
                            // 每次只复制当前分块，推理和网络请求期间不占用拼接器锁。
                            let image = st.lock().ok().and_then(|st| st.finalize_cropped(y, end));
                            image
                                .and_then(|img| {
                                    crate::ocr::recognize_with_config(
                                        &img,
                                        &cfg_clone.source_lang,
                                        &cfg_clone,
                                        Arc::new(CurrentTransport(ticket.clone())),
                                    )
                                    .ok()
                                })
                                .map(|doc| {
                                    if doc.lines.is_empty() {
                                        return vec![(RectPx::default(), doc.full_text())];
                                    }
                                    doc.lines
                                        .into_iter()
                                        .map(|l| {
                                            let mut r = l.rect_px;
                                            r.top += y as i32;
                                            r.bottom += y as i32;
                                            (r, l.text)
                                        })
                                        .collect()
                                })
                        };
                        pieces.push(part);
                        let _ = tx.send(OcrMsg::Progress {
                            done: index + 1,
                            total,
                        });
                        unsafe {
                            let _ = PostMessageW(
                                HWND(host as *mut c_void),
                                WM_APP_WAKE_LOOP,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    if !ticket.valid() {
                        return;
                    }
                    let _ = tx.send(OcrMsg::Finished(pieces));
                    unsafe {
                        let _ = PostMessageW(
                            HWND(host as *mut c_void),
                            WM_APP_WAKE_LOOP,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }) {
                    self.ocr_busy = false;
                    self.ocr_progress = None;
                    self.ocr_rx = None;
                    self.show_toast(format!("启动识别失败：{e}"), 4);
                }
                self.rebuild_layout_and_resize(false);
            }
            BarAction::Close => {
                self.pending_end = Some(ScrollSessionEnd::Closed);
            }
        }
    }

    fn export_cropped_image(&self) -> Option<BgraImage> {
        self.stitcher
            .lock()
            .ok()
            .and_then(|st| st.finalize_cropped(self.crop_top_px, self.crop_bottom_px))
    }

    fn enter_preview_mode(&mut self) {
        self.mode = SessionMode::Preview;
        self.auto_scroll = false;
        self.worker_ctrl.auto_scroll.store(false, Ordering::Relaxed);
        self.worker_ctrl.capturing.store(false, Ordering::Relaxed);
        self.unregister_capture_hotkeys();

        if let Ok(st) = self.stitcher.lock() {
            self.total_height = st.total_height();
            self.frame_count = st.frame_count;
            self.can_undo = st.can_undo();
        }
        self.crop_top_px = 0;
        self.crop_bottom_px = self.total_height;
        self.preview_scroll_src_y = 0.0;
        self.invalidate_crop_ocr();

        if let Some(ref mut outline) = self.outline {
            unsafe {
                outline.set_visible(false);
            }
        }
        if let Some(ref mut strip) = self.live_strip {
            unsafe {
                strip.set_visible(false);
            }
        }
        // 预览模式下允许被普通截屏看到（与录屏回放窗一致），方便用户二次标注或共享。
        unsafe {
            let _ = SetWindowDisplayAffinity(self.bar_hwnd, WDA_NONE);
        }
        self.rebuild_layout_and_resize(true);
        self.need_render = true;
    }

    fn resume_capture_mode(&mut self) {
        self.mode = SessionMode::Capturing;
        self.auto_scroll = false;
        self.worker_ctrl.auto_scroll.store(false, Ordering::Relaxed);
        self.worker_ctrl.reset_fp.store(true, Ordering::Relaxed);
        self.worker_ctrl.capturing.store(true, Ordering::Relaxed);
        self.invalidate_crop_ocr();

        unsafe {
            let _ = SetWindowDisplayAffinity(self.bar_hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
        if let Some(ref mut outline) = self.outline {
            unsafe {
                outline.set_visible(true);
            }
        }
        if let Some(ref mut strip) = self.live_strip {
            unsafe {
                strip.set_visible(self.strip_enabled);
            }
        }
        self.register_capture_hotkeys();
        self.status_text = format!(
            "继续采集 · {}×{} · {}帧",
            self.region_px.width(),
            self.total_height,
            self.frame_count
        );
        self.set_tone(OutlineTone::Ready);
        self.rebuild_layout_and_resize(true);
        self.need_strip_render = true;
    }

    fn reset_and_recapture(&mut self, cfg: &AppConfig) {
        let stitch_cfg = ScrollStitchConfig::for_dpi(cfg.max_scroll_height_px, self.scale());
        if let Ok(mut st) = self.stitcher.lock() {
            *st = ScrollStitcher::new(stitch_cfg);
            if let Ok(mut cap) = RegionCapturer::new(self.region_px) {
                if let Ok(first) = cap.capture() {
                    st.push_frame(first);
                }
            }
            self.total_height = st.total_height();
            self.frame_count = st.frame_count;
            self.can_undo = false;
        }
        self.resume_capture_mode();
        self.show_toast("已清空，重新开始采集", 2);
    }

    fn build_bar_layout(&self, bar_top_dip: f32) -> BarLayout {
        let mut items = Vec::new();
        let mut x = BAR_LEFT;
        let y = bar_top_dip + PAD_Y;

        let mut push = |w: f32,
                        face: BarFace,
                        action: Option<BarAction>,
                        label: String,
                        tip: &str,
                        active: bool,
                        enabled: bool| {
            items.push(BarItem {
                rc: RectDip::new(x, y, x + w, y + BUTTON),
                action,
                face,
                label,
                tip: tip.to_string(),
                active,
                enabled,
            });
            x += w + GAP;
        };

        let status_label = if let Some((ref t, _)) = self.toast {
            t.clone()
        } else if let Some((done, total)) = self.ocr_progress {
            format!("OCR 识别中 {done}/{total}...")
        } else if self.mode == SessionMode::Capturing {
            self.status_text.clone()
        } else {
            let crop_h = self.crop_bottom_px.saturating_sub(self.crop_top_px);
            let mib = (self.region_px.width() as u64 * crop_h as u64 * 4).div_ceil(1 << 20);
            format!("{}×{} · {} MiB", self.region_px.width(), crop_h, mib)
        };

        let status_w = (status_label
            .chars()
            .map(|c| if c.is_ascii() { 6.8 } else { 11.4 })
            .sum::<f32>()
            + 26.0)
            .clamp(124.0, 230.0);

        push(
            status_w,
            BarFace::Status,
            None,
            status_label,
            "拖动左侧圆点可移动控制条",
            false,
            true,
        );
        push(
            SEPARATOR,
            BarFace::Separator,
            None,
            String::new(),
            "",
            false,
            true,
        );

        match self.mode {
            SessionMode::Capturing => {
                push(
                    BUTTON,
                    BarFace::Icon(if self.auto_scroll {
                        ToolbarIcon::Pause
                    } else {
                        ToolbarIcon::Play
                    }),
                    Some(BarAction::ToggleAuto),
                    String::new(),
                    if self.auto_scroll {
                        "暂停自动滚动"
                    } else {
                        "开启自动滚动"
                    },
                    self.auto_scroll,
                    true,
                );
                push(
                    44.0,
                    BarFace::Chip,
                    Some(BarAction::ToggleDirection),
                    if self.scroll_up { "↑上" } else { "↓下" }.to_string(),
                    if self.scroll_up {
                        "当前自动向上滚动 · 点击切向下（手动上下滚均自动拼接）"
                    } else {
                        "当前自动向下滚动 · 点击切向上（手动上下滚均自动拼接）"
                    },
                    self.scroll_up,
                    true,
                );
                push(
                    44.0,
                    BarFace::Chip,
                    Some(BarAction::CycleSpeed),
                    self.speed.label().to_string(),
                    "点击切换自动滚动速度（慢速 / 中速 / 快速）",
                    false,
                    true,
                );
                push(
                    44.0,
                    BarFace::Chip,
                    Some(BarAction::ToggleCompat),
                    if self.compat_mode { "兼容" } else { "标准" }.to_string(),
                    if self.compat_mode {
                        "兼容滚轮模式（SendInput）· 适合 Electron / UWP"
                    } else {
                        "标准滚轮模式（不移动鼠标）· 若滚不动点此切兼容"
                    },
                    self.compat_mode,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::ScrollCapture),
                    Some(BarAction::ToggleStrip),
                    String::new(),
                    if self.strip_enabled {
                        "隐藏右侧实时缩略图"
                    } else {
                        "显示右侧实时缩略图"
                    },
                    self.strip_enabled,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Undo),
                    Some(BarAction::UndoFrame),
                    String::new(),
                    "撤销上一帧拼接",
                    false,
                    self.can_undo,
                );
                push(
                    SEPARATOR,
                    BarFace::Separator,
                    None,
                    String::new(),
                    "",
                    false,
                    true,
                );
                push(
                    70.0,
                    BarFace::PrimaryFinish,
                    Some(BarAction::FinishToPreview),
                    "完成".to_string(),
                    "停止采集并进入长图预览与裁剪  Space",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Close),
                    Some(BarAction::Close),
                    String::new(),
                    "取消长截图  Esc",
                    false,
                    true,
                );
            }
            SessionMode::Preview => {
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Play),
                    Some(BarAction::ResumeCapture),
                    String::new(),
                    "继续向上/向下滚动追加",
                    false,
                    !self.ocr_busy,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Undo),
                    Some(BarAction::ResetCapture),
                    String::new(),
                    "清空并重新采集",
                    false,
                    !self.ocr_busy,
                );
                if self.crop_top_px > 0 || self.crop_bottom_px < self.total_height {
                    push(
                        52.0,
                        BarFace::Chip,
                        Some(BarAction::ResetCrop),
                        "复原".to_string(),
                        "重置上下裁剪范围",
                        false,
                        true,
                    );
                }
                push(
                    SEPARATOR,
                    BarFace::Separator,
                    None,
                    String::new(),
                    "",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::CopyConfirm),
                    Some(BarAction::CopyImage),
                    String::new(),
                    "复制长图到剪贴板",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Download),
                    Some(BarAction::SaveImage),
                    String::new(),
                    "保存长图到本地 PNG...",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Pin),
                    Some(BarAction::PinImage),
                    String::new(),
                    "转为桌面贴图（支持滚轮上下阅读）",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::ExtractOcr),
                    Some(BarAction::RunOcr),
                    String::new(),
                    if self.ocr_busy {
                        "取消正在进行的识别"
                    } else if !self.ocr_retry.is_empty() {
                        "重试失败的 OCR 分块"
                    } else {
                        "分块识别长图文字并复制"
                    },
                    self.ocr_busy || !self.ocr_retry.is_empty(),
                    true,
                );
                push(
                    SEPARATOR,
                    BarFace::Separator,
                    None,
                    String::new(),
                    "",
                    false,
                    true,
                );
                push(
                    BUTTON,
                    BarFace::Icon(ToolbarIcon::Close),
                    Some(BarAction::Close),
                    String::new(),
                    "关闭长截图窗口  Esc",
                    false,
                    true,
                );
            }
        }

        let width = x - GAP + BAR_RIGHT;
        BarLayout {
            items,
            width,
            bar_top: bar_top_dip,
        }
    }

    fn rebuild_layout_and_resize(&mut self, reposition: bool) {
        let scale = self.scale();
        let desktop = enumerate_virtual_desktop();
        let mon_opt = desktop
            .monitor_at(self.bar_pos)
            .or_else(|| {
                desktop.monitor_at(PointPx::new(
                    (self.region_px.left + self.region_px.right) / 2,
                    (self.region_px.top + self.region_px.bottom) / 2,
                ))
            })
            .copied();
        let work = mon_opt
            .map(|m| m.work_area_px)
            .unwrap_or_else(|| RectPx::new(0, 0, 1920, 1080));

        let (win_w_dip, win_h_dip, bar_top_dip) = match self.mode {
            SessionMode::Capturing => {
                let lay = self.build_bar_layout(0.0);
                self.preview_rect_dip = None;
                self.preview_img_rect_dip = None;
                (lay.width, BAR_HEIGHT, 0.0)
            }
            SessionMode::Preview => {
                let work_w_dip = work.width() as f32 / scale;
                let work_h_dip = work.height() as f32 / scale;
                let base_lay = self.build_bar_layout(0.0);
                let img_w_dip = self.region_px.width() as f32 / scale;
                let w_dip = base_lay
                    .width
                    .max(img_w_dip.clamp(360.0, (work_w_dip * 0.62).max(460.0)))
                    .min((work_w_dip - 32.0).max(420.0));
                let preview_h_dip = (work_h_dip * 0.62).clamp(280.0, 560.0);
                let pr = RectDip::new(
                    PREVIEW_PAD_DIP,
                    PREVIEW_HEADER_DIP,
                    w_dip - PREVIEW_PAD_DIP,
                    PREVIEW_HEADER_DIP + preview_h_dip,
                );
                self.preview_rect_dip = Some(pr);
                let bar_top = pr.bottom + 8.0;
                (w_dip, bar_top + BAR_HEIGHT + 4.0, bar_top)
            }
        };

        self.layout = self.build_bar_layout(bar_top_dip);
        let new_w = (win_w_dip * scale).round().max(120.0) as i32;
        let new_h = (win_h_dip * scale).round().max(36.0) as i32;

        if reposition || new_w != self.bar_size_px.0 || new_h != self.bar_size_px.1 {
            let mut nx = self.bar_pos.x;
            let mut ny = self.bar_pos.y;
            if reposition {
                if self.mode == SessionMode::Preview {
                    nx = work.left + (work.width() - new_w) / 2;
                    ny = work.top + (work.height() - new_h) / 2;
                } else {
                    let rc = clamp_floating_rect(
                        self.region_px,
                        new_w,
                        new_h,
                        (10.0 * scale).round() as i32,
                        work,
                    );
                    nx = rc.left;
                    ny = rc.top;
                }
            } else {
                let clamped = RectPx::new(nx, ny, nx + new_w, ny + new_h).clamp_within(work);
                nx = clamped.left;
                ny = clamped.top;
            }
            self.bar_pos = PointPx::new(nx, ny);
            self.bar_size_px = (new_w, new_h);
            unsafe {
                let _ = self
                    .bar_surface
                    .resize(new_w as u32, new_h as u32, self.dpi);
                let _ = SetWindowPos(
                    self.bar_hwnd,
                    None,
                    nx,
                    ny,
                    new_w,
                    new_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        BRIDGE.with(|cell| {
            if let Ok(mut g) = cell.try_borrow_mut() {
                if let Some(b) = g.as_mut() {
                    b.scale = scale;
                    b.layout = self.layout.clone();
                    b.preview_rect = self.preview_rect_dip;
                }
            }
        });
        self.need_render = true;
    }

    fn render_all(&mut self) {
        if self.need_render {
            self.need_render = false;
            unsafe {
                self.render_bar();
            }
        }
        if self.need_strip_render {
            self.need_strip_render = false;
            if self.mode == SessionMode::Capturing && self.strip_enabled {
                let scale = self.scale();
                if let Some(ref mut strip) = self.live_strip {
                    let thumb_w = ((STRIP_W_DIP - 20.0) * scale).round().max(80.0) as u32;
                    let thumb_h = (strip.height_px as f32
                        - (STRIP_HEADER_DIP + STRIP_FOOTER_DIP) * scale)
                        .round()
                        .max(80.0) as u32;
                    let anchor_top = self.last_grew_up;
                    let thumb = self.stitcher.lock().ok().and_then(|st| {
                        st.render_live_thumbnail_anchored(thumb_w, thumb_h, anchor_top)
                    });
                    unsafe {
                        strip.render(
                            &self.gpu,
                            thumb.as_ref(),
                            self.total_height,
                            self.frame_count,
                            anchor_top,
                        );
                    }
                }
            }
        }
    }

    unsafe fn render_bar(&mut self) {
        let scale = self.scale();
        let w = self.bar_size_px.0 as f32 / scale;
        let h = self.bar_size_px.1 as f32 / scale;
        let dc = self.bar_surface.dc.clone();
        dc.BeginDraw();
        dc.Clear(Some(&rgba(0, 0, 0, 0.0)));

        draw_lumina_panel(&dc, RectDip::new(0.0, 0.0, w, h), 12.0);

        // 预览模式顶部标题与可滚动/裁剪长图视口
        if self.mode == SessionMode::Preview {
            if let Some(pr) = self.preview_rect_dip {
                self.render_preview_area(&dc, pr, w);
            }
        }

        // 左侧统一 6 点拖拽手柄
        let grip_cy = self.layout.bar_top + BAR_HEIGHT * 0.5;
        draw_grip_dots(&dc, 6.5, grip_cy);

        for (idx, item) in self.layout.items.iter().enumerate() {
            let hovered = self.hovered_idx == Some(idx);
            match item.face {
                BarFace::Separator => {
                    let sx = (item.rc.left + item.rc.right) * 0.5;
                    if let Ok(b) = dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.14), None) {
                        dc.DrawLine(
                            D2D_POINT_2F {
                                x: sx,
                                y: item.rc.top + 7.0,
                            },
                            D2D_POINT_2F {
                                x: sx,
                                y: item.rc.bottom - 7.0,
                            },
                            &b,
                            1.0,
                            None,
                        );
                    }
                }
                BarFace::Status => {
                    let dot_col = if self.toast.is_some() {
                        rgba(16, 185, 129, 1.0)
                    } else {
                        match self.status_tone {
                            OutlineTone::Ready => rgba(37, 99, 235, 1.0),
                            OutlineTone::Appended => rgba(16, 185, 129, 1.0),
                            OutlineTone::Warning => rgba(239, 68, 68, 1.0),
                            OutlineTone::Paused => rgba(100, 116, 139, 0.90),
                        }
                    };
                    if let Ok(db) = dc.CreateSolidColorBrush(&dot_col, None) {
                        dc.FillEllipse(
                            &D2D1_ELLIPSE {
                                point: D2D_POINT_2F {
                                    x: item.rc.left + 8.0,
                                    y: (item.rc.top + item.rc.bottom) * 0.5,
                                },
                                radiusX: 3.6,
                                radiusY: 3.6,
                            },
                            &db,
                        );
                    }
                    let txt_col =
                        if self.status_tone == OutlineTone::Warning && self.toast.is_none() {
                            rgba(220, 38, 38, 0.96)
                        } else {
                            rgba(30, 41, 59, 0.92)
                        };
                    draw_text(
                        &dc,
                        &self.gpu,
                        RectDip::new(
                            item.rc.left + 16.0,
                            item.rc.top,
                            item.rc.right - 2.0,
                            item.rc.bottom,
                        ),
                        &item.label,
                        11.5,
                        DWRITE_FONT_WEIGHT_MEDIUM,
                        txt_col,
                        DWRITE_TEXT_ALIGNMENT_LEADING,
                    );
                }
                BarFace::Icon(icon) => {
                    draw_icon_toolbar_button(
                        &dc,
                        &self.gpu.d2d_factory,
                        &self.gpu.dwrite_factory,
                        item.rc,
                        icon,
                        item.active,
                        hovered,
                        false,
                        item.enabled,
                    );
                }
                BarFace::Chip => {
                    let ink = button_face(&dc, item.rc, item.active, hovered, false, item.enabled);
                    if !item.active && !hovered {
                        if let Ok(bd) = dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.12), None) {
                            dc.DrawRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: D2D_RECT_F {
                                        left: item.rc.left + 0.5,
                                        top: item.rc.top + 3.0,
                                        right: item.rc.right - 0.5,
                                        bottom: item.rc.bottom - 3.0,
                                    },
                                    radiusX: 6.0,
                                    radiusY: 6.0,
                                },
                                &bd,
                                0.8,
                                None,
                            );
                        }
                    }
                    draw_text(
                        &dc,
                        &self.gpu,
                        item.rc,
                        &item.label,
                        11.5,
                        DWRITE_FONT_WEIGHT_MEDIUM,
                        ink,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );
                }
                BarFace::PrimaryFinish => {
                    let ink = button_face(&dc, item.rc, false, hovered, true, item.enabled);
                    draw_text(
                        &dc,
                        &self.gpu,
                        item.rc,
                        &item.label,
                        12.0,
                        DWRITE_FONT_WEIGHT_SEMI_BOLD,
                        ink,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                    );
                }
            }
        }

        if dc.EndDraw(None, None).is_ok() {
            let _ = self.bar_surface.present(&self.gpu);
        }
    }

    unsafe fn render_preview_area(
        &mut self,
        dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
        pr: RectDip,
        win_w: f32,
    ) {
        let scale = self.scale();
        // 顶部标题与操作提示
        draw_text(
            dc,
            &self.gpu,
            RectDip::new(12.0, 4.0, win_w * 0.55, PREVIEW_HEADER_DIP),
            "长截图预览与上下裁剪",
            12.0,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            rgba(30, 41, 59, 0.94),
            DWRITE_TEXT_ALIGNMENT_LEADING,
        );
        draw_text(
            dc,
            &self.gpu,
            RectDip::new(win_w * 0.42, 4.0, win_w - 12.0, PREVIEW_HEADER_DIP),
            "滚轮浏览 · 拖动蓝线裁剪头尾",
            10.5,
            DWRITE_FONT_WEIGHT_NORMAL,
            rgba(100, 116, 139, 0.92),
            DWRITE_TEXT_ALIGNMENT_CENTER,
        );

        // 预览底槽
        if let (Ok(bg), Ok(bd)) = (
            dc.CreateSolidColorBrush(&rgba(241, 245, 249, 0.96), None),
            dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.12), None),
        ) {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: pr.left,
                    top: pr.top,
                    right: pr.right,
                    bottom: pr.bottom,
                },
                radiusX: 8.0,
                radiusY: 8.0,
            };
            dc.FillRoundedRectangle(&rr, &bg);
            dc.DrawRoundedRectangle(&rr, &bd, 1.0, None);
        }

        let content_area = RectDip::new(
            pr.left + 6.0,
            pr.top + 6.0,
            pr.right - 16.0,
            pr.bottom - 6.0,
        );
        let src_w = self.region_px.width().max(1) as f32;
        let src_h = self.total_height.max(1) as f32;

        // 按内容宽度等比适配，不把长图压成细条。
        let fit_scale = (content_area.width() / src_w).min(1.0);
        let disp_w = (src_w * fit_scale).max(40.0);
        let full_disp_h = src_h * fit_scale;
        let disp_h = full_disp_h.min(content_area.height());
        let visible_src_h = (disp_h / fit_scale).min(src_h);
        self.preview_visible_src_h = visible_src_h;
        let max_scroll = (src_h - visible_src_h).max(0.0);
        self.preview_scroll_src_y = self.preview_scroll_src_y.clamp(0.0, max_scroll);

        let img_left = content_area.left + (content_area.width() - disp_w) * 0.5;
        let img_top = content_area.top + (content_area.height() - disp_h) * 0.5;
        let ir = RectDip::new(img_left, img_top, img_left + disp_w, img_top + disp_h);
        self.preview_img_rect_dip = Some(ir);

        let out_w_px = (disp_w * scale).round().max(16.0) as u32;
        let out_h_px = (disp_h * scale).round().max(16.0) as u32;
        let view_img = self.stitcher.lock().ok().and_then(|st| {
            st.render_preview_viewport(out_w_px, out_h_px, self.preview_scroll_src_y, visible_src_h)
        });
        if let Some(img) = view_img {
            if let Ok(bmp) = SharedGpu::create_bitmap_bgra(dc, img.width, img.height, &img.pixels) {
                dc.DrawBitmap(
                    &bmp,
                    Some(&D2D_RECT_F {
                        left: ir.left,
                        top: ir.top,
                        right: ir.right,
                        bottom: ir.bottom,
                    }),
                    1.0,
                    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                    None,
                    None,
                );
            }
        }

        // 绘制上下裁剪遮罩与可拖拽蓝色裁剪线
        if let Some((ty, by)) = self.crop_line_ys_dip() {
            BRIDGE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(b) = g.as_mut() {
                        b.crop_top_y = Some(ty);
                        b.crop_bottom_y = Some(by);
                    }
                }
            });
            if let Ok(dim) = dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.42), None) {
                if ty > ir.top + 0.5 {
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: ir.left,
                            top: ir.top,
                            right: ir.right,
                            bottom: ty,
                        },
                        &dim,
                    );
                }
                if by < ir.bottom - 0.5 {
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: ir.left,
                            top: by,
                            right: ir.right,
                            bottom: ir.bottom,
                        },
                        &dim,
                    );
                }
            }
            if let (Ok(line_b), Ok(pill_b)) = (
                dc.CreateSolidColorBrush(&rgba(37, 99, 235, 0.95), None),
                dc.CreateSolidColorBrush(&rgba(255, 255, 255, 0.96), None),
            ) {
                for line_y in [ty, by] {
                    dc.DrawLine(
                        D2D_POINT_2F {
                            x: ir.left,
                            y: line_y,
                        },
                        D2D_POINT_2F {
                            x: ir.right,
                            y: line_y,
                        },
                        &line_b,
                        2.0,
                        None,
                    );
                    let cx = (ir.left + ir.right) * 0.5;
                    let handle = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: cx - 18.0,
                            top: line_y - 3.5,
                            right: cx + 18.0,
                            bottom: line_y + 3.5,
                        },
                        radiusX: 3.5,
                        radiusY: 3.5,
                    };
                    dc.FillRoundedRectangle(&handle, &line_b);
                    dc.DrawLine(
                        D2D_POINT_2F {
                            x: cx - 7.0,
                            y: line_y,
                        },
                        D2D_POINT_2F {
                            x: cx + 7.0,
                            y: line_y,
                        },
                        &pill_b,
                        1.2,
                        None,
                    );
                }
            }
        }

        // 右侧精致滚动条
        if max_scroll > 1.0 {
            let track_x = pr.right - 9.0;
            let track_top = pr.top + 8.0;
            let track_h = (pr.height() - 16.0).max(20.0);
            let thumb_h = ((visible_src_h / src_h) * track_h).clamp(24.0, track_h);
            let thumb_y =
                track_top + (self.preview_scroll_src_y / max_scroll) * (track_h - thumb_h);
            if let (Ok(tr), Ok(th)) = (
                dc.CreateSolidColorBrush(&rgba(15, 23, 42, 0.08), None),
                dc.CreateSolidColorBrush(&rgba(71, 85, 105, 0.55), None),
            ) {
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: track_x - 2.5,
                            top: track_top,
                            right: track_x + 2.5,
                            bottom: track_top + track_h,
                        },
                        radiusX: 2.5,
                        radiusY: 2.5,
                    },
                    &tr,
                );
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: track_x - 2.5,
                            top: thumb_y,
                            right: track_x + 2.5,
                            bottom: thumb_y + thumb_h,
                        },
                        radiusX: 2.5,
                        radiusY: 2.5,
                    },
                    &th,
                );
            }
        }
    }
}

impl Drop for ScrollSession {
    fn drop(&mut self) {
        self.worker_ctrl.stop.store(true, Ordering::Relaxed);
        self.jobs.next();
        self.unregister_capture_hotkeys();
        if let Some(h) = self.worker_handle.take() {
            let _ = h.join();
        }
        self.tip = None;
        self.live_strip = None;
        self.outline = None;
        BRIDGE.with(|cell| {
            if let Ok(mut g) = cell.try_borrow_mut() {
                *g = None;
            }
        });
        unsafe {
            let _ = KillTimer(self.bar_hwnd, TIMER_UI_REFRESH);
            let _ = DestroyWindow(self.bar_hwnd);
        }
        if let Ok(mut st) = self.stitcher.lock() {
            let _ = st.take_final();
        }
    }
}

/// 启动后台抓帧与拼接工作线程（复用 `RegionCapturer`，零 UI 阻塞）。
fn spawn_capture_worker(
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

fn wake_host(host_hwnd_raw: isize) {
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
fn adaptive_wheel_delta(region_h: i32, speed: AutoSpeed, scroll_up: bool) -> i16 {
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
fn wheel_params(pt: POINT) -> (WPARAM, LPARAM) {
    wheel_params_with_delta(pt, -120)
}

fn wheel_params_with_delta(pt: POINT, delta: i16) -> (WPARAM, LPARAM) {
    let xy = pt.x as u16 as u32 | ((pt.y as u16 as u32) << 16);
    (WPARAM((delta as u16 as usize) << 16), LPARAM(xy as isize))
}

/// 避开自身控制条/侧边条/边框窗口，寻找选区下真正属于外部应用的目标窗口与安全点。
unsafe fn find_external_scroll_target(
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

unsafe fn send_smart_auto_scroll(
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_text(
    dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    gpu: &SharedGpu,
    rc: RectDip,
    text: &str,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    color: D2D1_COLOR_F,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
) {
    let fam = to_wide_null("Microsoft YaHei UI");
    let loc = to_wide_null("zh-CN");
    if let (Ok(fmt), Ok(brush)) = (
        gpu.dwrite_factory.CreateTextFormat(
            PCWSTR(fam.as_ptr()),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            PCWSTR(loc.as_ptr()),
        ),
        dc.CreateSolidColorBrush(&color, None),
    ) {
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let wide: Vec<u16> = text.encode_utf16().collect();
        dc.DrawText(
            &wide,
            &fmt,
            &D2D_RECT_F {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            },
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn complete_ocr(
    n: usize,
    failed: usize,
    text: &str,
    copy: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    if failed != 0 {
        return Err(format!(
            "共 {n} 块，{failed} 块识别失败，点 OCR 可重试失败块"
        ));
    }
    if text.trim().is_empty() {
        return Err("未检测到文字".into());
    }
    copy(text)?;
    Ok(format!("✓ 已合并 {n} 块并复制 {} 字", text.chars().count()))
}

unsafe extern "system" fn strip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn outline_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let tone = BRIDGE.with(|c| {
                c.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|b| b.outline_tone))
                    .unwrap_or(OutlineTone::Ready)
            });
            let brush = CreateSolidBrush(tone.colorref());
            let _ = FillRect(hdc, &rc, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn scroll_bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 as u16) == (HTCLIENT as u16) => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            let cursor_id = BRIDGE.with(|c| {
                let Ok(g) = c.try_borrow() else {
                    return IDC_ARROW;
                };
                let Some(b) = g.as_ref() else {
                    return IDC_ARROW;
                };
                let x = pt.x as f32 / b.scale.max(1.0);
                let y = pt.y as f32 / b.scale.max(1.0);
                if let Some(pr) = b.preview_rect {
                    if pr.contains(x, y)
                        && x < pr.right - 14.0
                        && (b.crop_top_y.is_some_and(|ty| (y - ty).abs() <= 8.)
                            || b.crop_bottom_y.is_some_and(|by| (y - by).abs() <= 8.))
                    {
                        return IDC_SIZENS;
                    }
                }
                if let Some(idx) = b.layout.hit(x, y) {
                    if b.layout.items[idx].action.is_some() && b.layout.items[idx].enabled {
                        return IDC_HAND;
                    }
                }
                if y >= b.layout.bar_top && x < BAR_LEFT {
                    return IDC_SIZEALL;
                }
                IDC_ARROW
            });
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            push_ui_event(UiEvent::MouseMove(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            push_ui_event(UiEvent::MouseLeave);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = lparam.0 as i16 as i32;
            let y = (lparam.0 >> 16) as i16 as i32;
            push_ui_event(UiEvent::MouseDown(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            push_ui_event(UiEvent::MouseUp);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = (wparam.0 >> 16) as i16;
            push_ui_event(UiEvent::Wheel(delta));
            LRESULT(0)
        }
        WM_HOTKEY => {
            push_ui_event(UiEvent::Hotkey(wparam.0 as i32));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            push_ui_event(UiEvent::KeyDown(wparam.0 as u32));
            LRESULT(0)
        }
        WM_DPICHANGED => {
            if lparam.0 != 0 {
                let r = *(lparam.0 as *const RECT);
                push_ui_event(UiEvent::DpiChanged(r));
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UI_REFRESH => {
            push_ui_event(UiEvent::Tick);
            LRESULT(0)
        }
        WM_CLOSE => {
            push_ui_event(UiEvent::CloseRequested);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_coordinates_preserve_negative_monitor_offsets() {
        let (w, l) = wheel_params(POINT { x: -1234, y: -55 });
        assert_eq!((w.0 >> 16) as i16, -120);
        assert_eq!(w.0 as u16, 0);
        assert_eq!(l.0 as i16, -1234);
        assert_eq!((l.0 >> 16) as i16, -55);
    }

    #[test]
    fn incomplete_ocr_never_reports_success() {
        assert!(complete_ocr(3, 1, "partial", |_| panic!()).is_err());
        assert!(complete_ocr(2, 0, " ", |_| panic!()).is_err());
        assert!(complete_ocr(1, 0, "ok", |_| Err("busy".into())).is_err());
        assert!(complete_ocr(1, 0, "ok", |_| Ok(())).is_ok());
    }

    #[test]
    fn adaptive_wheel_scales_down_for_short_regions() {
        assert_eq!(adaptive_wheel_delta(240, AutoSpeed::Slow, false), -60);
        assert_eq!(adaptive_wheel_delta(240, AutoSpeed::Medium, false), -80);
        assert_eq!(adaptive_wheel_delta(600, AutoSpeed::Medium, false), -120);
        assert_eq!(adaptive_wheel_delta(1200, AutoSpeed::Fast, false), -180);
        assert_eq!(adaptive_wheel_delta(240, AutoSpeed::Slow, true), 60);
        assert_eq!(adaptive_wheel_delta(600, AutoSpeed::Medium, true), 120);
        assert_eq!(adaptive_wheel_delta(1200, AutoSpeed::Fast, true), 180);
    }

    #[test]
    fn default_long_filename_includes_timestamp_and_png_ext() {
        let name = default_long_capture_filename();
        assert!(name.starts_with("LumiPin_Long_"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), "LumiPin_Long_20261220_163000.png".len());
    }
}
