//! 局部块状马赛克与分离式高速近似高斯模糊（非破坏性处理，作用于目标图像副本）。

use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;

/// 对 `image` 内指定矩形区域执行块状马赛克像素化（块内取平均色）。
pub fn apply_mosaic_rect(image: &mut BgraImage, rect: RectPx, block_size: u32) {
    let bs = block_size.clamp(2, 64) as i32;
    let x0 = rect.left.clamp(0, image.width as i32);
    let y0 = rect.top.clamp(0, image.height as i32);
    let x1 = rect.right.clamp(0, image.width as i32);
    let y1 = rect.bottom.clamp(0, image.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let stride = image.width as usize;
    let mut by = y0;
    while by < y1 {
        let bh_end = (by + bs).min(y1);
        let mut bx = x0;
        while bx < x1 {
            let bw_end = (bx + bs).min(x1);
            let mut sum_b: u64 = 0;
            let mut sum_g: u64 = 0;
            let mut sum_r: u64 = 0;
            let mut sum_a: u64 = 0;
            let mut count: u64 = 0;
            for y in by..bh_end {
                for x in bx..bw_end {
                    let idx = ((y as usize) * stride + (x as usize)) * 4;
                    sum_b += image.pixels[idx] as u64;
                    sum_g += image.pixels[idx + 1] as u64;
                    sum_r += image.pixels[idx + 2] as u64;
                    sum_a += image.pixels[idx + 3] as u64;
                    count += 1;
                }
            }
            if count > 0 {
                let ab = (sum_b / count) as u8;
                let ag = (sum_g / count) as u8;
                let ar = (sum_r / count) as u8;
                let aa = (sum_a / count) as u8;
                for y in by..bh_end {
                    for x in bx..bw_end {
                        let idx = ((y as usize) * stride + (x as usize)) * 4;
                        image.pixels[idx] = ab;
                        image.pixels[idx + 1] = ag;
                        image.pixels[idx + 2] = ar;
                        image.pixels[idx + 3] = aa;
                    }
                }
            }
            bx += bs;
        }
        by += bs;
    }
}

/// 沿画笔路径执行局部块状马赛克涂抹（网格对齐避免重复涂抹产生漂移）。
pub fn apply_mosaic_stroke(
    image: &mut BgraImage,
    points: &[(f32, f32)],
    brush_radius: f32,
    block_size: u32,
) {
    if points.is_empty() {
        return;
    }
    let bs = block_size.clamp(2, 64) as i32;
    let r = brush_radius.max(bs as f32 * 0.5);
    let r_sq = r * r;
    let w = image.width as i32;
    let h = image.height as i32;

    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for &(px, py) in points {
        min_x = min_x.min(px - r);
        min_y = min_y.min(py - r);
        max_x = max_x.max(px + r);
        max_y = max_y.max(py + r);
    }
    let gx0 = ((min_x.floor() as i32).max(0) / bs) * bs;
    let gy0 = ((min_y.floor() as i32).max(0) / bs) * bs;
    let gx1 = (max_x.ceil() as i32).min(w);
    let gy1 = (max_y.ceil() as i32).min(h);

    let mut by = gy0;
    while by < gy1 {
        let mut bx = gx0;
        while bx < gx1 {
            let cx = bx as f32 + bs as f32 * 0.5;
            let cy = by as f32 + bs as f32 * 0.5;
            if is_point_near_polyline(cx, cy, points, r_sq) {
                apply_mosaic_rect(
                    image,
                    RectPx::new(bx, by, (bx + bs).min(w), (by + bs).min(h)),
                    block_size,
                );
            }
            bx += bs;
        }
        by += bs;
    }
}

/// 对指定矩形区域执行 3 遍分离式盒模糊（视觉逼近高斯模糊，纯 Rust 零外部库、极低延迟）。
pub fn apply_blur_rect(image: &mut BgraImage, rect: RectPx, radius: u32) {
    let rad = radius.clamp(1, 24) as i32;
    let x0 = rect.left.clamp(0, image.width as i32);
    let y0 = rect.top.clamp(0, image.height as i32);
    let x1 = rect.right.clamp(0, image.width as i32);
    let y1 = rect.bottom.clamp(0, image.height as i32);
    let rw = (x1 - x0) as usize;
    let rh = (y1 - y0) as usize;
    if rw < 2 || rh < 2 {
        return;
    }

    let stride = image.width as usize;
    let mut buf = vec![0u8; rw * rh * 4];
    for row in 0..rh {
        let src = ((y0 as usize + row) * stride + x0 as usize) * 4;
        buf[row * rw * 4..(row + 1) * rw * 4]
            .copy_from_slice(&image.pixels[src..src + rw * 4]);
    }
    let mut tmp = vec![0u8; rw * rh * 4];

    for _ in 0..3 {
        // 水平盒模糊
        for y in 0..rh {
            for x in 0..rw {
                let lx = (x as i32 - rad).max(0) as usize;
                let rx = (x as i32 + rad).min(rw as i32 - 1) as usize;
                let count = (rx - lx + 1) as u32;
                let (mut sb, mut sg, mut sr, mut sa) = (0u32, 0u32, 0u32, 0u32);
                for kx in lx..=rx {
                    let idx = (y * rw + kx) * 4;
                    sb += buf[idx] as u32;
                    sg += buf[idx + 1] as u32;
                    sr += buf[idx + 2] as u32;
                    sa += buf[idx + 3] as u32;
                }
                let out_idx = (y * rw + x) * 4;
                tmp[out_idx] = (sb / count) as u8;
                tmp[out_idx + 1] = (sg / count) as u8;
                tmp[out_idx + 2] = (sr / count) as u8;
                tmp[out_idx + 3] = (sa / count) as u8;
            }
        }
        // 垂直盒模糊
        for y in 0..rh {
            let ty = (y as i32 - rad).max(0) as usize;
            let by = (y as i32 + rad).min(rh as i32 - 1) as usize;
            let count = (by - ty + 1) as u32;
            for x in 0..rw {
                let (mut sb, mut sg, mut sr, mut sa) = (0u32, 0u32, 0u32, 0u32);
                for ky in ty..=by {
                    let idx = (ky * rw + x) * 4;
                    sb += tmp[idx] as u32;
                    sg += tmp[idx + 1] as u32;
                    sr += tmp[idx + 2] as u32;
                    sa += tmp[idx + 3] as u32;
                }
                let out_idx = (y * rw + x) * 4;
                buf[out_idx] = (sb / count) as u8;
                buf[out_idx + 1] = (sg / count) as u8;
                buf[out_idx + 2] = (sr / count) as u8;
                buf[out_idx + 3] = (sa / count) as u8;
            }
        }
    }

    for row in 0..rh {
        let dst = ((y0 as usize + row) * stride + x0 as usize) * 4;
        image.pixels[dst..dst + rw * 4]
            .copy_from_slice(&buf[row * rw * 4..(row + 1) * rw * 4]);
    }
}

/// 沿画笔路径对局部涂抹区域执行高斯近似模糊（仅回写笔刷覆盖像素）。
pub fn apply_blur_stroke(
    image: &mut BgraImage,
    points: &[(f32, f32)],
    brush_radius: f32,
    blur_radius: u32,
) {
    if points.is_empty() {
        return;
    }
    let r = brush_radius.max(4.0);
    let r_sq = r * r;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for &(px, py) in points {
        min_x = min_x.min(px - r);
        min_y = min_y.min(py - r);
        max_x = max_x.max(px + r);
        max_y = max_y.max(py + r);
    }
    let bounds = RectPx::new(
        (min_x.floor() as i32).max(0),
        (min_y.floor() as i32).max(0),
        (max_x.ceil() as i32).min(image.width as i32),
        (max_y.ceil() as i32).min(image.height as i32),
    );
    if bounds.is_empty() {
        return;
    }
    let mut blurred = image.clone();
    apply_blur_rect(&mut blurred, bounds, blur_radius);
    let stride = image.width as usize;
    for y in bounds.top..bounds.bottom {
        for x in bounds.left..bounds.right {
            if is_point_near_polyline(x as f32 + 0.5, y as f32 + 0.5, points, r_sq) {
                let idx = ((y as usize) * stride + (x as usize)) * 4;
                image.pixels[idx..idx + 4].copy_from_slice(&blurred.pixels[idx..idx + 4]);
            }
        }
    }
}

/// 对指定矩形区域执行完全不透明纯色实心遮盖（零原始像素信息残留，彻底防止 AI/大模型破译复原）。
pub fn apply_solid_rect(image: &mut BgraImage, rect: RectPx, r: u8, g: u8, b: u8) {
    let x0 = rect.left.clamp(0, image.width as i32);
    let y0 = rect.top.clamp(0, image.height as i32);
    let x1 = rect.right.clamp(0, image.width as i32);
    let y1 = rect.bottom.clamp(0, image.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let stride = image.width as usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = ((y as usize) * stride + (x as usize)) * 4;
            image.pixels[idx] = b;
            image.pixels[idx + 1] = g;
            image.pixels[idx + 2] = r;
            image.pixels[idx + 3] = 255;
        }
    }
}

/// 沿画笔路径执行纯色实心安全涂抹遮盖。
pub fn apply_solid_stroke(
    image: &mut BgraImage,
    points: &[(f32, f32)],
    brush_radius: f32,
    r: u8,
    g: u8,
    b: u8,
) {
    if points.is_empty() {
        return;
    }
    let rad = brush_radius.max(3.0);
    let r_sq = rad * rad;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for &(px, py) in points {
        min_x = min_x.min(px - rad);
        min_y = min_y.min(py - rad);
        max_x = max_x.max(px + rad);
        max_y = max_y.max(py + rad);
    }
    let x0 = (min_x.floor() as i32).max(0);
    let y0 = (min_y.floor() as i32).max(0);
    let x1 = (max_x.ceil() as i32).min(image.width as i32);
    let y1 = (max_y.ceil() as i32).min(image.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let stride = image.width as usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if is_point_near_polyline(x as f32 + 0.5, y as f32 + 0.5, points, r_sq) {
                let idx = ((y as usize) * stride + (x as usize)) * 4;
                image.pixels[idx] = b;
                image.pixels[idx + 1] = g;
                image.pixels[idx + 2] = r;
                image.pixels[idx + 3] = 255;
            }
        }
    }
}

/// 沿局部橡皮擦笔触将打码/模糊/纯色块像素精确还原为原始底图 `base`（支持从中间切开打码而不误删整块）。
pub fn restore_from_base_stroke(
    image: &mut BgraImage,
    base: &BgraImage,
    points: &[(f32, f32)],
    radius: f32,
) {
    if points.is_empty() || image.width != base.width || image.height != base.height {
        return;
    }
    let rad = radius.max(2.0);
    let r_sq = rad * rad;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for &(px, py) in points {
        min_x = min_x.min(px - rad);
        min_y = min_y.min(py - rad);
        max_x = max_x.max(px + rad);
        max_y = max_y.max(py + rad);
    }
    let x0 = (min_x.floor() as i32).max(0);
    let y0 = (min_y.floor() as i32).max(0);
    let x1 = (max_x.ceil() as i32).min(image.width as i32);
    let y1 = (max_y.ceil() as i32).min(image.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let stride = image.width as usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if is_point_near_polyline(x as f32 + 0.5, y as f32 + 0.5, points, r_sq) {
                let idx = ((y as usize) * stride + (x as usize)) * 4;
                image.pixels[idx..idx + 4].copy_from_slice(&base.pixels[idx..idx + 4]);
            }
        }
    }
}

fn is_point_near_polyline(px: f32, py: f32, points: &[(f32, f32)], radius_sq: f32) -> bool {
    if points.len() == 1 {
        let dx = px - points[0].0;
        let dy = py - points[0].1;
        return dx * dx + dy * dy <= radius_sq;
    }
    for win in points.windows(2) {
        if dist_sq_point_segment(px, py, win[0].0, win[0].1, win[1].0, win[1].1) <= radius_sq {
            return true;
        }
    }
    false
}

pub(crate) fn dist_sq_point_segment(
    px: f32,
    py: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        let ox = px - x0;
        let oy = py - y0;
        return ox * ox + oy * oy;
    }
    let t = (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = x0 + t * dx;
    let proj_y = y0 + t * dy;
    let ox = px - proj_x;
    let oy = py - proj_y;
    ox * ox + oy * oy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mosaic_averages_block_and_leaves_outside_untouched() {
        let mut img = BgraImage::new_solid(16, 16, 200, 100, 50, 255);
        for y in 0..4 {
            for x in 0..4 {
                let idx = ((y * 16 + x) * 4) as usize;
                let v = if (x + y) % 2 == 0 { 0 } else { 200 };
                img.pixels[idx] = v;
                img.pixels[idx + 1] = v;
                img.pixels[idx + 2] = v;
            }
        }
        apply_mosaic_rect(&mut img, RectPx::new(0, 0, 4, 4), 4);
        assert_eq!(img.get_rgba(0, 0), Some((100, 100, 100, 255)));
        assert_eq!(img.get_rgba(3, 3), Some((100, 100, 100, 255)));
        assert_eq!(img.get_rgba(10, 10), Some((200, 100, 50, 255)));
    }

    #[test]
    fn test_blur_softens_sharp_edge_within_rect_only() {
        let mut img = BgraImage::new_solid(20, 20, 0, 0, 0, 255);
        for y in 0..20 {
            for x in 10..20 {
                let idx = ((y * 20 + x) * 4) as usize;
                img.pixels[idx] = 240;
                img.pixels[idx + 1] = 240;
                img.pixels[idx + 2] = 240;
            }
        }
        apply_blur_rect(&mut img, RectPx::new(6, 4, 14, 16), 2);
        let (r, _, _, _) = img.get_rgba(9, 10).unwrap();
        assert!(r > 20 && r < 220, "期望边界柔化，实际 r={r}");
        assert_eq!(img.get_rgba(0, 0), Some((0, 0, 0, 255)));
        assert_eq!(img.get_rgba(19, 19), Some((240, 240, 240, 255)));
    }

    #[test]
    fn test_solid_rect_destroys_all_pixels_and_eraser_stroke_splits_middle() {
        let mut base = BgraImage::new_solid(24, 24, 10, 20, 30, 255);
        for y in 0..24 {
            for x in 0..24 {
                let idx = ((y * 24 + x) * 4) as usize;
                base.pixels[idx] = (x * 10) as u8;
                base.pixels[idx + 1] = (y * 10) as u8;
                base.pixels[idx + 2] = ((x + y) * 5) as u8;
                base.pixels[idx + 3] = 255;
            }
        }
        let mut img = base.clone();
        apply_solid_rect(&mut img, RectPx::new(2, 4, 22, 20), 15, 23, 42);
        // 纯色遮盖区域完全一致，无原图统计残留
        assert_eq!(img.get_rgba(4, 12), Some((15, 23, 42, 255)));
        assert_eq!(img.get_rgba(12, 12), Some((15, 23, 42, 255)));
        assert_eq!(img.get_rgba(20, 12), Some((15, 23, 42, 255)));
        // 橡皮擦竖直划过中间 x=12，仅中间恢复原图，左右仍保持纯色遮盖
        restore_from_base_stroke(&mut img, &base, &[(12.0, 2.0), (12.0, 22.0)], 2.2);
        assert_eq!(img.get_rgba(12, 12), base.get_rgba(12, 12));
        assert_eq!(img.get_rgba(4, 12), Some((15, 23, 42, 255)));
        assert_eq!(img.get_rgba(20, 12), Some((15, 23, 42, 255)));
    }
}
