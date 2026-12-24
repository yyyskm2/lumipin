use super::*;

pub(super) fn snap_origin(p: PointPx, size: (u32, u32), guides: &[RectPx], limit: i32) -> PointPx {
    let (w, h) = (size.0 as i32, size.1 as i32);
    let mut result = p;
    let mut best = [limit + 1; 2];
    for r in guides {
        if p.y <= r.bottom + limit && p.y + h >= r.top - limit {
            for x in [
                r.left,
                r.right,
                r.left - w,
                r.right - w,
                r.left + (r.width() - w) / 2,
            ] {
                if (x - p.x).abs() < best[0] {
                    best[0] = (x - p.x).abs();
                    result.x = x;
                }
            }
        }
        if p.x <= r.right + limit && p.x + w >= r.left - limit {
            for y in [
                r.top,
                r.bottom,
                r.top - h,
                r.bottom - h,
                r.top + (r.height() - h) / 2,
            ] {
                if (y - p.y).abs() < best[1] {
                    best[1] = (y - p.y).abs();
                    result.y = y;
                }
            }
        }
    }
    result
}
#[test]
fn snap_edges_respect_distance() {
    let bounds = [RectPx::new(-120, 30, 0, 180)];
    assert_eq!(
        snap_origin(PointPx::new(4, 28), (100, 100), &bounds, 6),
        PointPx::new(0, 30)
    );
    assert_eq!(
        snap_origin(PointPx::new(14, 16), (100, 100), &bounds, 6),
        PointPx::new(14, 16)
    );
}

pub(super) fn compare_pins(
    mgr: &mut PinWindowManager,
    key: isize,
    gpu: &SharedGpu,
    vertical: bool,
) {
    let Some(first) = mgr.pins.get(&key) else {
        return;
    };
    let desktop = crate::win::enumerate_virtual_desktop();
    let Some(mon) = desktop.monitor_at(first.doc.screen_pos_px) else {
        return;
    };
    let wa = mon.work_area_px;
    let Some(other) = mgr
        .pins
        .iter()
        .filter(|(id, p)| **id != key && !p.doc.transform.collapsed)
        .max_by_key(|(_, p)| p.doc.id.0)
        .map(|(id, _)| *id)
    else {
        if let Some(p) = mgr.pins.get_mut(&key) {
            p.status_badge = Some("还需要一张展开的贴图".into());
            render_pin_window(p, gpu);
        }
        return;
    };
    let gap = 8;
    let w = if vertical {
        wa.width()
    } else {
        (wa.width() - gap) / 2
    };
    let h = if vertical {
        (wa.height() - gap) / 2
    } else {
        wa.height()
    };
    for (i, k) in [key, other].into_iter().enumerate() {
        let Some(p) = mgr.pins.get_mut(&k) else {
            continue;
        };
        let t = &mut p.doc.transform;
        t.collapsed = false;
        let (ow, oh) = t.oriented_size(p.doc.base_image.width, p.doc.base_image.height);
        t.scale = (w as f32 / ow as f32).min(h as f32 / oh as f32);
        p.doc.constrain_scale();
        let (pw, ph) = p.doc.window_pixel_size();
        let x = if vertical {
            (w - pw as i32) / 2
        } else if i == 0 {
            w - pw as i32
        } else {
            w + gap
        };
        let y = if !vertical {
            (h - ph as i32) / 2
        } else if i == 0 {
            h - ph as i32
        } else {
            h + gap
        };
        p.doc.screen_pos_px = PointPx::new(wa.left + x, wa.top + y);
        sync_pin_window_geometry(p, None);
        render_pin_window(p, gpu);
    }
}
pub(super) fn sync_pin_window_geometry(pin: &mut LivePinWindow, anchor_cursor: Option<POINT>) {
    pin.doc.constrain_scale();
    let (new_w, new_h) = pin.doc.window_pixel_size();
    let mut new_x = pin.doc.screen_pos_px.x;
    let mut new_y = pin.doc.screen_pos_px.y;

    if let Some(cur) = anchor_cursor {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(pin.hwnd, &mut rc);
        }
        let old_w = (rc.right - rc.left).max(1) as f32;
        let old_h = (rc.bottom - rc.top).max(1) as f32;
        let rx = ((cur.x - rc.left) as f32 / old_w).clamp(0.0, 1.0);
        let ry = ((cur.y - rc.top) as f32 / old_h).clamp(0.0, 1.0);
        new_x = cur.x - (rx * new_w as f32).round() as i32;
        new_y = cur.y - (ry * new_h as f32).round() as i32;
    }

    let dpi = unsafe { GetDpiForWindow(pin.hwnd).max(96) as f32 };
    if let Err(e) = pin.surface.resize(new_w, new_h, dpi) {
        pin.doc.transform = pin.last_transform;
        let (w, h) = pin.doc.window_pixel_size();
        let _ = pin.surface.resize(w, h, dpi);
        pin.status_badge = Some(e);
        return;
    }
    let z = if pin.doc.transform.topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        if let Err(e) = SetWindowPos(
            pin.hwnd,
            z,
            new_x,
            new_y,
            new_w as i32,
            new_h as i32,
            SWP_NOACTIVATE,
        ) {
            pin.doc.transform = pin.last_transform;
            let (w, h) = pin.doc.window_pixel_size();
            let _ = pin.surface.resize(w, h, dpi);
            pin.status_badge = Some(e.to_string());
            return;
        }
    }
    pin.doc.screen_pos_px = PointPx::new(new_x, new_y);
    pin.last_transform = pin.doc.transform;
}
