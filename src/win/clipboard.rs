//! 内存图像载体（BGRA32）、Windows 原生 WIC 零依赖编解码、双向剪贴板与现代文件保存弹窗。

use crate::coords::RectPx;
use crate::win::to_wide_null;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatBmp, GUID_ContainerFormatJpeg,
    GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnLoad, WICRect,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CoCreateInstance, IStream, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STATFLAG_NONAME,
    STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    DragQueryFileW, FileSaveDialog, IFileSaveDialog, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
    HDROP, SIGDN_FILESYSPATH,
};

/// 统一的 32bpp 预乘/直通 BGRA 内存图像（行步长 `width * 4`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl BgraImage {
    pub fn new_solid(width: u32, height: u32, r: u8, g: u8, b: u8, a: u8) -> Self {
        let len = (width as usize) * (height as usize) * 4;
        let mut pixels = vec![0u8; len];
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = a;
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    pub fn from_bgra(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "图像尺寸溢出".to_string())?;
        if pixels.len() != expected {
            return Err(format!(
                "图像像素长度不匹配：期望 {expected}，实际 {}",
                pixels.len()
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// 读取指定像素 `(x, y)` 的 `(r, g, b, a)`。
    pub fn get_rgba(&self, x: u32, y: u32) -> Option<(u8, u8, u8, u8)> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some((
            self.pixels[idx + 2],
            self.pixels[idx + 1],
            self.pixels[idx],
            self.pixels[idx + 3],
        ))
    }

    /// 裁剪局部矩形（局部坐标基于当前图像左上角 `(0, 0)`）。
    pub fn crop(&self, rect: RectPx) -> Result<Self, String> {
        let x0 = rect.left.clamp(0, self.width as i32) as u32;
        let y0 = rect.top.clamp(0, self.height as i32) as u32;
        let x1 = rect.right.clamp(0, self.width as i32) as u32;
        let y1 = rect.bottom.clamp(0, self.height as i32) as u32;
        if x1 <= x0 || y1 <= y0 {
            return Err("裁剪区域为空".to_string());
        }
        let cw = x1 - x0;
        let ch = y1 - y0;
        let mut out = vec![0u8; (cw as usize) * (ch as usize) * 4];
        let src_stride = (self.width as usize) * 4;
        let dst_stride = (cw as usize) * 4;
        for row in 0..ch as usize {
            let s_off = (y0 as usize + row) * src_stride + (x0 as usize) * 4;
            let d_off = row * dst_stride;
            out[d_off..d_off + dst_stride].copy_from_slice(&self.pixels[s_off..s_off + dst_stride]);
        }
        Ok(Self {
            width: cw,
            height: ch,
            pixels: out,
        })
    }

    /// 顺时针旋转 90° 的 `quarter_turns % 4` 次并可选水平/垂直翻转（用于旋转后重跑 OCR/导出）。
    pub fn transformed(&self, quarter_turns: u8, flip_h: bool, flip_v: bool) -> Self {
        let turns = quarter_turns % 4;
        if turns == 0 && !flip_h && !flip_v {
            return self.clone();
        }
        let (ow, oh) = if turns % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let mut out = vec![0u8; (ow as usize) * (oh as usize) * 4];
        for sy in 0..self.height {
            for sx in 0..self.width {
                let (mut dx, mut dy) = match turns {
                    1 => (self.height - 1 - sy, sx),
                    2 => (self.width - 1 - sx, self.height - 1 - sy),
                    3 => (sy, self.width - 1 - sx),
                    _ => (sx, sy),
                };
                if flip_h {
                    dx = ow - 1 - dx;
                }
                if flip_v {
                    dy = oh - 1 - dy;
                }
                let s_idx = ((sy as usize) * (self.width as usize) + (sx as usize)) * 4;
                let d_idx = ((dy as usize) * (ow as usize) + (dx as usize)) * 4;
                out[d_idx..d_idx + 4].copy_from_slice(&self.pixels[s_idx..s_idx + 4]);
            }
        }
        Self {
            width: ow,
            height: oh,
            pixels: out,
        }
    }

    /// 按最大高/宽做高速双线性缩略采样（用于超长图超过 16,384 px 纹理上限时的安全预览展示）。
    pub fn downscale_to_max_dim(&self, max_dim: u32) -> Self {
        if self.width <= max_dim && self.height <= max_dim {
            return self.clone();
        }
        let scale = (max_dim as f64 / self.width.max(self.height) as f64).min(1.0);
        let nw = ((self.width as f64 * scale).round() as u32).max(1);
        let nh = ((self.height as f64 * scale).round() as u32).max(1);
        let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
        for dy in 0..nh {
            let sy = ((dy as f64 + 0.5) / scale - 0.5).clamp(0.0, (self.height - 1) as f64) as u32;
            for dx in 0..nw {
                let sx =
                    ((dx as f64 + 0.5) / scale - 0.5).clamp(0.0, (self.width - 1) as f64) as u32;
                let s_idx = ((sy as usize) * (self.width as usize) + (sx as usize)) * 4;
                let d_idx = ((dy as usize) * (nw as usize) + (dx as usize)) * 4;
                out[d_idx..d_idx + 4].copy_from_slice(&self.pixels[s_idx..s_idx + 4]);
            }
        }
        Self {
            width: nw,
            height: nh,
            pixels: out,
        }
    }
}

/// 读取剪贴板后解析出的贴图内容类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Image(BgraImage),
    ColorHex { hex: String, r: u8, g: u8, b: u8 },
    Text(String),
    Empty,
}

/// 判断文本是否为独立十六进制色值（如 `#2563EB`、`#fff`、`2563EB` 仅当带 `#` 前缀防误判）。
pub fn parse_hex_color(raw: &str) -> Option<(String, u8, u8, u8)> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some((format!("#{}", hex.to_ascii_uppercase()), r, g, b));
    }
    if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
        return Some((format!("#{r:02X}{g:02X}{b:02X}"), r, g, b));
    }
    None
}

/// 通过 Windows 原生 WIC 编码图像为 PNG / JPEG / BMP 内存字节。
pub fn encode_image_wic(image: &BgraImage, container_guid: GUID) -> Result<Vec<u8>, String> {
    if image.width == 0 || image.height == 0 {
        return Err("不能编码空图像".to_string());
    }
    unsafe {
        let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED)?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("创建 WIC 工厂失败: {e}"))?;
        let stream: IStream = CreateStreamOnHGlobal(HGLOBAL::default(), true)
            .map_err(|e| format!("创建内存流失败: {e}"))?;
        let encoder = factory
            .CreateEncoder(&container_guid, std::ptr::null())
            .map_err(|e| format!("创建 WIC 编码器失败: {e}"))?;
        encoder
            .Initialize(
                &stream,
                windows::Win32::Graphics::Imaging::WICBitmapEncoderNoCache,
            )
            .map_err(|e| format!("初始化 WIC 编码器失败: {e}"))?;

        let mut frame = None;
        let mut bag = None;
        encoder
            .CreateNewFrame(&mut frame, &mut bag)
            .map_err(|e| format!("创建 WIC 帧失败: {e}"))?;
        let frame = frame.ok_or_else(|| "WIC 帧为空".to_string())?;
        frame
            .Initialize(bag.as_ref())
            .map_err(|e| format!("初始化 WIC 帧失败: {e}"))?;
        frame
            .SetSize(image.width, image.height)
            .map_err(|e| format!("WIC SetSize 失败: {e}"))?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame
            .SetPixelFormat(&mut fmt)
            .map_err(|e| format!("WIC SetPixelFormat 失败: {e}"))?;

        let stride = image.width * 4;
        if fmt == GUID_WICPixelFormat32bppBGRA {
            frame
                .WritePixels(image.height, stride, &image.pixels)
                .map_err(|e| format!("WIC WritePixels 失败: {e}"))?;
        } else {
            // JPEG 等不带 Alpha 容器自动经 WIC FormatConverter 转 24bppBGR。
            let src_bmp = factory
                .CreateBitmapFromMemory(
                    image.width,
                    image.height,
                    &GUID_WICPixelFormat32bppBGRA,
                    stride,
                    &image.pixels,
                )
                .map_err(|e| format!("WIC CreateBitmapFromMemory 失败: {e}"))?;
            let converter = factory
                .CreateFormatConverter()
                .map_err(|e| format!("WIC CreateFormatConverter 失败: {e}"))?;
            converter
                .Initialize(
                    &src_bmp,
                    &fmt,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| format!("WIC 像素格式转换失败: {e}"))?;
            frame
                .WriteSource(&converter, std::ptr::null())
                .map_err(|e| format!("WIC WriteSource 失败: {e}"))?;
        }
        frame.Commit().map_err(|e| format!("WIC 帧提交失败: {e}"))?;
        encoder
            .Commit()
            .map_err(|e| format!("WIC 编码器提交失败: {e}"))?;

        let mut stat = STATSTG::default();
        stream
            .Stat(&mut stat, STATFLAG_NONAME)
            .map_err(|e| format!("读取流长度失败: {e}"))?;
        let size = stat.cbSize as usize;
        let mut new_pos = 0u64;
        stream
            .Seek(0, STREAM_SEEK_SET, Some(&mut new_pos))
            .map_err(|e| format!("复位流指针失败: {e}"))?;
        let mut buf = vec![0u8; size];
        let mut read = 0u32;
        stream
            .Read(
                buf.as_mut_ptr() as *mut c_void,
                size as u32,
                Some(&mut read),
            )
            .ok()
            .map_err(|e| format!("读取编码结果失败: {e}"))?;
        buf.truncate(read as usize);
        Ok(buf)
    }
}

pub fn encode_png_wic(image: &BgraImage) -> Result<Vec<u8>, String> {
    encode_image_wic(image, GUID_ContainerFormatPng)
}

/// 通过 Windows 原生 WIC 解码任意常见图像字节（PNG / JPEG / BMP / WebP / GIF）为 BGRA32。
pub fn decode_image_wic(bytes: &[u8]) -> Result<BgraImage, String> {
    if bytes.is_empty() {
        return Err("图像数据为空".to_string());
    }
    unsafe {
        let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED)?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("创建 WIC 工厂失败: {e}"))?;
        let mem = OwnedGlobal(
            GlobalAlloc(GMEM_MOVEABLE, bytes.len())
                .map_err(|e| format!("分配解码内存失败: {e}"))?,
        );
        let hmem = mem.0;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return Err("GlobalLock 失败".to_string());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hmem);

        let stream =
            CreateStreamOnHGlobal(hmem, true).map_err(|e| format!("创建解码流失败: {e}"))?;
        std::mem::forget(mem);
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .map_err(|e| format!("WIC 解码器识别格式失败: {e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("读取图像首帧失败: {e}"))?;
        let mut width = 0u32;
        let mut height = 0u32;
        frame
            .GetSize(&mut width, &mut height)
            .map_err(|e| format!("获取图像尺寸失败: {e}"))?;
        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| format!("CreateFormatConverter 失败: {e}"))?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| format!("转换至 BGRA32 失败: {e}"))?;
        let mut pixels = pixel_buffer(width, height)?;
        let stride = width * 4;
        let rect = WICRect {
            X: 0,
            Y: 0,
            Width: width as i32,
            Height: height as i32,
        };
        converter
            .CopyPixels(&rect, stride, &mut pixels)
            .map_err(|e| format!("拷贝解码像素失败: {e}"))?;
        Ok(BgraImage {
            width,
            height,
            pixels,
        })
    }
}

/// 根据目标扩展名保存图像（支持 `.png` / `.jpg` / `.jpeg` / `.bmp`，默认 PNG）。
pub fn save_image_wic(image: &BgraImage, path: &Path) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let guid = match ext.as_str() {
        "jpg" | "jpeg" => GUID_ContainerFormatJpeg,
        "bmp" => GUID_ContainerFormatBmp,
        _ => GUID_ContainerFormatPng,
    };
    let encoded = encode_image_wic(image, guid)?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, encoded).map_err(|e| format!("写入图片文件失败: {e}"))
}

const MAX_INPUT_BYTES: usize = 128 * 1024 * 1024;
const MAX_PIXELS_BYTES: usize = 512 * 1024 * 1024;
fn pixel_buffer(width: u32, height: u32) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > 32768 || height > 32768 {
        return Err("图像尺寸超限".into());
    }
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|x| x.checked_mul(4))
        .filter(|&v| v <= MAX_PIXELS_BYTES)
        .ok_or("图像超过内存预算")?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(len)
        .map_err(|_| "无法分配图像内存")?;
    pixels.resize(len, 0);
    Ok(pixels)
}
struct ClipboardGuard;
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
struct OwnedGlobal(HGLOBAL);
impl Drop for OwnedGlobal {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::GlobalFree(self.0);
        }
    }
}
impl OwnedGlobal {
    fn fill(len: usize, write: impl FnOnce(&mut [u8])) -> Result<Self, String> {
        unsafe {
            let mem = Self(GlobalAlloc(GMEM_MOVEABLE, len).map_err(|e| e.to_string())?);
            let p = GlobalLock(mem.0);
            if p.is_null() {
                return Err("剪贴板内存锁定失败".into());
            }
            write(std::slice::from_raw_parts_mut(p.cast(), len));
            let _ = GlobalUnlock(mem.0);
            Ok(mem)
        }
    }
    fn publish(self, format: u32) -> Result<(), String> {
        unsafe { SetClipboardData(format, HANDLE(self.0 .0)) }
            .map_err(|e| format!("写入剪贴板失败：{e}"))?;
        std::mem::forget(self);
        Ok(())
    }
}
fn begin_write(owner: HWND) -> Result<ClipboardGuard, String> {
    if owner.0.is_null() {
        return Err("剪贴板所有者无效".into());
    }
    unsafe {
        OpenClipboard(owner).map_err(|_| "剪贴板正在使用，请重试")?;
        let guard = ClipboardGuard;
        EmptyClipboard().map_err(|e| format!("清空剪贴板失败：{e}"))?;
        Ok(guard)
    }
}
/// CF_HDROP 使用 UTF-16 绝对路径，接收端可能在预览关闭后才打开文件。
pub fn copy_video_file(owner: HWND, path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    if !path.is_absolute() || !path.is_file() {
        return Err("视频文件不存在".into());
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let header = std::mem::size_of::<windows::Win32::UI::Shell::DROPFILES>();
    let mem = OwnedGlobal::fill(header + 2 * wide.len(), |dst| {
        dst[..header].fill(0);
        dst[..4].copy_from_slice(&(header as u32).to_le_bytes());
        dst[header - 4..header].copy_from_slice(&1u32.to_le_bytes());
        for (chunk, v) in dst[header..].as_chunks_mut::<2>().0.iter_mut().zip(wide) {
            chunk.copy_from_slice(&v.to_le_bytes())
        }
    })?;
    let _guard = begin_write(owner)?;
    mem.publish(CF_HDROP.0 as u32)
}
pub fn copy_text_to_clipboard(owner: HWND, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err("没有可复制的文字".into());
    }
    let wide = to_wide_null(text);
    let mem = OwnedGlobal::fill(wide.len() * 2, |dst| {
        for (c, p) in wide.iter().zip(dst.as_chunks_mut::<2>().0) {
            p.copy_from_slice(&c.to_le_bytes())
        }
    })?;
    let _guard = begin_write(owner)?;
    mem.publish(CF_UNICODETEXT.0 as u32)
}

mod delayed;
pub use delayed::{bind_clipboard_owner, copy_owned_image, handle_clipboard_message};

fn make_dib(image: &BgraImage) -> Result<OwnedGlobal, String> {
    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let row_bytes = image.width as usize * 4;
    let dib_size = header_size + image.pixels.len();
    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: image.width as i32,
        biHeight: image.height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (row_bytes * image.height as usize) as u32,
        ..Default::default()
    };
    OwnedGlobal::fill(dib_size, |dib| {
        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const BITMAPINFOHEADER as *const u8,
                dib.as_mut_ptr(),
                header_size,
            );
        }
        for y in 0..image.height as usize {
            let src_row = (image.height as usize - 1 - y) * row_bytes;
            let dst_row = header_size + y * row_bytes;
            dib[dst_row..dst_row + row_bytes]
                .copy_from_slice(&image.pixels[src_row..src_row + row_bytes]);
        }
    })
}

/// 在打开剪贴板前准备数据，至少一种格式写入成功才返回成功。
pub fn copy_image_to_clipboard(owner: HWND, image: &BgraImage) -> Result<(), String> {
    let png_fmt = unsafe { RegisterClipboardFormatW(PCWSTR(to_wide_null("PNG").as_ptr())) };
    let make_png = || {
        if png_fmt != 0 {
            encode_png_wic(image).ok()
        } else {
            None
        }
    };
    // 大图 PNG 压缩与 DIB 反向行复制可并行，所有数据就绪后才清空剪贴板。
    let (dib, bytes) = std::thread::scope(|scope| {
        let worker = if image.pixels.len() >= 8 * 1024 * 1024 && png_fmt != 0 {
            std::thread::Builder::new()
                .name("lumipin-clipboard-png".into())
                .spawn_scoped(scope, make_png)
                .ok()
        } else {
            None
        };
        let dib = make_dib(image);
        let bytes = match worker {
            Some(job) => job.join().ok().flatten(),
            None => make_png(),
        };
        (dib, bytes)
    });
    let png = bytes
        .and_then(|bytes| OwnedGlobal::fill(bytes.len(), |dst| dst.copy_from_slice(&bytes)).ok());
    if dib.is_err() && png.is_none() {
        return Err("剪贴板内存分配失败".into());
    }
    let _guard = begin_write(owner)?;
    let result = dib.and_then(|d| d.publish(CF_DIB.0 as u32));
    if let Some(mem) = png {
        return mem.publish(png_fmt).or(result);
    }
    result
}

fn parse_unicode_text(bytes: &[u8]) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut data = Vec::new();
    for p in bytes.as_chunks::<2>().0.iter().take(65537) {
        let u = u16::from_le_bytes([p[0], p[1]]);
        if u == 0 {
            return Some(String::from_utf16_lossy(&data));
        }
        data.push(u);
    }
    None
}
fn clipboard_bytes(format: u32, limit: usize) -> Option<Vec<u8>> {
    unsafe {
        IsClipboardFormatAvailable(format).ok()?;
        let h = HGLOBAL(GetClipboardData(format).ok()?.0);
        let n = GlobalSize(h);
        if n == 0 || n > limit {
            return None;
        }
        let mut data = Vec::new();
        data.try_reserve_exact(n).ok()?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            return None;
        }
        data.extend_from_slice(std::slice::from_raw_parts(ptr.cast(), n));
        let _ = GlobalUnlock(h);
        Some(data)
    }
}
fn single_file() -> Option<PathBuf> {
    unsafe {
        let h = HDROP(GetClipboardData(CF_HDROP.0 as u32).ok()?.0);
        if DragQueryFileW(h, u32::MAX, None) != 1 {
            return None;
        }
        let len = DragQueryFileW(h, 0, None) as usize;
        if !(1..=32767).contains(&len) {
            return None;
        }
        let mut p = vec![0; len + 1];
        if DragQueryFileW(h, 0, Some(&mut p)) as usize != len {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&p[..len])))
    }
}
fn read_image_file(path: PathBuf) -> Option<BgraImage> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let metadata = f.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_INPUT_BYTES as u64 {
        return None;
    }
    let mut buf = Vec::new();
    f.take(MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_INPUT_BYTES {
        return None;
    }
    decode_image_wic(&buf).ok()
}
/// 读取每个候选格式后立即释放剪贴板，在锁外解码。
pub fn read_clipboard_content() -> ClipboardContent {
    let png = unsafe { RegisterClipboardFormatW(PCWSTR(to_wide_null("PNG").as_ptr())) };
    let seq = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
    for fmt in [
        png,
        CF_DIBV5.0 as u32,
        CF_DIB.0 as u32,
        CF_HDROP.0 as u32,
        CF_UNICODETEXT.0 as u32,
    ] {
        if fmt == 0 {
            continue;
        }
        if unsafe { OpenClipboard(HWND::default()) }.is_err() {
            break;
        }
        let guard = ClipboardGuard;
        if unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() } != seq {
            break;
        }
        let img = if fmt == CF_HDROP.0 as u32 {
            let file = single_file();
            drop(guard);
            file.and_then(read_image_file)
        } else {
            let is_text = fmt == CF_UNICODETEXT.0 as u32;
            let limit = if is_text {
                256 * 1024
            } else if fmt == png {
                MAX_INPUT_BYTES
            } else {
                MAX_PIXELS_BYTES + 4096
            };
            let Some(bytes) = clipboard_bytes(fmt, limit) else {
                continue;
            };
            drop(guard);
            if is_text {
                if let Some(text) = parse_unicode_text(&bytes) {
                    let trimmed = text.trim();
                    if let Some((hex, r, g, b)) = parse_hex_color(trimmed) {
                        return ClipboardContent::ColorHex { hex, r, g, b };
                    }
                    if !trimmed.is_empty() {
                        return ClipboardContent::Text(trimmed.to_owned());
                    }
                }
                None
            } else if fmt == png {
                decode_image_wic(&bytes).ok()
            } else {
                decode_dib_bytes(&bytes)
            }
        };
        if let Some(img) = img {
            return ClipboardContent::Image(img);
        }
    }
    ClipboardContent::Empty
}

#[test]
fn bounded_clipboard_inputs() {
    assert_eq!(parse_unicode_text(&[65, 0, 0, 0]).as_deref(), Some("A"));
    for bytes in [vec![], vec![1], vec![65, 0], vec![1; 131074]] {
        assert!(parse_unicode_text(&bytes).is_none());
    }
    assert!(pixel_buffer(32768, 32768).is_err());
    assert!(begin_write(HWND::default()).is_err());
}

fn decode_dib_bytes(dib: &[u8]) -> Option<BgraImage> {
    if dib.len() < std::mem::size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let header: BITMAPINFOHEADER =
        unsafe { std::ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let width = header.biWidth.unsigned_abs();
    let height = header.biHeight.unsigned_abs();
    let top_down = header.biHeight < 0;
    let bpp = header.biBitCount;
    if width == 0 || height == 0 || width > 32_768 || height > 32_768 {
        return None;
    }
    if header.biSize < std::mem::size_of::<BITMAPINFOHEADER>() as u32 {
        return None;
    }
    let mut offset = header.biSize as usize;
    if header.biCompression == 3 && header.biSize == 40 {
        offset = offset.checked_add(12)?;
    }
    if bpp != 32 && bpp != 24 {
        return None;
    }
    let src_stride = (width as usize)
        .checked_mul(bpp as usize)?
        .checked_add(31)?
        / 32
        * 4;
    let total_bytes = src_stride.checked_mul(height as usize)?;
    let end = offset.checked_add(total_bytes)?;
    if end > dib.len() {
        return None;
    }
    let mut pixels = pixel_buffer(width, height).ok()?;
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let s_row = &dib[offset + src_y * src_stride..offset + (src_y + 1) * src_stride];
        let d_row = &mut pixels[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        if bpp == 32 {
            d_row.copy_from_slice(&s_row[..(width as usize) * 4]);
            // 若所有像素 alpha 均为 0（部分应用写入的 32bpp DIB 不设 alpha），修正为不透明。
        } else {
            for x in 0..width as usize {
                d_row[x * 4] = s_row[x * 3];
                d_row[x * 4 + 1] = s_row[x * 3 + 1];
                d_row[x * 4 + 2] = s_row[x * 3 + 2];
                d_row[x * 4 + 3] = 255;
            }
        }
    }
    if bpp == 32 && pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    Some(BgraImage {
        width,
        height,
        pixels,
    })
}

/// 弹出 Windows 11 现代文件保存对话框（默认 PNG，支持 JPG / BMP）。
pub fn show_save_image_dialog(
    owner: HWND,
    default_dir: Option<&Path>,
    default_name: &str,
) -> Option<PathBuf> {
    show_save_dialog(owner, default_dir, default_name, false)
}
thread_local! {
    static IMAGE_DIALOG:std::cell::RefCell<Option<IFileSaveDialog>>=const { std::cell::RefCell::new(None) };
}
pub(crate) fn cancel_image_dialog() {
    let dialog = IMAGE_DIALOG.with(|d| d.borrow().clone());
    if let Some(dialog) = dialog {
        unsafe {
            let _ = dialog.Close(windows::Win32::Foundation::E_ABORT);
        }
    }
}
pub fn show_save_dialog(
    owner: HWND,
    default_dir: Option<&Path>,
    default_name: &str,
    video: bool,
) -> Option<PathBuf> {
    unsafe {
        let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED).ok()?;
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dialog.SetOptions(FOS_OVERWRITEPROMPT | FOS_FORCEFILESYSTEM);

        let gif = video && default_name.ends_with(".gif");
        let png_n = to_wide_null(if gif {
            "GIF 动图 (*.gif)"
        } else if video {
            "MP4 视频 (*.mp4)"
        } else {
            "PNG 图像 (*.png)"
        });
        let png_p = to_wide_null(if gif {
            "*.gif"
        } else if video {
            "*.mp4"
        } else {
            "*.png"
        });
        let jpg_n = to_wide_null("JPEG 图像 (*.jpg)");
        let jpg_p = to_wide_null("*.jpg;*.jpeg");
        let bmp_n = to_wide_null("BMP 位图 (*.bmp)");
        let bmp_p = to_wide_null("*.bmp");
        let specs = [
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(png_n.as_ptr()),
                pszSpec: PCWSTR(png_p.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(jpg_n.as_ptr()),
                pszSpec: PCWSTR(jpg_p.as_ptr()),
            },
            COMDLG_FILTERSPEC {
                pszName: PCWSTR(bmp_n.as_ptr()),
                pszSpec: PCWSTR(bmp_p.as_ptr()),
            },
        ];
        let _ = dialog.SetFileTypes(if video { &specs[..1] } else { &specs });
        let _ = dialog.SetFileTypeIndex(1);
        let def_ext = to_wide_null(if gif {
            "gif"
        } else if video {
            "mp4"
        } else {
            "png"
        });
        let _ = dialog.SetDefaultExtension(PCWSTR(def_ext.as_ptr()));
        let fname = to_wide_null(default_name);
        let _ = dialog.SetFileName(PCWSTR(fname.as_ptr()));

        if let Some(dir) = default_dir {
            if dir.is_dir() {
                let dir_w = to_wide_null(&dir.to_string_lossy());
                if let Ok(item) = windows::Win32::UI::Shell::SHCreateItemFromParsingName::<
                    _,
                    _,
                    windows::Win32::UI::Shell::IShellItem,
                >(PCWSTR(dir_w.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&item);
                }
            }
        }

        let prior = IMAGE_DIALOG.with(|d| d.replace((!video).then(|| dialog.clone())));
        let result = dialog.Show(owner);
        IMAGE_DIALOG.with(|d| d.replace(prior));
        if result.is_err() {
            return None;
        }
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = pwstr.to_string().ok()?;
        windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const c_void));
        Some(PathBuf::from(path_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wic_png_encode_decode_roundtrip() {
        let img = BgraImage::new_solid(16, 12, 37, 99, 235, 255);
        let png = encode_png_wic(&img).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let decoded = decode_image_wic(&png).unwrap();
        assert_eq!(decoded.width, 16);
        assert_eq!(decoded.height, 12);
        assert_eq!(decoded.get_rgba(5, 5), Some((37, 99, 235, 255)));
    }

    #[test]
    fn test_image_crop_and_rotate_flip() {
        let mut img = BgraImage::new_solid(4, 2, 10, 20, 30, 255);
        // 标记左上角 (0, 0) 为红色
        img.pixels[0] = 0;
        img.pixels[1] = 0;
        img.pixels[2] = 255;
        let rot90 = img.transformed(1, false, false);
        assert_eq!((rot90.width, rot90.height), (2, 4));
        // 顺时针旋转 90° 后 (0,0) 移至 (1,0)
        assert_eq!(rot90.get_rgba(1, 0), Some((255, 0, 0, 255)));

        let cropped = img.crop(RectPx::new(0, 0, 2, 2)).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(cropped.get_rgba(0, 0), Some((255, 0, 0, 255)));
    }

    #[test]
    fn test_parse_hex_color() {
        assert_eq!(
            parse_hex_color("#2563eb"),
            Some(("#2563EB".to_string(), 37, 99, 235))
        );
        assert_eq!(
            parse_hex_color("#0f8"),
            Some(("#00FF88".to_string(), 0, 255, 136))
        );
        assert_eq!(parse_hex_color("hello"), None);
    }

    #[test]
    fn test_decode_dib_bytes_rejects_overflow_header() {
        let header = BITMAPINFOHEADER {
            biSize: u32::MAX - 8,
            biWidth: 100,
            biHeight: 100,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut raw = vec![0u8; 64];
        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const BITMAPINFOHEADER as *const u8,
                raw.as_mut_ptr(),
                std::mem::size_of::<BITMAPINFOHEADER>(),
            );
        }
        assert!(decode_dib_bytes(&raw).is_none());
    }
}
