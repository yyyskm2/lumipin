//! 共享 D3D11 / Direct2D / DirectWrite / DirectComposition 图形设备与进程工作集修剪。

use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HWND};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_UNIT_MODE_DIPS,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWCP_ROUNDSMALL,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Com::CoFreeUnusedLibrariesEx;
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;

/// 单进程内全部窗口共享的一套 GPU 与排版设备上下文。
#[derive(Clone)]
pub struct SharedGpu {
    pub d3d_device: ID3D11Device,
    pub dxgi_device: IDXGIDevice,
    pub dxgi_factory: IDXGIFactory2,
    pub d2d_factory: ID2D1Factory1,
    pub d2d_device: ID2D1Device,
    pub dwrite_factory: IDWriteFactory,
    pub dcomp_device: IDCompositionDevice,
}

/// 绑定到单个窗口的 DirectComposition + DXGI Premultiplied Alpha 渲染表面。
pub struct WindowRenderSurface {
    pub dc: ID2D1DeviceContext,
    pub swap_chain: IDXGISwapChain1,
    pub target_bitmap: Option<ID2D1Bitmap1>,
    pub dcomp_target: Option<IDCompositionTarget>,
    pub dcomp_visual: IDCompositionVisual,
    pub width_px: u32,
    pub height_px: u32,
    pub dpi: f32,
}

impl SharedGpu {
    /// 创建共享 GPU 设备（硬件加速优先，自动回退 WARP）。
    pub fn new() -> Result<Self, String> {
        unsafe {
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut d3d_device: Option<ID3D11Device> = None;
            let mut create = |flags| {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    None,
                )
            };
            let hw = create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                .or_else(|_| create(D3D11_CREATE_DEVICE_BGRA_SUPPORT));
            if hw.is_err() || d3d_device.is_none() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    None,
                )
                .map_err(|e| format!("D3D11 设备初始化失败（含 WARP 回退）: {e}"))?;
            }
            let d3d_device = d3d_device.ok_or_else(|| "D3D11Device 为空".to_string())?;
            let dxgi_device: IDXGIDevice = d3d_device
                .cast()
                .map_err(|e| format!("获取 IDXGIDevice 失败: {e}"))?;
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter 失败: {e}"))?;
            let dxgi_factory: IDXGIFactory2 = adapter
                .GetParent()
                .map_err(|e| format!("获取 IDXGIFactory2 失败: {e}"))?;

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory 失败: {e}"))?;
            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_device)
                .map_err(|e| format!("D2D CreateDevice 失败: {e}"))?;
            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory 失败: {e}"))?;
            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice 失败: {e}"))?;

            Ok(Self {
                d3d_device,
                dxgi_device,
                dxgi_factory,
                d2d_factory,
                d2d_device,
                dwrite_factory,
                dcomp_device,
            })
        }
    }

    /// 为指定窗口创建 DirectComposition 透明合成表面。
    pub fn create_surface(
        &self,
        hwnd: HWND,
        width_px: u32,
        height_px: u32,
        dpi: f32,
    ) -> Result<WindowRenderSurface, String> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        let safe_dpi = dpi.max(96.0);
        unsafe {
            let dc = self
                .d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .map_err(|e| format!("CreateDeviceContext 失败: {e}"))?;
            dc.SetDpi(safe_dpi, safe_dpi);
            dc.SetUnitMode(D2D1_UNIT_MODE_DIPS);

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: BOOL(0),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swap_chain = self
                .dxgi_factory
                .CreateSwapChainForComposition(&self.d3d_device, &desc, None)
                .map_err(|e| format!("CreateSwapChainForComposition 失败: {e}"))?;

            let target_bitmap = bind_swap_chain_target(&dc, &swap_chain, safe_dpi)?;
            let dcomp_target = self
                .dcomp_device
                .CreateTargetForHwnd(hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd 失败: {e}"))?;
            let dcomp_visual = self
                .dcomp_device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual 失败: {e}"))?;
            dcomp_visual
                .SetContent(&swap_chain)
                .map_err(|e| format!("SetContent 失败: {e}"))?;
            dcomp_target
                .SetRoot(&dcomp_visual)
                .map_err(|e| format!("SetRoot 失败: {e}"))?;
            self.dcomp_device
                .Commit()
                .map_err(|e| format!("DComp Commit 失败: {e}"))?;

            Ok(WindowRenderSurface {
                dc,
                swap_chain,
                target_bitmap: Some(target_bitmap),
                dcomp_target: Some(dcomp_target),
                dcomp_visual,
                width_px: w,
                height_px: h,
                dpi: safe_dpi,
            })
        }
    }

    /// 将 BGRA32 内存像素上传为指定 DeviceContext 可绘制的 D2D 位图。
    pub fn create_bitmap_bgra(
        dc: &ID2D1DeviceContext,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<ID2D1Bitmap1, String> {
        Self::upload_rows(dc, width, height, width, bgra)
    }

    /// 分配可按脏矩形局部 `CopyFromMemory` 更新的空 BGRA32 D2D 位图（供局部预览贴片复用）。
    pub fn create_empty_bitmap_bgra(
        dc: &ID2D1DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<ID2D1Bitmap1, String> {
        if width == 0 || height == 0 {
            return Err("空位图尺寸不合法".to_string());
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        unsafe {
            dc.CreateBitmap(D2D_SIZE_U { width, height }, None, 0, &props)
                .map_err(|e| format!("CreateBitmap(empty) 失败: {e}"))
        }
    }
    /// 复用虚拟桌面的行距，避免每块显示器再裁剪一份像素。
    pub(crate) fn upload_rows(
        dc: &ID2D1DeviceContext,
        width: u32,
        height: u32,
        stride: u32,
        bgra: &[u8],
    ) -> Result<ID2D1Bitmap1, String> {
        let pitch = stride.checked_mul(4).ok_or("位图行距溢出")?;
        let expected = height.saturating_sub(1) as u64 * pitch as u64 + width as u64 * 4;
        if (bgra.len() as u64) < expected || width == 0 || height == 0 || stride < width {
            return Err("BGRA 位图缓冲区尺寸不合法".to_string());
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        unsafe {
            dc.CreateBitmap(
                D2D_SIZE_U { width, height },
                Some(bgra.as_ptr() as *const c_void),
                pitch,
                &props,
            )
            .map_err(|e| format!("CreateBitmap 失败: {e}"))
        }
    }

    pub fn device_lost(&self) -> bool {
        unsafe { self.d3d_device.GetDeviceRemovedReason().is_err() }
    }
    /// 修剪 DXGI 显存缓存与进程工作集，促使其回落至温态低占用基线。
    pub fn trim_memory(&self) {
        self.trim_graphics();
        trim_working_set_only();
    }
    /// 活动录屏仍在使用编码与音频缓冲，退出截图时只修剪图形缓存。
    pub fn trim_graphics(&self) {
        unsafe {
            if let Ok(dxgi3) = self.dxgi_device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }

    /// 彻底冲刷 D3D11 命令队列、修剪 DXGI 显存缓存并按层级释放全部 GPU COM 对象，
    /// 随后卸载未使用的 COM DLL 并回收工作集，使长时间闲置态独立显存归零。
    pub fn release_and_reclaim(self) {
        let Self {
            d3d_device,
            dxgi_device,
            dxgi_factory,
            d2d_factory,
            d2d_device,
            dwrite_factory,
            dcomp_device,
        } = self;
        unsafe {
            if let Ok(ctx) = d3d_device.GetImmediateContext() {
                ctx.ClearState();
                ctx.Flush();
                drop(ctx);
            }
            if let Ok(dxgi3) = dxgi_device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
        drop(dcomp_device);
        drop(d2d_device);
        drop(d2d_factory);
        drop(dwrite_factory);
        drop(dxgi_factory);
        drop(dxgi_device);
        drop(d3d_device);
        reclaim_idle_memory();
    }
}

impl WindowRenderSurface {
    /// 在窗口尺寸或 DPI 变化时无闪烁调整 SwapChain。
    pub fn resize(&mut self, width_px: u32, height_px: u32, dpi: f32) -> Result<(), String> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        let safe_dpi = dpi.max(96.0);
        let same = self.width_px == w && self.height_px == h;
        unsafe {
            if same && self.target_bitmap.is_some() {
                if self.dpi != safe_dpi {
                    self.dc.SetDpi(safe_dpi, safe_dpi);
                    self.dpi = safe_dpi;
                }
                return Ok(());
            }
            self.dc.SetTarget(None);
            self.target_bitmap = None;
            if !same {
                if let Err(e) = self.swap_chain.ResizeBuffers(
                    2,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                ) {
                    self.target_bitmap = Some(bind_swap_chain_target(
                        &self.dc,
                        &self.swap_chain,
                        self.dpi,
                    )?);
                    return Err(format!("窗口尺寸调整失败 {e}"));
                }
                self.width_px = w;
                self.height_px = h;
            }
            self.dc.SetDpi(safe_dpi, safe_dpi);
            self.dpi = safe_dpi;
            self.target_bitmap = Some(bind_swap_chain_target(
                &self.dc,
                &self.swap_chain,
                safe_dpi,
            )?);
        }
        Ok(())
    }
    /// 视觉树已在创建时提交，更新交换链内容无需再次提交整棵树。
    pub fn present(&self, _gpu: &SharedGpu) -> Result<(), String> {
        unsafe {
            self.swap_chain
                .Present(1, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0))
                .ok()
                .map_err(|e| format!("图形呈现失败 {e}"))
        }
    }
}

unsafe fn bind_swap_chain_target(
    dc: &ID2D1DeviceContext,
    swap_chain: &IDXGISwapChain1,
    dpi: f32,
) -> Result<ID2D1Bitmap1, String> {
    let surface: IDXGISurface = swap_chain
        .GetBuffer(0)
        .map_err(|e| format!("SwapChain GetBuffer 失败: {e}"))?;
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        ..Default::default()
    };
    let bmp = dc
        .CreateBitmapFromDxgiSurface(&surface, Some(&props))
        .map_err(|e| format!("CreateBitmapFromDxgiSurface 失败: {e}"))?;
    dc.SetTarget(&bmp);
    Ok(bmp)
}

/// 对无边框工具窗口启用 Win11 原生浅色模式 + DWM Acrylic 亚克力磨砂 + 原生圆角（与 Lumina 风格统一）。
pub fn apply_lumina_acrylic_style(hwnd: HWND, small_corner: bool) {
    unsafe {
        let dark = BOOL(0);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
        let backdrop = DWMSBT_TRANSIENTWINDOW;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const c_void,
            std::mem::size_of_val(&backdrop) as u32,
        );
        let corner = if small_corner {
            DWMWCP_ROUNDSMALL
        } else {
            DWMWCP_ROUND
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

/// 构造标准 D2D RGBA 浮点颜色。
pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

/// 修剪当前进程工作集（无需 GPU 引用时的独立便捷函数）。
pub fn trim_working_set_only() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

/// 深度回收闲置内存：立即卸载未被引用的进程内 COM 组件并修剪进程工作集。
pub fn reclaim_idle_memory() {
    unsafe {
        CoFreeUnusedLibrariesEx(0, 0);
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "真实创建、释放并重建 D3D11/D2D/DComp 共享设备"]
    fn shared_gpu_release_and_reinit_roundtrip() {
        let gpu1 = SharedGpu::new().expect("首次创建 SharedGpu 应成功");
        assert!(!gpu1.device_lost());
        gpu1.release_and_reclaim();

        let gpu2 = SharedGpu::new().expect("闲置释放后重建 SharedGpu 应成功");
        assert!(!gpu2.device_lost());
        gpu2.release_and_reclaim();
    }
}
