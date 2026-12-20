//! 桌面瞬时冻结快照、局部高速抓帧（供滚动长截图）与专业取色器。

pub mod detect;
pub mod scroll;
pub mod session;

use crate::coords::{PointPx, RectPx, VirtualDesktop};
use crate::win::clipboard::BgraImage;
use crate::win::enumerate_virtual_desktop;
use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ, SRCCOPY,
};

/// 取色器色值显示格式（按 `Shift` 切换，对齐 PixPin）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorFormat {
    #[default]
    Hex,
    Rgb,
}

impl ColorFormat {
    pub fn toggle(self) -> Self {
        match self {
            ColorFormat::Hex => ColorFormat::Rgb,
            ColorFormat::Rgb => ColorFormat::Hex,
        }
    }
}

/// 格式化单像素 RGB 颜色文本。
pub fn format_color(r: u8, g: u8, b: u8, fmt: ColorFormat) -> String {
    match fmt {
        ColorFormat::Hex => format!("#{r:02X}{g:02X}{b:02X}"),
        ColorFormat::Rgb => format!("rgb({r}, {g}, {b})"),
    }
}

/// 单次截屏冻结的全虚拟桌面快照（包含所有显示器及负坐标副屏）。
#[derive(Debug, Clone)]
pub struct DesktopSnapshot {
    pub desktop: VirtualDesktop,
    pub image: BgraImage,
}

impl DesktopSnapshot {
    /// 读取虚拟桌面坐标 `p` 处的像素 `(r, g, b)`。
    pub fn sample_pixel_rgb(&self, p: PointPx) -> Option<(u8, u8, u8)> {
        let (sx, sy) = self.desktop.virtual_to_snapshot_offset(p)?;
        let (r, g, b, _) = self.image.get_rgba(sx, sy)?;
        Some((r, g, b))
    }

    /// 裁剪虚拟桌面坐标矩形为独立 `BgraImage`。
    pub fn crop_virtual_rect(&self, rect: RectPx) -> Result<BgraImage, String> {
        let clipped = rect.intersect(self.desktop.bounds_px);
        if clipped.is_empty() {
            return Err("选区为空或超出虚拟桌面范围".to_string());
        }
        let local = RectPx::new(
            clipped.left - self.desktop.bounds_px.left,
            clipped.top - self.desktop.bounds_px.top,
            clipped.right - self.desktop.bounds_px.left,
            clipped.bottom - self.desktop.bounds_px.top,
        );
        self.image.crop(local)
    }
}

/// 轻量检测系统当前是否存在开启 HDR 高级颜色的显示器。
pub fn detect_any_hdr_display() -> bool {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let mut out_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                if let Ok(out6) = output.cast::<IDXGIOutput6>() {
                    if let Ok(desc) = out6.GetDesc1() {
                        if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                            return true;
                        }
                    }
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }
    }
    false
}

/// 面向滚动长截图的高频复用区域抓帧器（跨帧复用 DC 与 DIBSection，零重复句柄分配）。
pub struct RegionCapturer {
    rect: RectPx,
    width: i32,
    height: i32,
    screen_dc: HDC,
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *const u32,
}

impl RegionCapturer {
    pub fn new(rect: RectPx) -> Result<Self, String> {
        let width = rect.width();
        let height = rect.height();
        if width <= 0 || height <= 0 {
            return Err("抓屏区域尺寸无效".to_string());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // Top-Down 便于直接映射 D2D 与 WIC
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        unsafe {
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err("GetDC(桌面) 失败".to_string());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return Err("CreateCompatibleDC 失败".to_string());
            }

            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => b,
                Ok(b) => {
                    let _ = DeleteObject(b);
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                    return Err("CreateDIBSection 返回空像素指针".to_string());
                }
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                    return Err(format!("CreateDIBSection 失败: {e}"));
                }
            };

            let old_obj = SelectObject(mem_dc, hbmp);
            if old_obj.is_invalid() {
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return Err("无法绑定截图位图".into());
            }

            Ok(Self {
                rect,
                width,
                height,
                screen_dc,
                mem_dc,
                hbmp,
                old_obj,
                bits: bits.cast::<u32>(),
            })
        }
    }

    /// 抓取当前选区画面；若稀疏内容指纹与 `last_fp` 完全相同（排除右侧 `ignore_right_px`），直接返回 `Ok(None)` 跳过像素拷贝。
    pub fn capture_if_changed(
        &mut self,
        last_fp: &mut Option<u64>,
        ignore_right_px: u32,
    ) -> Result<Option<BgraImage>, String> {
        unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width,
                self.height,
                self.screen_dc,
                self.rect.left,
                self.rect.top,
                SRCCOPY | CAPTUREBLT,
            )
            .and_then(|_| windows::Win32::Graphics::Gdi::GdiFlush().ok())
            .map_err(|e| format!("BitBlt 抓屏失败: {e}"))?;

            let w = self.width as usize;
            let h = self.height as usize;
            let src = std::slice::from_raw_parts(self.bits, w * h);
            let fp = compute_sparse_bgra_fingerprint(src, w, h, ignore_right_px as usize);
            if *last_fp == Some(fp) {
                return Ok(None);
            }
            *last_fp = Some(fp);

            let mut pixels = vec![0u8; w * h * 4];
            for (dst, &p) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                *dst = (p | 0xff00_0000).to_ne_bytes();
            }
            Ok(Some(BgraImage {
                width: w as u32,
                height: h as u32,
                pixels,
            }))
        }
    }

    /// 立即抓取选区帧（无指纹跳过）。
    pub fn capture(&mut self) -> Result<BgraImage, String> {
        let mut none = None;
        self.capture_if_changed(&mut none, 0)?
            .ok_or_else(|| "抓屏结果为空".to_string())
    }
}

impl Drop for RegionCapturer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.hbmp);
            let _ = DeleteDC(self.mem_dc);
            let _ = ReleaseDC(HWND::default(), self.screen_dc);
        }
    }
}

/// 在有效区域内做轻量稀疏采样指纹（FNV-1a 64 位，忽略右侧滚动条区域与高位 Alpha）。
fn compute_sparse_bgra_fingerprint(src: &[u32], w: usize, h: usize, ignore_right: usize) -> u64 {
    let active_w = w.saturating_sub(ignore_right).max(w / 2).max(1);
    let step_x = (active_w / 32).max(1);
    let step_y = (h / 32).max(1);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut y = 0usize;
    while y < h {
        let row = y * w;
        let mut x = 0usize;
        while x < active_w {
            let rgb = (src[row + x] & 0x00ff_ffff) as u64;
            hash ^= rgb;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            x += step_x;
        }
        y += step_y;
    }
    hash
}

/// 捕获虚拟桌面指定物理矩形为 32bpp 不透明 BGRA 位图（毫秒级零常驻句柄）。
pub fn capture_region_px(rect: RectPx) -> Result<BgraImage, String> {
    RegionCapturer::new(rect)?.capture()
}

/// 捕获全虚拟桌面瞬时快照（支持多屏不同 DPI 与负坐标副屏）。
pub fn capture_virtual_desktop() -> Result<DesktopSnapshot, String> {
    let desktop = enumerate_virtual_desktop();
    if desktop.bounds_px.is_empty() {
        return Err("未枚举到有效显示器".to_string());
    }

    let image = capture_region_px(desktop.bounds_px)?;
    Ok(DesktopSnapshot { desktop, image })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coords::MonitorInfo;

    #[test]
    fn test_color_formatting_and_toggle() {
        assert_eq!(format_color(37, 99, 235, ColorFormat::Hex), "#2563EB");
        assert_eq!(
            format_color(37, 99, 235, ColorFormat::Rgb),
            "rgb(37, 99, 235)"
        );
        assert_eq!(ColorFormat::Hex.toggle(), ColorFormat::Rgb);
        assert_eq!(ColorFormat::Rgb.toggle(), ColorFormat::Hex);
    }

    #[test]
    fn test_snapshot_sample_and_crop_with_negative_monitor() {
        let m_left = MonitorInfo {
            bounds_px: RectPx::new(-100, 0, 0, 50),
            work_area_px: RectPx::new(-100, 0, 0, 50),
            dpi: 96,
            is_primary: false,
        };
        let m_main = MonitorInfo {
            bounds_px: RectPx::new(0, 0, 100, 50),
            work_area_px: RectPx::new(0, 0, 100, 50),
            dpi: 144,
            is_primary: true,
        };
        let desktop = VirtualDesktop::from_monitors(vec![m_left, m_main]);
        let mut img = BgraImage::new_solid(200, 50, 10, 20, 30, 255);
        let idx = (10 * 200 + 10) * 4;
        img.pixels[idx] = 235;
        img.pixels[idx + 1] = 99;
        img.pixels[idx + 2] = 37;
        let snap = DesktopSnapshot {
            desktop,
            image: img,
        };
        assert_eq!(
            snap.sample_pixel_rgb(PointPx::new(-90, 10)),
            Some((37, 99, 235))
        );
        let cropped = snap
            .crop_virtual_rect(RectPx::new(-95, 5, -85, 15))
            .unwrap();
        assert_eq!((cropped.width, cropped.height), (10, 10));
        assert_eq!(cropped.get_rgba(5, 5), Some((37, 99, 235, 255)));
    }
}
