//! 拖动矢量标注时对齐同类边缘和中心，辅助线不参与导出。
use super::*;
#[derive(Default, Clone, Copy)]
pub(super) struct Guides {
    axes: [Option<f32>; 2],
}
impl Guides {
    pub(super) fn snap(
        &mut self,
        doc: &AnnotationDoc,
        id: u64,
        delta: (f32, f32),
        limit: f32,
    ) -> (f32, f32) {
        self.axes = [None; 2];
        let Some(item) = doc.get_item(id) else {
            return delta;
        };
        let excluded = |i: &crate::annotate::AnnotationItem| {
            AnnotationDoc::is_mask_item(i) || matches!(i.kind, AnnotationKind::EraserStroke { .. })
        };
        if limit <= 0. || excluded(item) {
            return delta;
        }
        let anchors = |item: &crate::annotate::AnnotationItem| {
            let (l, t, r, b) = AnnotationDoc::item_bounds(item);
            [[l, (l + r) * 0.5, r], [t, (t + b) * 0.5, b]]
        };
        let pos = anchors(item);
        let movement = [delta.0, delta.1];
        let mut correction = [0f32; 2];
        let mut best = [limit; 2];
        for other in doc.items.iter().filter(|i| i.id != id && !excluded(i)) {
            let target = anchors(other);
            for axis in 0..2 {
                for k in 0..3 {
                    let d = target[axis][k] - pos[axis][k] - movement[axis];
                    if d.abs() < best[axis] {
                        best[axis] = d.abs();
                        correction[axis] = d;
                        self.axes[axis] = Some(target[axis][k]);
                    }
                }
            }
        }
        (delta.0 + correction[0], delta.1 + correction[1])
    }

    pub(super) unsafe fn draw(
        self,
        dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
        w: f32,
        h: f32,
    ) {
        if self.axes == [None; 2] {
            return;
        }
        if let Ok(brush) = dc.CreateSolidColorBrush(&rgba(225, 45, 125, 0.93), None) {
            if let Some(x) = self.axes[0] {
                dc.DrawLine(
                    D2D_POINT_2F { x, y: 0. },
                    D2D_POINT_2F { x, y: h },
                    &brush,
                    1.,
                    None,
                );
            }
            if let Some(y) = self.axes[1] {
                dc.DrawLine(
                    D2D_POINT_2F { x: 0., y },
                    D2D_POINT_2F { x: w, y },
                    &brush,
                    1.,
                    None,
                );
            }
        }
    }
}
#[test]
fn nearest_guide_and_bypass() {
    let mut doc = AnnotationDoc::new();
    for x in [10., 60.] {
        doc.push_item(
            Default::default(),
            AnnotationKind::Ellipse {
                x0: x,
                y0: 20.,
                x1: x + 30.,
                y1: 50.,
            },
        );
    }
    let id = doc.items[1].id;
    let mut guides = Guides::default();
    assert_eq!(guides.snap(&doc, id, (-47., 2.), 5.), (-50., 0.));
    assert_eq!(guides.snap(&doc, id, (-47., 2.), 0.), (-47., 2.));
    assert_eq!(guides.axes, [None; 2]);
}
