//! 系统 Media Engine 管理音频时钟和解码，视频仅绘制到当前窗口客户区。
use super::media::{device_manager, Runtime};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use windows::{
    core::{implement, Interface, Result, BSTR},
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::Direct3D11::ID3D11Device,
        Media::MediaFoundation::*,
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
    },
};

#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<AtomicBool>);
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _p1: usize, _p2: u32) -> Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.0.store(true, Ordering::Release);
        }
        Ok(())
    }
}

pub(super) struct Player {
    pub engine: IMFMediaEngine,
    failed: Arc<AtomicBool>,
    _mf: Runtime,
    _com: crate::win::ComGuard,
}
impl Player {
    pub unsafe fn new(
        dev: &ID3D11Device,
        hwnd: HWND,
        path: &Path,
    ) -> std::result::Result<Self, String> {
        let com =
            crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)?;
        Self::open(dev, hwnd, path, com).map_err(|e| format!("视频预览失败 {e}"))
    }
    unsafe fn open(
        dev: &ID3D11Device,
        hwnd: HWND,
        path: &Path,
        com: crate::win::ComGuard,
    ) -> Result<Self> {
        let mf = Runtime::new()?;
        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let failed = Arc::new(AtomicBool::new(false));
        let notify: IMFMediaEngineNotify = Notify(failed.clone()).into();
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs = attrs.unwrap();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attrs.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, hwnd.0 as u64)?;
        attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &device_manager(dev)?)?;
        let engine = factory.CreateInstance(0, &attrs)?;
        let player = Self {
            engine,
            failed,
            _mf: mf,
            _com: com,
        };
        player.engine.SetAutoPlay(false)?;
        player
            .engine
            .SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)?;
        let path = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace('%', "%25")
            .replace('#', "%23")
            .replace(' ', "%20");
        player
            .engine
            .SetSource(&BSTR::from(format!("file:///{path}")))?;
        player.engine.Load()?;
        Ok(player)
    }
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub unsafe fn resize(&self, w: i32, h: i32, scale: f32, pan: &mut (i32, i32)) {
        if let Ok(ex) = self.engine.cast::<IMFMediaEngineEx>() {
            let (mut sw, mut sh) = (0, 0);
            if self
                .engine
                .GetNativeVideoSize(Some(&mut sw), Some(&mut sh))
                .is_err()
                || sw == 0
                || sh == 0
            {
                return;
            }
            let factor = if scale > 0. {
                scale
            } else {
                (w as f32 / sw as f32).min(h as f32 / sh as f32)
            };
            let (width, height) = (
                ((sw as f32 * factor) as i32).max(1),
                ((sh as f32 * factor) as i32).max(1),
            );
            let (dw, dh) = (width.min(w), height.min(h));
            let (x, y) = ((w - dw) / 2, (h - dh) / 2);
            let (cx, cy) = ((width - dw) / 2, (height - dh) / 2);
            pan.0 = pan.0.clamp(-cx, cx);
            pan.1 = pan.1.clamp(-cy, cy);
            let src = MFVideoNormalizedRect {
                left: (cx + pan.0) as f32 / width as f32,
                top: (cy + pan.1) as f32 / height as f32,
                right: (cx + pan.0 + dw) as f32 / width as f32,
                bottom: (cy + pan.1 + dh) as f32 / height as f32,
            };
            let _ = ex.UpdateVideoStream(
                Some(&src),
                Some(&RECT {
                    left: x,
                    top: y,
                    right: x + dw,
                    bottom: y + dh,
                }),
                None,
            );
        }
    }
    pub unsafe fn toggle(&self) {
        if self.engine.IsPaused().as_bool() || self.engine.IsEnded().as_bool() {
            if self.engine.IsEnded().as_bool() {
                let _ = self.engine.SetCurrentTime(0.);
            }
            let _ = self.engine.Play();
        } else {
            let _ = self.engine.Pause();
        }
    }
    pub unsafe fn seek(&self, value: f64) {
        let d = self.engine.GetDuration();
        if d.is_finite() && d > 0. {
            let _ = self.engine.SetCurrentTime(value.clamp(0., d));
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}
