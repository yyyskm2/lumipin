//! 在整屏 WGC 帧上先精确截取物理像素，再在 GPU 上转换为 BT.709 NV12。
use super::Options;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use windows::{
    core::{factory, Error, Interface, Result},
    Foundation::{EventRegistrationToken, TypedEventHandler},
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{BOOL, E_FAIL, POINT},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL},
        },
        System::WinRT::{Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop},
    },
};

pub(super) fn high_refresh(region: crate::coords::RectPx) -> bool {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let mon = MonitorFromPoint(
            POINT {
                x: region.left,
                y: region.top,
            },
            MONITOR_DEFAULTTONULL,
        );
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of_val(&info) as u32;
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        GetMonitorInfoW(mon, &mut info.monitorInfo).as_bool()
            && EnumDisplaySettingsW(
                windows::core::PCWSTR(info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
            .as_bool()
            && mode.dmDisplayFrequency >= 119
    }
}
pub(super) struct Converter {
    ctx: ID3D11DeviceContext,
    video: ID3D11VideoContext1,
    processor: ID3D11VideoProcessor,
    crop: ID3D11Texture2D,
    input: ID3D11VideoProcessorInputView,
    output: ID3D11VideoProcessorOutputView,
    pub last: ID3D11Texture2D,
    area: D3D11_BOX,
    pub hdr: Option<super::hdr::Map>,
}
impl Converter {
    pub unsafe fn new(dev: &ID3D11Device, opts: &Options) -> Result<Self> {
        let ctx = dev.GetImmediateContext()?;
        let lock = ctx.cast::<ID3D11Multithread>()?;
        let _ = lock.SetMultithreadProtected(true);
        let video = ctx.cast::<ID3D11VideoContext1>()?;
        let vd = dev.cast::<ID3D11VideoDevice>()?;
        let (w, h) = opts.size();
        let rate = DXGI_RATIONAL {
            Numerator: opts.fps,
            Denominator: 1,
        };
        let en = vd.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: w,
            InputHeight: h,
            OutputFrameRate: rate,
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        })?;
        let processor = vd.CreateVideoProcessor(&en, 0)?;
        let texture = |format, flags| -> Result<ID3D11Texture2D> {
            let mut t = None;
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BindFlags: flags,
                    ..Default::default()
                },
                None,
                Some(&mut t),
            )?;
            Ok(t.unwrap())
        };
        let crop = texture(DXGI_FORMAT_B8G8R8A8_UNORM, 0)?;
        let last = texture(DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 as u32)?;
        let mut input = None;
        vd.CreateVideoProcessorInputView(
            &crop,
            &en,
            &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            },
            Some(&mut input),
        )
        .map_err(|e| Error::new(e.code(), "输入视图不受支持"))?;
        let mut output = None;
        vd.CreateVideoProcessorOutputView(
            &last,
            &en,
            &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            },
            Some(&mut output),
        )
        .map_err(|e| Error::new(e.code(), "NV12 视频输出不受支持"))?;
        video.VideoProcessorSetStreamFrameFormat(
            &processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        video.VideoProcessorSetStreamColorSpace1(
            &processor,
            0,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        );
        video.VideoProcessorSetOutputColorSpace1(
            &processor,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        );
        let left = (opts.region.left - opts.screen.left) as u32;
        let top = (opts.region.top - opts.screen.top) as u32;
        let area = D3D11_BOX {
            left,
            top,
            right: left + w,
            bottom: top + h,
            front: 0,
            back: 1,
        };
        Ok(Self {
            ctx,
            video,
            processor,
            crop,
            input: input.unwrap(),
            output: output.unwrap(),
            last,
            area,
            hdr: None,
        })
    }

    pub unsafe fn convert(&self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        source.GetDesc(&mut desc);
        if desc.Width < self.area.right
            || desc.Height < self.area.bottom
            || desc.Format
                != if self.hdr.is_some() {
                    DXGI_FORMAT_R16G16B16A16_FLOAT
                } else {
                    DXGI_FORMAT_B8G8R8A8_UNORM
                }
        {
            return Err(Error::new(E_FAIL, "画面尺寸或颜色格式已更改"));
        }
        if let Some(map) = &self.hdr {
            let lock = self.ctx.cast::<ID3D11Multithread>()?;
            lock.Enter();
            map.draw(&self.ctx, source, &self.area, &self.crop);
            lock.Leave();
        } else {
            self.ctx
                .CopySubresourceRegion(&self.crop, 0, 0, 0, 0, source, 0, Some(&self.area));
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            pInputSurface: std::mem::ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        };
        let result = self.video.VideoProcessorBlt(
            &self.processor,
            &self.output,
            0,
            std::slice::from_ref(&stream),
        );
        std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
        result
    }
}

pub(super) struct Source {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrival: EventRegistrationToken,
    closed: EventRegistrationToken,
    gone: Arc<AtomicBool>,
    pub default_interval: bool,
}
impl Source {
    pub unsafe fn prepare(
        dev: &ID3D11Device,
        opts: &Options,
        converter: &mut Converter,
    ) -> Result<Self> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(Error::new(E_FAIL, "当前系统无法使用 Windows 屏幕捕获"));
        }
        let monitor = MonitorFromPoint(
            POINT {
                x: opts.region.left,
                y: opts.region.top,
            },
            MONITOR_DEFAULTTONULL,
        );
        let dxgi = dev.cast::<IDXGIDevice>()?;
        let adapter = dxgi.GetAdapter()?;
        let factory2 = adapter.GetParent::<IDXGIFactory1>()?;
        let mut found = false;
        for i in 0..16 {
            let Ok(a) = factory2.EnumAdapters1(i) else {
                break;
            };
            for j in 0..32 {
                let Ok(output) = a.EnumOutputs(j) else { break };
                let desc = output.cast::<IDXGIOutput6>()?.GetDesc1()?;
                if desc.Monitor == monitor {
                    let r = desc.DesktopCoordinates;
                    if crate::coords::RectPx::new(r.left, r.top, r.right, r.bottom) != opts.screen {
                        return Err(Error::new(E_FAIL, "显示布局已改变，请重新框选"));
                    }
                    if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                        let white = super::hdr::white(&desc.DeviceName)?;
                        if converter.hdr.as_ref().is_none_or(|m| m.white != white) {
                            let (w, h) = opts.size();
                            converter.hdr =
                                Some(super::hdr::Map::new(dev, w, h, white).map_err(|e| {
                                    Error::new(e.code(), "显卡不支持 HDR 转换，请切换到 SDR 后重试")
                                })?);
                        }
                    } else {
                        converter.hdr = None;
                    }
                    found = true;
                    break;
                }
            }
            if found {
                break;
            }
        }
        if !found {
            return Err(Error::new(E_FAIL, "找不到框选的显示器，请重新选择"));
        }
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor)?;
        let size = item.Size()?;
        if size.Width != opts.screen.width() || size.Height != opts.screen.height() {
            return Err(Error::new(E_FAIL, "屏幕分辨率改变，请重新选择"));
        }
        let device = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast::<IDirect3DDevice>()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            if converter.hdr.is_some() {
                DirectXPixelFormat::R16G16B16A16Float
            } else {
                DirectXPixelFormat::B8G8R8A8UIntNormalized
            },
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let thread = std::thread::current();
        let arrival = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            thread.unpark();
            Ok(())
        }))?;
        let gone = Arc::new(AtomicBool::new(false));
        let ended = gone.clone();
        let closed = item.Closed(&TypedEventHandler::new(move |_, _| {
            ended.store(true, Ordering::Release);
            Ok(())
        }))?;
        let source = Self {
            item,
            pool,
            session,
            arrival,
            closed,
            gone,
            default_interval: false,
        };
        Ok(source)
    }
    /// 只在用户明确确认或继续时启动，准备期间不读取任何帧。
    pub fn start(mut self, opts: &Options) -> Result<Self> {
        if self.gone.load(Ordering::Acquire) {
            return Err(Error::new(E_FAIL, "屏幕已断开，请重新选择"));
        }
        self.session.SetIsCursorCaptureEnabled(opts.cursor)?;
        // 144 Hz 等屏幕使用系统默认间隔可能每三次刷新才送一帧（48 fps）。
        // 高刷屏上交由媒体时钟限帧，旧版 WGC 不支持设置时沿用系统间隔。
        if opts.fps == 120 || (opts.fps == 60 && high_refresh(opts.region)) {
            self.default_interval = self
                .session
                .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 })
                .is_err();
        }
        self.session.StartCapture()?;
        Ok(self)
    }
    pub fn next(&self, opts: &Options) -> Result<Option<Frame>> {
        if self.gone.load(Ordering::Acquire) {
            return Err(Error::new(E_FAIL, "目标屏幕已断开"));
        }
        let frame = match self.pool.TryGetNextFrame() {
            Ok(v) => Frame(v),
            Err(e)
                if e.code().is_ok() || e.code() == windows::core::HRESULT(0x80004003u32 as i32) =>
            {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        let size = frame.0.ContentSize()?;
        if size.Width != opts.screen.width() || size.Height != opts.screen.height() {
            return Err(Error::new(E_FAIL, "录制中显示尺寸已改变"));
        }
        Ok(Some(frame))
    }
}
pub(super) struct Frame(Direct3D11CaptureFrame);
impl Frame {
    pub fn time(&self) -> Result<i64> {
        Ok(self.0.SystemRelativeTime()?.Duration)
    }
    pub unsafe fn texture(&self) -> Result<ID3D11Texture2D> {
        self.0
            .Surface()?
            .cast::<IDirect3DDxgiInterfaceAccess>()?
            .GetInterface()
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrival);
        let _ = self.item.RemoveClosed(self.closed);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
