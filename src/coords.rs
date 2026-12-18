//! 虚拟桌面物理像素（VirtualScreenPx）与单屏逻辑像素（DIP）双坐标系换算与边界夹紧。

/// 虚拟桌面物理像素点（支持副屏负坐标）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PointPx {
    pub x: i32,
    pub y: i32,
}

impl PointPx {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// 虚拟桌面物理像素矩形（左闭右开：`left < right`, `top < bottom`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// 根据两点构造规范化矩形（保证 `left <= right` 且 `top <= bottom`）。
    pub fn from_points(a: PointPx, b: PointPx) -> Self {
        Self {
            left: a.x.min(b.x),
            top: a.y.min(b.y),
            right: a.x.max(b.x),
            bottom: a.y.max(b.y),
        }
    }

    pub const fn width(self) -> i32 {
        if self.right > self.left {
            self.right - self.left
        } else {
            0
        }
    }

    pub const fn height(self) -> i32 {
        if self.bottom > self.top {
            self.bottom - self.top
        } else {
            0
        }
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub const fn contains(self, p: PointPx) -> bool {
        p.x >= self.left && p.x < self.right && p.y >= self.top && p.y < self.bottom
    }

    /// 计算与另一矩形的交集。
    pub fn intersect(self, other: RectPx) -> RectPx {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if right <= left || bottom <= top {
            RectPx::default()
        } else {
            RectPx::new(left, top, right, bottom)
        }
    }

    /// 夹紧到边界矩形内（尽量维持宽高，若自身尺寸大于边界则裁切）。
    pub fn clamp_within(self, bounds: RectPx) -> RectPx {
        let bw = bounds.width();
        let bh = bounds.height();
        let w = self.width().min(bw);
        let h = self.height().min(bh);
        let max_l = bounds.right - w;
        let max_t = bounds.bottom - h;
        let left = self.left.clamp(bounds.left, max_l);
        let top = self.top.clamp(bounds.top, max_t);
        RectPx::new(left, top, left + w, top + h)
    }

    /// 平移矩形（保证不越出 `bounds`）。
    pub fn translate_clamped(self, dx: i32, dy: i32, bounds: RectPx) -> RectPx {
        let shifted = RectPx::new(
            self.left + dx,
            self.top + dy,
            self.right + dx,
            self.bottom + dy,
        );
        shifted.clamp_within(bounds)
    }
}

/// 逻辑像素矩形（DIP）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RectDip {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectDip {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

/// 单个显示器的物理像素边界、工作区及独立 DPI。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorInfo {
    pub bounds_px: RectPx,
    pub work_area_px: RectPx,
    pub dpi: u32,
    pub is_primary: bool,
}

impl MonitorInfo {
    /// 缩放倍率（例如 96 DPI -> 1.0，144 DPI -> 1.5）。
    pub fn scale_factor(self) -> f32 {
        self.dpi.max(96) as f32 / 96.0
    }

    /// 将虚拟桌面物理像素点换算为当前显示器窗口客户区内的逻辑像素（DIP）。
    pub fn virtual_px_to_local_dip(self, p: PointPx) -> (f32, f32) {
        let s = self.scale_factor();
        (
            (p.x - self.bounds_px.left) as f32 / s,
            (p.y - self.bounds_px.top) as f32 / s,
        )
    }

    /// 将当前显示器窗口客户区内的逻辑像素（DIP）换算回虚拟桌面物理像素点。
    pub fn local_dip_to_virtual_px(self, x_dip: f32, y_dip: f32) -> PointPx {
        let s = self.scale_factor();
        PointPx::new(
            self.bounds_px.left + (x_dip * s).round() as i32,
            self.bounds_px.top + (y_dip * s).round() as i32,
        )
    }

    /// 将虚拟桌面物理像素矩形换算为当前显示器窗口客户区内的逻辑像素矩形（DIP）。
    pub fn virtual_rect_to_local_dip(self, rect: RectPx) -> RectDip {
        let (l, t) = self.virtual_px_to_local_dip(PointPx::new(rect.left, rect.top));
        let (r, b) = self.virtual_px_to_local_dip(PointPx::new(rect.right, rect.bottom));
        RectDip::new(l, t, r, b)
    }
}

/// 虚拟桌面拓扑（支持多显示器及负坐标副屏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDesktop {
    pub bounds_px: RectPx,
    pub monitors: Vec<MonitorInfo>,
}

impl VirtualDesktop {
    pub fn from_monitors(monitors: Vec<MonitorInfo>) -> Self {
        if monitors.is_empty() {
            return Self {
                bounds_px: RectPx::default(),
                monitors,
            };
        }
        let mut left = i32::MAX;
        let mut top = i32::MAX;
        let mut right = i32::MIN;
        let mut bottom = i32::MIN;
        for m in &monitors {
            left = left.min(m.bounds_px.left);
            top = top.min(m.bounds_px.top);
            right = right.max(m.bounds_px.right);
            bottom = bottom.max(m.bounds_px.bottom);
        }
        Self {
            bounds_px: RectPx::new(left, top, right, bottom),
            monitors,
        }
    }

    /// 查找包含指定物理像素点的显示器，找不到则回退主屏或首屏。
    pub fn monitor_at(&self, p: PointPx) -> Option<&MonitorInfo> {
        self.monitors
            .iter()
            .find(|m| m.bounds_px.contains(p))
            .or_else(|| self.monitors.iter().find(|m| m.is_primary))
            .or_else(|| self.monitors.first())
    }

    /// 将虚拟桌面物理坐标转换为全虚拟屏快照位图中的局部 `(x, y)` 偏移（`>= 0`）。
    pub fn virtual_to_snapshot_offset(&self, p: PointPx) -> Option<(u32, u32)> {
        if !self.bounds_px.contains(p) {
            return None;
        }
        Some((
            (p.x - self.bounds_px.left) as u32,
            (p.y - self.bounds_px.top) as u32,
        ))
    }
}

/// 计算悬浮工具条/浮窗的最佳锚定位置（默认贴选区下方右对齐，空间不足则翻转上方或内侧并严格夹紧在屏幕内）。
pub fn clamp_floating_rect(
    selection_px: RectPx,
    panel_w_px: i32,
    panel_h_px: i32,
    gap_px: i32,
    monitor_bounds_px: RectPx,
) -> RectPx {
    let w = panel_w_px.min(monitor_bounds_px.width()).max(1);
    let h = panel_h_px.min(monitor_bounds_px.height()).max(1);

    // 水平默认与选区右对齐，再夹紧到显示器安全边界内。
    let raw_left = selection_px.right - w;
    let left = raw_left.clamp(monitor_bounds_px.left, monitor_bounds_px.right - w);

    // 垂直优先选区下方；不足则翻转至选区上方；两侧都不足（如全屏选区）则悬浮于选区底部内侧。
    let below_top = selection_px.bottom + gap_px;
    let above_top = selection_px.top - gap_px - h;
    let top = if below_top + h <= monitor_bounds_px.bottom {
        below_top
    } else if above_top >= monitor_bounds_px.top {
        above_top
    } else {
        (selection_px.bottom - gap_px - h)
            .clamp(monitor_bounds_px.top, monitor_bounds_px.bottom - h)
    };

    RectPx::new(left, top, left + w, top + h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_negative_secondary_monitor_and_mixed_dpi_mapping() {
        let left_100 = MonitorInfo {
            bounds_px: RectPx::new(-1920, 0, 0, 1080),
            work_area_px: RectPx::new(-1920, 0, 0, 1040),
            dpi: 96,
            is_primary: false,
        };
        let main_150 = MonitorInfo {
            bounds_px: RectPx::new(0, 0, 3840, 2160),
            work_area_px: RectPx::new(0, 0, 3840, 2100),
            dpi: 144,
            is_primary: true,
        };
        let desktop = VirtualDesktop::from_monitors(vec![left_100, main_150]);
        assert_eq!(desktop.bounds_px, RectPx::new(-1920, 0, 3840, 2160));

        assert_eq!(
            desktop.virtual_to_snapshot_offset(PointPx::new(-1000, 200)),
            Some((920, 200))
        );
        let (lx, ly) = left_100.virtual_px_to_local_dip(PointPx::new(-1000, 200));
        assert!((lx - 920.0).abs() < 0.01 && (ly - 200.0).abs() < 0.01);
        assert_eq!(
            left_100.local_dip_to_virtual_px(lx, ly),
            PointPx::new(-1000, 200)
        );

        let (mx, my) = main_150.virtual_px_to_local_dip(PointPx::new(300, 150));
        assert!((mx - 200.0).abs() < 0.01 && (my - 100.0).abs() < 0.01);
        assert_eq!(
            main_150.local_dip_to_virtual_px(mx, my),
            PointPx::new(300, 150)
        );
    }

    #[test]
    fn test_floating_toolbar_clamps_inside_negative_monitor_and_flips_on_bottom() {
        let mon = RectPx::new(-1920, 0, 0, 1080);
        let sel = RectPx::new(-1910, 980, -1700, 1075);
        let bar = clamp_floating_rect(sel, 420, 44, 8, mon);
        assert!(bar.left >= mon.left && bar.right <= mon.right);
        assert!(bar.top >= mon.top && bar.bottom <= mon.bottom);
        assert!(bar.bottom <= sel.top, "底边空间不足时应翻转到选区上方");

        let full = mon;
        let bar_full = clamp_floating_rect(full, 420, 44, 8, mon);
        assert!(bar_full.left >= mon.left && bar_full.right <= mon.right);
        assert!(bar_full.top >= mon.top && bar_full.bottom <= mon.bottom);
    }

    #[test]
    fn test_rect_normalization_and_clamped_translate() {
        let r = RectPx::from_points(PointPx::new(300, 400), PointPx::new(100, 150));
        assert_eq!(r, RectPx::new(100, 150, 300, 400));

        let bounds = RectPx::new(0, 0, 1000, 800);
        let moved = r.translate_clamped(900, 600, bounds);
        assert_eq!(moved, RectPx::new(800, 550, 1000, 800));
        assert_eq!(moved.width(), r.width());
        assert_eq!(moved.height(), r.height());
    }
}
