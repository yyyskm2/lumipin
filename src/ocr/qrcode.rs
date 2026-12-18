//! 轻量纯 Rust 二维码解码器（基于 `rqrr` 无 `image` 重依赖，支持定位框与 URL 自动判定）。

use crate::coords::RectPx;
use crate::win::clipboard::BgraImage;

/// 解码得到的单个二维码结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrDetection {
    pub rect_px: RectPx,
    pub content: String,
    pub is_url: bool,
}

/// 从内存 BGRA32 图像中检测并解码全部二维码。
pub fn detect_qr_codes(image: &BgraImage) -> Vec<QrDetection> {
    if image.width < 16 || image.height < 16 {
        return Vec::new();
    }
    let w = image.width as usize;
    let h = image.height as usize;
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| {
        let idx = (y * w + x) * 4;
        let b = image.pixels[idx] as u32;
        let g = image.pixels[idx + 1] as u32;
        let r = image.pixels[idx + 2] as u32;
        ((r * 77 + g * 150 + b * 29) >> 8) as u8
    });

    let grids = prepared.detect_grids();
    let mut results = Vec::new();
    for grid in grids {
        let Ok((_, content)) = grid.decode() else {
            continue;
        };
        let trimmed = content.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let mut l = i32::MAX;
        let mut t = i32::MAX;
        let mut r = i32::MIN;
        let mut b = i32::MIN;
        for pt in grid.bounds {
            l = l.min(pt.x);
            t = t.min(pt.y);
            r = r.max(pt.x);
            b = b.max(pt.y);
        }
        let is_url = trimmed.starts_with("http://") || trimmed.starts_with("https://");
        results.push(QrDetection {
            rect_px: RectPx::new(
                l.max(0),
                t.max(0),
                r.min(image.width as i32),
                b.min(image.height as i32),
            ),
            content: trimmed,
            is_url,
        });
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_qr_codes_returns_empty_on_blank_image() {
        let blank = BgraImage::new_solid(64, 64, 255, 255, 255, 255);
        assert!(detect_qr_codes(&blank).is_empty());
    }
}
