//! 截屏交互状态机（悬停智能吸附、框选、8 控点缩放、1px 微调、右键回退与取色，对齐 PixPin）。

use crate::capture::detect::{
    hit_test_window_entry, hit_test_window_rect, normalize_candidate_hierarchy, WindowRect,
};
use crate::capture::ColorFormat;
use crate::coords::{PointPx, RectPx, VirtualDesktop};
use std::collections::HashMap;

/// 截屏会话阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePhase {
    HoverDetect,
    DraggingNew,
    Selected,
    MovingSelection,
    ResizingSelection(SelectionHandle),
}

/// 选区 8 个拖拽缩放控点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

/// 状态机对外语义指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureAction {
    None,
    Repaint,
    CopyColorText(String),
    CopySelectionImage,
    PinSelection,
    SaveSelection,
    CancelSession,
}

/// 纯逻辑截屏交互状态机。
#[derive(Debug, Clone)]
pub struct CaptureSession {
    pub desktop: VirtualDesktop,
    pub window_rects: Vec<WindowRect>,
    pub phase: CapturePhase,
    pub cursor_px: PointPx,
    pub hover_candidates: Vec<RectPx>,
    pub hover_depth_idx: usize,
    pub selection_px: Option<RectPx>,
    pub drag_origin_px: PointPx,
    pub drag_initial_rect: RectPx,
    pub color_format: ColorFormat,
    pub has_annotations: bool,
    pub recent_selections: Vec<RectPx>,
    pub history_cursor: Option<usize>,
    /// 按真实窗口句柄持久化缓存的后台批量 UIA 细粒度子控件树（窗口内任意移动 0ms 本地命中、永不闪烁）。
    pub window_uia_trees: HashMap<isize, Vec<RectPx>>,
    /// 上一次向后台发起深钻的 `(hwnd, cursor_pt)`，防止微移 1px 频繁重复触发钻取。
    last_drill_probe: Option<(isize, PointPx)>,
}

impl CaptureSession {
    pub fn new(desktop: VirtualDesktop, window_rects: Vec<WindowRect>) -> Self {
        Self {
            desktop,
            window_rects,
            phase: CapturePhase::HoverDetect,
            cursor_px: PointPx::default(),
            hover_candidates: Vec::new(),
            hover_depth_idx: 0,
            selection_px: None,
            drag_origin_px: PointPx::default(),
            drag_initial_rect: RectPx::default(),
            color_format: ColorFormat::Hex,
            has_annotations: false,
            recent_selections: Vec::new(),
            history_cursor: None,
            window_uia_trees: HashMap::new(),
            last_drill_probe: None,
        }
    }

    /// 当前待显示的自动吸附预览框。
    pub fn current_hover_rect(&self) -> Option<RectPx> {
        self.hover_candidates.get(self.hover_depth_idx).copied()
    }

    /// 返回当前光标命中的最顶层真实桌面窗口 `(hwnd_raw, rect_px)`（用于按需触发后台 UIA 树抓取）。
    pub fn current_hover_window(&self) -> Option<(isize, RectPx)> {
        hit_test_window_entry(&self.window_rects, self.cursor_px).map(|w| (w.hwnd_raw, w.rect_px))
    }

    /// 判断当前悬停位置是否需要向后台发起一次轻量 UIA 钻取（已命中精细缓存控件或移动不足 18px 时返回 false，彻底消抖）。
    pub fn should_request_uia_drill(&mut self, hwnd_raw: isize, pt: PointPx) -> bool {
        let has_tree = self.window_uia_trees.contains_key(&hwnd_raw);
        if !has_tree {
            self.last_drill_probe = Some((hwnd_raw, pt));
            return true;
        }
        // 若当前光标已稳定落在较精细的缓存控件内，直接 0ms 本地命中，不再重复跨进程查询。
        let already_fine = self
            .current_hover_rect()
            .is_some_and(|r| r.width() <= 240 && r.height() <= 160);
        if already_fine {
            return false;
        }
        let moved_enough = self.last_drill_probe.is_none_or(|(lh, lpt)| {
            lh != hwnd_raw || (pt.x - lpt.x).abs().max((pt.y - lpt.y).abs()) >= 18
        });
        if moved_enough {
            self.last_drill_probe = Some((hwnd_raw, pt));
            true
        } else {
            false
        }
    }

    fn refresh_hover_from_windows(&mut self, pt: PointPx, as_result: bool) {
        let before = self.hover_candidates.first().copied();
        let picked = (self.hover_depth_idx > 0)
            .then(|| self.current_hover_rect())
            .flatten();
        let mut rects = Vec::new();
        if let Some(win) = hit_test_window_entry(&self.window_rects, pt) {
            for &cr in &win.child_rects {
                if cr.contains(pt) {
                    rects.push(cr);
                }
            }
            if let Some(uia_list) = self.window_uia_trees.get(&win.hwnd_raw) {
                for &ur in uia_list {
                    if ur.contains(pt) {
                        rects.push(ur);
                    }
                }
            }
            rects.push(win.rect_px);
        }
        if let Some(mon) = self.desktop.monitor_at(pt) {
            rects.push(mon.bounds_px);
        }
        self.hover_candidates = normalize_candidate_hierarchy(rects, self.desktop.bounds_px);
        let picked =
            picked.filter(|_| as_result || self.hover_candidates.first().copied() == before);
        self.hover_depth_idx = picked
            .and_then(|r| self.hover_candidates.iter().position(|v| *v == r))
            .unwrap_or(0);
    }

    /// 增量合并某真实窗口的 UIA 子控件树缓存；若当前正悬停于该窗口上则即时刷新吸附框。
    pub fn apply_window_uia_tree(&mut self, hwnd_raw: isize, rects: Vec<RectPx>) {
        let entry = self.window_uia_trees.entry(hwnd_raw).or_default();
        for r in rects {
            if !entry.contains(&r) && entry.len() < 1600 {
                entry.push(r);
            }
        }
        if self.phase == CapturePhase::HoverDetect
            && self
                .current_hover_window()
                .is_some_and(|(h, _)| h == hwnd_raw)
        {
            self.refresh_hover_from_windows(self.cursor_px, true);
        }
    }

    /// 更新光标位置并驱动悬停吸附 / 框选 / 平移 / 缩放。
    pub fn on_mouse_move(&mut self, pt: PointPx) -> CaptureAction {
        self.cursor_px = pt;
        match self.phase {
            CapturePhase::HoverDetect => {
                self.refresh_hover_from_windows(pt, false);
                CaptureAction::Repaint
            }
            CapturePhase::DraggingNew => {
                let r =
                    RectPx::from_points(self.drag_origin_px, pt).intersect(self.desktop.bounds_px);
                self.selection_px = if r.is_empty() { None } else { Some(r) };
                CaptureAction::Repaint
            }
            CapturePhase::MovingSelection => {
                let dx = pt.x - self.drag_origin_px.x;
                let dy = pt.y - self.drag_origin_px.y;
                self.selection_px = Some(self.drag_initial_rect.translate_clamped(
                    dx,
                    dy,
                    self.desktop.bounds_px,
                ));
                CaptureAction::Repaint
            }
            CapturePhase::ResizingSelection(handle) => {
                let mut r = self.drag_initial_rect;
                let dx = pt.x - self.drag_origin_px.x;
                let dy = pt.y - self.drag_origin_px.y;
                match handle {
                    SelectionHandle::TopLeft => {
                        r.left += dx;
                        r.top += dy;
                    }
                    SelectionHandle::Top => r.top += dy,
                    SelectionHandle::TopRight => {
                        r.right += dx;
                        r.top += dy;
                    }
                    SelectionHandle::Right => r.right += dx,
                    SelectionHandle::BottomRight => {
                        r.right += dx;
                        r.bottom += dy;
                    }
                    SelectionHandle::Bottom => r.bottom += dy,
                    SelectionHandle::BottomLeft => {
                        r.left += dx;
                        r.bottom += dy;
                    }
                    SelectionHandle::Left => r.left += dx,
                }
                let norm = RectPx::from_points(
                    PointPx::new(r.left, r.top),
                    PointPx::new(r.right, r.bottom),
                )
                .intersect(self.desktop.bounds_px);
                if norm.width() >= 2 && norm.height() >= 2 {
                    self.selection_px = Some(norm);
                }
                CaptureAction::Repaint
            }
            CapturePhase::Selected => CaptureAction::None,
        }
    }

    /// 注入异步 UIA 控件层级候选框（自动与当前窗口框及屏幕框合并去重）。
    pub fn apply_uia_candidates(&mut self, mut rects: Vec<RectPx>) {
        if self.phase != CapturePhase::HoverDetect {
            return;
        }
        if let Some(win_rc) = hit_test_window_rect(&self.window_rects, self.cursor_px) {
            rects.push(win_rc);
        }
        if let Some(mon) = self.desktop.monitor_at(self.cursor_px) {
            rects.push(mon.bounds_px);
        }
        self.hover_candidates = normalize_candidate_hierarchy(rects, self.desktop.bounds_px);
        if self.hover_depth_idx >= self.hover_candidates.len() {
            self.hover_depth_idx = 0;
        }
    }

    /// 滚轮或 `Tab` 切换当前悬停吸附的父子层级。
    pub fn cycle_hover_depth(&mut self, delta: i32) -> CaptureAction {
        if self.phase != CapturePhase::HoverDetect || self.hover_candidates.is_empty() {
            return CaptureAction::None;
        }
        let len = self.hover_candidates.len() as i32;
        let next = (self.hover_depth_idx as i32 + delta).rem_euclid(len) as usize;
        self.hover_depth_idx = next;
        CaptureAction::Repaint
    }

    /// 鼠标左键按下（开始框选、平移或拖拽控点）。
    pub fn on_left_down(&mut self, pt: PointPx, handle_radius_px: i32) -> CaptureAction {
        self.cursor_px = pt;
        match self.phase {
            CapturePhase::HoverDetect => {
                self.drag_origin_px = pt;
                self.phase = CapturePhase::DraggingNew;
                CaptureAction::Repaint
            }
            CapturePhase::Selected => {
                if let Some(handle) = self.hit_test_handle(pt, handle_radius_px) {
                    if let Some(sel) = self.selection_px {
                        self.drag_origin_px = pt;
                        self.drag_initial_rect = sel;
                        self.phase = CapturePhase::ResizingSelection(handle);
                        return CaptureAction::Repaint;
                    }
                }
                if let Some(sel) = self.selection_px {
                    if sel.contains(pt) {
                        self.drag_origin_px = pt;
                        self.drag_initial_rect = sel;
                        self.phase = CapturePhase::MovingSelection;
                        return CaptureAction::Repaint;
                    }
                }
                // 在选区外重新拖拽框选
                self.drag_origin_px = pt;
                self.selection_px = None;
                self.phase = CapturePhase::DraggingNew;
                CaptureAction::Repaint
            }
            _ => CaptureAction::None,
        }
    }

    /// 鼠标左键抬起（单击锁定悬停吸附框或结束拖拽框选）。
    pub fn on_left_up(&mut self, pt: PointPx) -> CaptureAction {
        self.cursor_px = pt;
        match self.phase {
            CapturePhase::DraggingNew => {
                let dragged =
                    RectPx::from_points(self.drag_origin_px, pt).intersect(self.desktop.bounds_px);
                if dragged.width() >= 4 && dragged.height() >= 4 {
                    self.selection_px = Some(dragged);
                    self.phase = CapturePhase::Selected;
                } else if let Some(hover) = self.current_hover_rect() {
                    self.selection_px = Some(hover);
                    self.phase = CapturePhase::Selected;
                } else {
                    self.selection_px = None;
                    self.phase = CapturePhase::HoverDetect;
                }
                CaptureAction::Repaint
            }
            CapturePhase::MovingSelection | CapturePhase::ResizingSelection(_) => {
                self.phase = CapturePhase::Selected;
                CaptureAction::Repaint
            }
            _ => CaptureAction::None,
        }
    }

    /// 右键动作（对齐 PixPin：有选区且无标注则回退重选；无选区则直接退出截屏）。
    pub fn on_right_click(&mut self) -> CaptureAction {
        if self.selection_px.is_some() && !self.has_annotations {
            self.selection_px = None;
            self.phase = CapturePhase::HoverDetect;
            self.refresh_hover_from_windows(self.cursor_px, true);
            CaptureAction::Repaint
        } else if self.selection_px.is_none() {
            CaptureAction::CancelSession
        } else {
            CaptureAction::None
        }
    }

    /// 方向键 1px 微调选区（不按 Shift 平移，按 Shift 扩大/缩小右下边界）。
    pub fn nudge_selection(&mut self, dx: i32, dy: i32, resize_edge: bool) -> CaptureAction {
        let Some(mut sel) = self.selection_px else {
            return CaptureAction::None;
        };
        if sel.width() < 2
            || sel.height() < 2
            || sel.left + 2 > self.desktop.bounds_px.right
            || sel.top + 2 > self.desktop.bounds_px.bottom
        {
            return CaptureAction::None;
        }
        if resize_edge {
            sel.right = (sel.right + dx).clamp(sel.left + 2, self.desktop.bounds_px.right);
            sel.bottom = (sel.bottom + dy).clamp(sel.top + 2, self.desktop.bounds_px.bottom);
            self.selection_px = Some(sel);
        } else {
            self.selection_px = Some(sel.translate_clamped(dx, dy, self.desktop.bounds_px));
        }
        CaptureAction::Repaint
    }

    /// `Ctrl+A` 全选当前光标所在显示器。
    pub fn select_current_monitor(&mut self) -> CaptureAction {
        if let Some(mon) = self.desktop.monitor_at(self.cursor_px) {
            self.selection_px = Some(mon.bounds_px);
            self.phase = CapturePhase::Selected;
            CaptureAction::Repaint
        } else {
            CaptureAction::None
        }
    }

    /// 历史选区回溯（`,` 向前 / `.` 向后）。
    pub fn step_selection_history(&mut self, delta: isize) -> CaptureAction {
        if self.recent_selections.is_empty() {
            return CaptureAction::None;
        }
        let len = self.recent_selections.len() as isize;
        let next = match self.history_cursor {
            Some(cur) => (cur as isize + delta).clamp(0, len - 1) as usize,
            None => (len - 1) as usize,
        };
        self.history_cursor = Some(next);
        let rc = self.recent_selections[next].intersect(self.desktop.bounds_px);
        if rc.width() >= 2 && rc.height() >= 2 {
            self.selection_px = Some(rc);
            self.phase = CapturePhase::Selected;
            return CaptureAction::Repaint;
        }
        CaptureAction::None
    }

    /// 命中测试选区 4 个角点与 4 条整边（角点优先，整条边框任意位置皆可拖拽缩放）。
    pub fn hit_test_handle(&self, pt: PointPx, radius_px: i32) -> Option<SelectionHandle> {
        let sel = self.selection_px?;
        let r = radius_px.max(1);
        let corner_r = r.max(6);
        // 1. 优先命中 4 个角点
        let corners = [
            (SelectionHandle::TopLeft, PointPx::new(sel.left, sel.top)),
            (SelectionHandle::TopRight, PointPx::new(sel.right, sel.top)),
            (
                SelectionHandle::BottomRight,
                PointPx::new(sel.right, sel.bottom),
            ),
            (
                SelectionHandle::BottomLeft,
                PointPx::new(sel.left, sel.bottom),
            ),
        ];
        for (kind, hp) in corners {
            if (pt.x - hp.x).abs() <= corner_r && (pt.y - hp.y).abs() <= corner_r {
                return Some(kind);
            }
        }
        // 2. 命中 4 条整边任意位置
        if (pt.y - sel.top).abs() <= r && pt.x >= sel.left - r && pt.x <= sel.right + r {
            return Some(SelectionHandle::Top);
        }
        if (pt.y - sel.bottom).abs() <= r && pt.x >= sel.left - r && pt.x <= sel.right + r {
            return Some(SelectionHandle::Bottom);
        }
        if (pt.x - sel.left).abs() <= r && pt.y >= sel.top - r && pt.y <= sel.bottom + r {
            return Some(SelectionHandle::Left);
        }
        if (pt.x - sel.right).abs() <= r && pt.y >= sel.top - r && pt.y <= sel.bottom + r {
            return Some(SelectionHandle::Right);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coords::MonitorInfo;

    fn make_session() -> CaptureSession {
        let mon = MonitorInfo {
            bounds_px: RectPx::new(0, 0, 1920, 1080),
            work_area_px: RectPx::new(0, 0, 1920, 1040),
            dpi: 96,
            is_primary: true,
        };
        let desktop = VirtualDesktop::from_monitors(vec![mon]);
        let wins = vec![WindowRect {
            hwnd_raw: 1,
            rect_px: RectPx::new(100, 100, 600, 500),
            title: "Win".to_string(),
            child_rects: Vec::new(),
        }];
        CaptureSession::new(desktop, wins)
    }

    #[test]
    fn test_click_locks_hover_rect_and_right_click_resets_then_cancels() {
        let mut s = make_session();
        s.on_mouse_move(PointPx::new(200, 200));
        assert_eq!(
            s.current_hover_rect(),
            Some(RectPx::new(100, 100, 600, 500))
        );

        s.on_left_down(PointPx::new(200, 200), 8);
        s.on_left_up(PointPx::new(200, 200));
        assert_eq!(s.phase, CapturePhase::Selected);
        assert_eq!(s.selection_px, Some(RectPx::new(100, 100, 600, 500)));

        assert_eq!(s.on_right_click(), CaptureAction::Repaint);
        assert_eq!(s.phase, CapturePhase::HoverDetect);
        assert_eq!(s.selection_px, None);

        assert_eq!(s.on_right_click(), CaptureAction::CancelSession);
    }

    #[test]
    fn test_drag_select_nudge_and_resize_handle() {
        let mut s = make_session();
        s.on_left_down(PointPx::new(50, 50), 8);
        s.on_mouse_move(PointPx::new(250, 180));
        s.on_left_up(PointPx::new(250, 180));
        assert_eq!(s.selection_px, Some(RectPx::new(50, 50, 250, 180)));

        s.nudge_selection(1, -2, false);
        assert_eq!(s.selection_px, Some(RectPx::new(51, 48, 251, 178)));

        s.nudge_selection(5, 3, true);
        assert_eq!(s.selection_px, Some(RectPx::new(51, 48, 256, 181)));

        assert_eq!(
            s.hit_test_handle(PointPx::new(256, 181), 8),
            Some(SelectionHandle::BottomRight)
        );
        s.on_left_down(PointPx::new(256, 181), 8);
        s.on_mouse_move(PointPx::new(300, 220));
        s.on_left_up(PointPx::new(300, 220));
        assert_eq!(s.selection_px, Some(RectPx::new(51, 48, 300, 220)));
    }

    #[test]
    fn test_uia_hierarchy_and_ctrl_a_monitor_select() {
        let mut s = make_session();
        s.on_mouse_move(PointPx::new(200, 200));
        s.apply_uia_candidates(vec![RectPx::new(180, 180, 240, 220)]);
        assert_eq!(
            s.current_hover_rect(),
            Some(RectPx::new(180, 180, 240, 220))
        );
        s.cycle_hover_depth(1);
        assert_eq!(
            s.current_hover_rect(),
            Some(RectPx::new(100, 100, 600, 500))
        );

        s.select_current_monitor();
        assert_eq!(s.selection_px, Some(RectPx::new(0, 0, 1920, 1080)));
    }

    #[test]
    fn test_cached_window_uia_tree_instant_child_hit_without_ipc() {
        let mut s = make_session();
        s.apply_window_uia_tree(
            1,
            vec![
                RectPx::new(120, 120, 200, 160), // 按钮 A
                RectPx::new(260, 120, 360, 160), // 按钮 B
                RectPx::new(110, 110, 580, 180), // 工具栏容器
            ],
        );
        s.on_mouse_move(PointPx::new(150, 140));
        assert_eq!(
            s.current_hover_rect(),
            Some(RectPx::new(120, 120, 200, 160))
        );
        s.cycle_hover_depth(1);
        assert_eq!(
            s.current_hover_rect(),
            Some(RectPx::new(110, 110, 580, 180))
        );

        // 瞬间滑动到按钮 B 内部任意多点：零 IPC、绝不闪烁消失
        for pt in [
            PointPx::new(265, 125),
            PointPx::new(300, 140),
            PointPx::new(355, 155),
        ] {
            s.on_mouse_move(pt);
            assert_eq!(
                s.current_hover_rect(),
                Some(RectPx::new(260, 120, 360, 160))
            );
            assert!(
                !s.should_request_uia_drill(1, pt),
                "已稳定命中精细控件时不应反复发后台钻取"
            );
        }
        // 移出按钮到窗口大空白区超过 18px 才会按需触发一次新钻取
        s.on_mouse_move(PointPx::new(450, 350));
        assert!(s.should_request_uia_drill(1, PointPx::new(450, 350)));
        assert!(!s.should_request_uia_drill(1, PointPx::new(455, 355)));
    }

    #[test]
    fn test_hit_test_handle_supports_full_edges_and_corner_priority() {
        let mut s = make_session();
        s.selection_px = Some(RectPx::new(100, 100, 500, 400));
        s.phase = CapturePhase::Selected;

        // 四条边非中点位置均可命中
        assert_eq!(
            s.hit_test_handle(PointPx::new(160, 102), 8),
            Some(SelectionHandle::Top)
        );
        assert_eq!(
            s.hit_test_handle(PointPx::new(420, 398), 8),
            Some(SelectionHandle::Bottom)
        );
        assert_eq!(
            s.hit_test_handle(PointPx::new(103, 330), 8),
            Some(SelectionHandle::Left)
        );
        assert_eq!(
            s.hit_test_handle(PointPx::new(497, 150), 8),
            Some(SelectionHandle::Right)
        );
        // 四角优先于边
        assert_eq!(
            s.hit_test_handle(PointPx::new(103, 103), 8),
            Some(SelectionHandle::TopLeft)
        );
        assert_eq!(
            s.hit_test_handle(PointPx::new(498, 397), 8),
            Some(SelectionHandle::BottomRight)
        );
        // 选区内部不误判为边框
        assert_eq!(s.hit_test_handle(PointPx::new(300, 250), 8), None);
    }
}
