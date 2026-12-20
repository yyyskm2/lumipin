//! 录制和回放共用一行工具位。布局以 DIP 表示，绘制、提示和命中都使用同一组矩形。
use super::{Action, TRACK};
use crate::{
    coords::RectDip,
    win::{
        gpu::{rgba, SharedGpu},
        toolbar::*,
        toolbar_icons::{draw_grip_dots, draw_toolbar_icon, ToolbarIcon as Icon},
    },
};
use windows::{
    core::w,
    Win32::Graphics::{
        Direct2D::{Common::*, *},
        DirectWrite::*,
    },
};

pub const PREVIEW_HEIGHT: i32 = 58;
pub const TRACK_MARGIN: i32 = 13;
pub const TRACK_Y: i32 = 10;
#[derive(Clone, Default, PartialEq)]
pub(super) struct View {
    pub title: String,
    pub detail: String,
    pub video: Option<(u32, u32)>,
    pub progress: u32,
    pub marks: Option<(u32, u32)>,
    pub small: bool,
    pub snapshot_visible: bool,
    pub compact: bool,
    pub mode: Mode,
}
#[derive(Clone, Default, PartialEq)]
pub(super) enum Mode {
    #[default]
    Finishing,
    Starting,
    Setup {
        fps: u32,
        hevc: Option<bool>,
        cursor: bool,
        sound: bool,
    },
    Live {
        paused: bool,
        audio: Option<bool>,
        disconnected: bool,
    },
    Preview {
        playing: Option<bool>,
        speed: f64,
        volume: Option<u8>,
        saved: bool,
        exporting: bool,
    },
}
#[derive(Clone, Copy, PartialEq)]
enum Face {
    Icon(Icon),
    Separator,
    Value,
    Start,
    Visibility,
    Size,
    Clock(bool),
    Text,
}
#[derive(Clone)]
pub(super) struct Item {
    pub rc: RectDip,
    pub action: Option<Action>,
    face: Face,
    label: String,
    pub tip: String,
    active: bool,
}
#[derive(Default)]
pub(super) struct Layout {
    pub items: Vec<Item>,
    x: f32,
    y: f32,
}
impl Layout {
    fn item(
        &mut self,
        width: f32,
        face: Face,
        action: Option<Action>,
        label: &str,
        tip: &str,
        active: bool,
    ) {
        self.items.push(Item {
            rc: RectDip::new(self.x, self.y, self.x + width, self.y + BUTTON),
            action,
            face,
            label: label.into(),
            tip: tip.into(),
            active,
        });
        self.x += width + GAP;
    }
    fn sep(&mut self) {
        self.item(SEPARATOR, Face::Separator, None, "", "", false)
    }
    fn icon(&mut self, icon: Icon, action: Action, tip: &str, active: bool) {
        self.item(BUTTON, Face::Icon(icon), Some(action), "", tip, active)
    }
    fn visibility(&mut self, visible: bool) {
        self.item(
            86.,
            Face::Visibility,
            Some(Action::ToggleSnapshotVisibility),
            if visible {
                "截图入画"
            } else {
                "截图隐藏"
            },
            if visible {
                "录入截图界面、画笔和箭头 · 点击改为隐藏"
            } else {
                "视频只显示下层画面 · 点击录入截图和标注"
            },
            visible,
        )
    }
    pub fn width(&self) -> f32 {
        self.x - GAP + RIGHT
    }
    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.items
            .iter()
            .position(|b| b.face != Face::Separator && b.rc.contains(x, y))
    }
    pub fn new(v: &View, width: f32) -> Self {
        use Action::*;
        let mut l = Self {
            x: LEFT,
            y: if v.video.is_some() {
                PREVIEW_HEIGHT as f32 - HEIGHT + PAD_Y
            } else {
                PAD_Y
            },
            ..Default::default()
        };
        match v.mode {
            Mode::Setup {
                fps,
                hevc,
                cursor,
                sound,
            } => {
                l.item(117., Face::Size, None, &v.title, &v.detail, false);
                l.sep();
                l.item(
                    64.,
                    Face::Value,
                    Some(Fps),
                    &format!("{fps} fps"),
                    "切换帧率上限",
                    false,
                );
                l.item(
                    62.,
                    Face::Value,
                    hevc.map(|_| Codec),
                    if hevc == Some(true) { "HEVC" } else { "H.264" },
                    if hevc.is_some() {
                        "切换视频编码 · H.264 / HEVC"
                    } else {
                        "当前使用 H.264 编码"
                    },
                    false,
                );
                l.sep();
                l.icon(
                    Icon::Pointer,
                    ToggleCursor,
                    if cursor {
                        "录制鼠标指针 · 已开启"
                    } else {
                        "录制鼠标指针 · 已关闭"
                    },
                    cursor,
                );
                l.icon(
                    if sound { Icon::Speaker } else { Icon::Muted },
                    ToggleAudio,
                    if sound {
                        "系统音已开启 · 包含其他应用和提示音"
                    } else {
                        "录制系统声音 · 已关闭"
                    },
                    sound,
                );
                l.visibility(v.snapshot_visible);
                l.sep();
                l.icon(Icon::Close, Close, "取消录屏  Esc", false);
                l.item(
                    96.,
                    Face::Start,
                    Some(Start),
                    "开始录制",
                    "开始录制  Enter · 经过选区的窗口和通知都会入画",
                    false,
                );
            }
            Mode::Live {
                paused,
                audio,
                disconnected,
            } => {
                l.item(91., Face::Clock(paused), None, &v.title, &v.detail, false);
                if !v.small {
                    l.sep();
                    l.icon(
                        Icon::Camera,
                        Snapshot,
                        if v.snapshot_visible {
                            "截图 · 截图与标注会录入视频"
                        } else {
                            "截图 · 截图与标注不入画"
                        },
                        false,
                    );
                    l.visibility(v.snapshot_visible);
                    l.sep();
                    if let Some(on) = audio {
                        l.icon(
                            if on && !disconnected {
                                Icon::Speaker
                            } else {
                                Icon::Muted
                            },
                            ToggleAudio,
                            if disconnected {
                                "音频设备断开，等待重新连接"
                            } else if on {
                                "静音系统声音"
                            } else {
                                "恢复系统声音"
                            },
                            false,
                        );
                    }
                    l.icon(
                        if paused { Icon::Play } else { Icon::Pause },
                        Pause,
                        if paused {
                            "继续录制  Space"
                        } else {
                            "暂停录制  Space"
                        },
                        false,
                    );
                    l.icon(Icon::Close, Close, "丢弃录屏…  Esc", false);
                }
                l.sep();
                l.icon(Icon::Stop, Stop, "停止并预览  Enter", false);
            }
            Mode::Starting | Mode::Finishing => {
                l.item(176., Face::Size, None, &v.title, &v.detail, false);
                if v.mode == Mode::Starting {
                    l.sep();
                    l.icon(Icon::Close, Close, "取消准备  Esc", false);
                }
            }
            Mode::Preview {
                playing,
                speed,
                volume,
                saved,
                exporting,
            } => {
                if exporting {
                    l.item(
                        (width - 162.).max(90.),
                        Face::Text,
                        None,
                        &v.title,
                        &v.detail,
                        false,
                    );
                    l.item(
                        90.,
                        Face::Value,
                        Some(CancelExport),
                        "取消导出",
                        "取消导出并保留原片",
                        false,
                    );
                    l.icon(Icon::Close, Close, "切换完成后关闭  Esc", false);
                    return l;
                }
                if let Some(playing) = playing {
                    l.icon(
                        if playing { Icon::Pause } else { Icon::Play },
                        Play,
                        if playing {
                            "暂停  Space"
                        } else {
                            "播放  Space"
                        },
                        false,
                    );
                    if let Some(vol) = volume {
                        l.icon(
                            if vol == 0 { Icon::Muted } else { Icon::Speaker },
                            Volume,
                            &format!("播放音量 {vol}% · 点击调节"),
                            false,
                        )
                    }
                    l.item(
                        43.,
                        Face::Value,
                        Some(Speed),
                        &format!("{speed}×"),
                        "切换播放速度",
                        false,
                    );
                }
                let actions = 4 + usize::from(saved);
                let remaining =
                    width - RIGHT - l.x - actions as f32 * (BUTTON + GAP) - SEPARATOR - 2. * GAP;
                l.item(
                    remaining.max(65.),
                    Face::Text,
                    None,
                    &v.title,
                    &v.detail,
                    false,
                );
                l.sep();
                if saved {
                    l.icon(Icon::DragFile, Drag, "拖出视频文件", false);
                }
                l.icon(
                    Icon::Download,
                    Save,
                    if v.marks.is_some() {
                        "另存选段  Ctrl+S"
                    } else {
                        "另存为  Ctrl+S"
                    },
                    false,
                );
                l.icon(Icon::Close, Close, "关闭预览  Esc", false);
                l.icon(
                    Icon::CopyConfirm,
                    Copy,
                    if v.marks.is_some() {
                        "保存并复制选段  Ctrl+C"
                    } else {
                        "保存并复制视频文件  Ctrl+C"
                    },
                    false,
                );
                l.icon(Icon::More, More, "更多 · 选段、GIF、缩放和置顶", false);
            }
        }
        l
    }
}

impl Canvas<'_> {
    unsafe fn label(
        &self,
        dc: &ID2D1DeviceContext,
        format: &IDWriteTextFormat,
        r: RectDip,
        s: &str,
        color: D2D1_COLOR_F,
    ) {
        if s.is_empty() {
            return;
        }
        if let Some(b) = self.pen(color) {
            dc.DrawText(
                &s.encode_utf16().collect::<Vec<_>>(),
                format,
                &D2D_RECT_F {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
                b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}
pub(super) struct Fonts {
    body: IDWriteTextFormat,
    strong: IDWriteTextFormat,
    pen: std::cell::OnceCell<ID2D1SolidColorBrush>,
}
impl Fonts {
    pub unsafe fn new(gpu: &SharedGpu) -> windows::core::Result<Self> {
        let format = |weight, size| -> windows::core::Result<_> {
            let f = gpu.dwrite_factory.CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )?;
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let ellipsis = gpu.dwrite_factory.CreateEllipsisTrimmingSign(&f)?;
            f.SetTrimming(
                &DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                },
                &ellipsis,
            )?;
            Ok(f)
        };
        Ok(Self {
            body: format(DWRITE_FONT_WEIGHT_NORMAL, 12.)?,
            strong: format(DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.5)?,
            pen: Default::default(),
        })
    }
}
pub(super) struct Canvas<'a> {
    pub gpu: &'a SharedGpu,
    pub dc: &'a ID2D1DeviceContext,
    pub fonts: &'a Fonts,
}
impl Canvas<'_> {
    unsafe fn pen(&self, color: D2D1_COLOR_F) -> Option<&ID2D1SolidColorBrush> {
        if self.fonts.pen.get().is_none() {
            self.fonts
                .pen
                .set(self.dc.CreateSolidColorBrush(&color, None).ok()?)
                .ok()?;
        }
        let pen = self.fonts.pen.get()?;
        pen.SetColor(&color);
        Some(pen)
    }
    unsafe fn dot(&self, x: f32, y: f32, r: f32, color: D2D1_COLOR_F) {
        if let Some(b) = self.pen(color) {
            self.dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x, y },
                    radiusX: r,
                    radiusY: r,
                },
                b,
            );
        }
    }
    unsafe fn line(&self, a: (f32, f32), b: (f32, f32), weight: f32, color: D2D1_COLOR_F) {
        if let Some(brush) = self.pen(color) {
            self.dc.DrawLine(
                D2D_POINT_2F { x: a.0, y: a.1 },
                D2D_POINT_2F { x: b.0, y: b.1 },
                brush,
                weight,
                None,
            );
        }
    }
    unsafe fn icon(&self, icon: Icon, r: RectDip, color: D2D1_COLOR_F) {
        draw_toolbar_icon(
            self.dc,
            &self.gpu.d2d_factory,
            &self.gpu.dwrite_factory,
            icon,
            r,
            color,
            false,
        );
    }
    pub unsafe fn draw(&self, v: &View, l: &Layout, w: f32, h: f32, hot: Option<usize>) {
        let dc = self.dc;
        let dark = rgba(30, 41, 59, 0.96);
        let gray = rgba(71, 85, 105, 1.);
        let blue = rgba(37, 99, 235, 1.);
        let red = rgba(225, 53, 64, 1.);
        let green = rgba(5, 150, 105, 1.);
        if v.video.is_some() {
            dc.Clear(Some(&rgba(250, 251, 253, 1.)));
            let y = TRACK_Y as f32;
            let x = |p: u32| {
                TRACK_MARGIN as f32 + (w - 2. * TRACK_MARGIN as f32) * p as f32 / TRACK as f32
            };
            self.line((x(0), y), (x(TRACK), y), 3., rgba(203, 213, 225, 1.));
            self.line((x(0), y), (x(v.progress), y), 3., blue);
            if let Some((a, b)) = v.marks {
                self.line((x(a), y), (x(b), y), 3., green);
                for t in [a, b] {
                    self.line((x(t), y - 6.), (x(t), y + 6.), 5., green);
                }
            }
            self.dot(x(v.progress), y, 4.5, blue);
            self.dot(x(v.progress), y, 2., rgba(255, 255, 255, 1.));
        } else {
            dc.Clear(Some(&rgba(0, 0, 0, 0.)));
            draw_lumina_panel(dc, RectDip::new(0.5, 0.5, w - 0.5, h - 0.5), 10.);
        }
        draw_grip_dots(dc, 8., l.y + BUTTON / 2.);
        for (i, b) in l.items.iter().enumerate() {
            let r = b.rc;
            let hovered = hot == Some(i) && b.action.is_some();
            let cy = r.top + BUTTON / 2.;
            match b.face {
                Face::Separator => self.line(
                    (r.left + 5., cy - 10.),
                    (r.left + 5., cy + 10.),
                    1.,
                    rgba(15, 23, 42, 0.12),
                ),
                Face::Icon(Icon::Stop) => {
                    button_face(dc, r, false, hovered, false, true);
                    self.icon(Icon::Stop, r, red);
                }
                Face::Icon(icon) => draw_icon_toolbar_button(
                    dc,
                    &self.gpu.d2d_factory,
                    &self.gpu.dwrite_factory,
                    r,
                    icon,
                    b.active,
                    hovered,
                    icon == Icon::CopyConfirm,
                    true,
                ),
                Face::Value => {
                    let ink = button_face(dc, r, false, hovered, false, b.action.is_some());
                    let arrow = matches!(b.action, Some(Action::Fps | Action::Codec));
                    let mut range = r;
                    if arrow {
                        range.right -= 12.;
                        let x = r.right - 9.;
                        self.line((x - 3., cy - 1.5), (x, cy + 1.5), 1.4, gray);
                        self.line((x, cy + 1.5), (x + 3., cy - 1.5), 1.4, gray);
                    }
                    self.label(
                        dc,
                        &self.fonts.body,
                        range,
                        &b.label,
                        if b.action.is_some() { ink } else { gray },
                    );
                }
                Face::Visibility => {
                    let ink = button_face(dc, r, b.active, hovered, false, true);
                    let x = r.left + 15.;
                    for side in [-1., 1.] {
                        let mut prev = (x - 8., cy);
                        for k in 1..=8 {
                            let u = k as f32 / 4. - 1.;
                            let next = (x + 8. * u, cy + side * 5. * (1. - u * u));
                            self.line(prev, next, 1.55, ink);
                            prev = next;
                        }
                    }
                    self.dot(x, cy, 2.45, ink);
                    if !b.active {
                        self.line((x - 7., cy - 7.), (x + 7., cy + 7.), 1.8, ink);
                    }
                    self.label(
                        dc,
                        &self.fonts.body,
                        RectDip {
                            left: r.left + 26.,
                            right: r.right - 4.,
                            ..r
                        },
                        &b.label,
                        ink,
                    );
                }
                Face::Start => {
                    let ink = button_face(dc, r, false, hovered, true, true);
                    self.dot(r.left + 17., cy, 5., ink);
                    self.label(
                        dc,
                        &self.fonts.strong,
                        RectDip {
                            left: r.left + 22.,
                            right: r.right - 4.,
                            ..r
                        },
                        &b.label,
                        ink,
                    );
                }
                Face::Size => {
                    self.icon(
                        Icon::Record,
                        RectDip {
                            right: r.left + 26.,
                            ..r
                        },
                        gray,
                    );
                    self.label(
                        dc,
                        &self.fonts.strong,
                        RectDip {
                            left: r.left + 24.,
                            ..r
                        },
                        &b.label,
                        dark,
                    );
                }
                Face::Clock(paused) => {
                    if paused {
                        self.icon(
                            Icon::Pause,
                            RectDip {
                                right: r.left + 22.,
                                ..r
                            },
                            rgba(217, 119, 6, 1.),
                        );
                    } else {
                        self.dot(r.left + 11., cy, 7.5, rgba(225, 53, 64, 0.12));
                        self.dot(r.left + 11., cy, 4.5, red);
                    }
                    self.label(
                        dc,
                        &self.fonts.strong,
                        RectDip {
                            left: r.left + 21.,
                            ..r
                        },
                        &b.label,
                        dark,
                    );
                }
                Face::Text => self.label(
                    dc,
                    &self.fonts.body,
                    r,
                    &b.label,
                    if v.marks.is_some() { green } else { gray },
                ),
            }
        }
    }
}

#[cfg(test)]
#[path = "bar_tests.rs"]
mod tests;
