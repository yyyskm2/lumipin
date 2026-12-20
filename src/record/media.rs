//! 单个写入器串行交织音视频。分配器跟踪在途表面，避免提前覆盖编码输入。
use super::Options;
use std::path::Path;
use windows::core::{Interface, Result, GUID, HSTRING};
use windows::Win32::{Graphics::Direct3D11::*, Media::MediaFoundation::*};

pub(super) struct Runtime;
impl Runtime {
    pub fn new() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

pub(super) unsafe fn device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0;
    let mut manager = None;
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.unwrap();
    manager.ResetDevice(device, token)?;
    Ok(manager)
}

fn pair(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

pub(super) unsafe fn video_type(subtype: GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    let ty = MFCreateMediaType()?;
    ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
    ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    ty.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
    ty.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
    ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
    ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, 2)?;
    ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    if subtype == MFVideoFormat_H264 || subtype == MFVideoFormat_HEVC {
        let bitrate = (w as u64
            * h as u64
            * match fps {
                30 => 4,
                120 => 9,
                _ => 6,
            })
        .clamp(2_000_000, 48_000_000);
        ty.SetUINT32(&MF_MT_AVG_BITRATE, bitrate as u32)?;
        ty.SetUINT32(
            &MF_MT_MPEG2_PROFILE,
            if subtype == MFVideoFormat_HEVC {
                eAVEncH265VProfile_Main_420_8.0 as u32
            } else {
                eAVEncH264VProfile_High.0 as u32
            },
        )?;
    }
    Ok(ty)
}
pub(super) unsafe fn audio_type(encode: bool) -> Result<IMFMediaType> {
    let ty = MFCreateMediaType()?;
    ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    ty.SetGUID(
        &MF_MT_SUBTYPE,
        if encode {
            &MFAudioFormat_AAC
        } else {
            &MFAudioFormat_PCM
        },
    )?;
    ty.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    ty.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
    ty.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    ty.SetUINT32(
        &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
        if encode { 24_000 } else { 192_000 },
    )?;
    if !encode {
        ty.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
    }
    Ok(ty)
}

/// 只在进入录屏时枚举，必须同时有硬件编码和本地解码能力。
pub(super) unsafe fn hevc_available() -> bool {
    let hevc = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let nv12 = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    for (category, flags, input, output) in [
        (
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE,
            &nv12,
            &hevc,
        ),
        (MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, &hevc, &nv12),
    ] {
        let mut ptr = std::ptr::null_mut();
        let mut n = 0;
        if MFTEnumEx(category, flags, Some(input), Some(output), &mut ptr, &mut n).is_err() {
            return false;
        }
        for i in 0..n {
            drop((*ptr.add(i as usize)).take());
        }
        windows::Win32::System::Com::CoTaskMemFree(Some(ptr.cast()));
        if n == 0 {
            return false;
        }
    }
    true
}
pub(super) struct Writer {
    sink: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    allocator: IMFVideoSampleAllocatorEx,
    context: ID3D11DeviceContext,
    pub hardware: bool,
    pub longest_write: std::cell::Cell<i64>,
}
impl Writer {
    pub unsafe fn open(
        dev: &ID3D11Device,
        opts: &Options,
        path: &Path,
        hardware: bool,
    ) -> Result<Self> {
        let manager = device_manager(dev)?;
        let (w, h) = opts.size();
        let input = video_type(MFVideoFormat_NV12, w, h, opts.fps)?;
        let mut raw = std::ptr::null_mut();
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
        let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
        allocator.SetDirectXManager(&manager)?;
        allocator.InitializeSampleAllocatorEx(2, 12, None, &input)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.unwrap();
        // 兼容编码器默认会对画面重排，低延迟模式避免首帧比音轨晚一帧。
        attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            u32::from(hardware),
        )?;
        attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)?;
        let video = sink.AddStream(&video_type(
            if opts.hevc {
                MFVideoFormat_HEVC
            } else {
                MFVideoFormat_H264
            },
            w,
            h,
            opts.fps,
        )?)?;
        let audio = if opts.sound {
            let id = sink.AddStream(&audio_type(true)?)?;
            sink.SetInputMediaType(id, &audio_type(false)?, None)?;
            Some(id)
        } else {
            None
        };
        sink.SetInputMediaType(video, &input, None)?;
        sink.BeginWriting()?;
        let hardware = sink.cast::<IMFSinkWriterEx>().is_ok_and(|ex| {
            (0..4).any(|i| {
                let mut transform = None;
                let mut category = GUID::zeroed();
                ex.GetTransformForStream(video, i, Some(&mut category), &mut transform)
                    .is_ok()
                    && category == MFT_CATEGORY_VIDEO_ENCODER
                    && transform.is_some_and(|t| {
                        t.GetAttributes()
                            .and_then(|a| a.GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute))
                            .is_ok()
                    })
            })
        });
        Ok(Self {
            sink,
            video,
            audio,
            allocator,
            context: dev.GetImmediateContext()?,
            hardware,
            longest_write: std::cell::Cell::new(0),
        })
    }

    unsafe fn submit(&self, id: u32, sample: &IMFSample) -> Result<()> {
        let start = super::now();
        let result = self.sink.WriteSample(id, sample);
        self.longest_write
            .set(self.longest_write.get().max(super::now() - start));
        result
    }

    pub unsafe fn video(&self, tex: &ID3D11Texture2D, start: i64, end: i64) -> Result<()> {
        if end <= start {
            return Ok(());
        }
        let sample = self.allocator.AllocateSample()?;
        let buf = sample.GetBufferByIndex(0)?;
        let surface = buf.cast::<IMFDXGIBuffer>()?;
        let mut raw = std::ptr::null_mut();
        surface.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
        let out = ID3D11Texture2D::from_raw(raw);
        self.context.CopySubresourceRegion(
            &out,
            surface.GetSubresourceIndex()?,
            0,
            0,
            0,
            tex,
            0,
            None,
        );
        buf.SetCurrentLength(buf.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
        sample.SetSampleTime(start)?;
        sample.SetSampleDuration(end - start)?;
        self.submit(self.video, &sample)
    }

    pub unsafe fn pcm(&self, data: &[i16], start: i64, end: i64) -> Result<()> {
        let Some(id) = self.audio else { return Ok(()) };
        let bytes = std::mem::size_of_val(data) as u32;
        let buf = MFCreateMemoryBuffer(bytes)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), p, bytes as usize);
        buf.Unlock()?;
        buf.SetCurrentLength(bytes)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(start)?;
        sample.SetSampleDuration(end - start)?;
        self.submit(id, &sample)
    }

    pub unsafe fn finish(self) -> Result<()> {
        self.sink.Finalize()
    }
}

pub(super) unsafe fn inspect(path: &Path) -> Result<(u32, u32)> {
    inspect_with_duration(path).map(|(size, _)| size)
}
pub(super) unsafe fn inspect_with_duration(path: &Path) -> Result<((u32, u32), Option<u64>)> {
    let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)?;
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let ty = r.GetNativeMediaType(stream, 0)?;
    let size = visible_size(&ty)?;
    let mut sample = None;
    let mut flags = 0;
    r.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))?;
    if sample.is_none() {
        return Err(windows::core::Error::from(MF_E_INVALID_FILE_FORMAT));
    }
    let duration = r
        .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        .ok()
        .and_then(|v| u64::try_from(&v).ok());
    Ok((size, duration))
}

/// HEVC 可能将 360 行编码到 384 行表面，用户实际看到的尺寸来自显示区域属性。
pub(super) unsafe fn visible_size(ty: &IMFMediaType) -> Result<(u32, u32)> {
    let pair = ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (w, h) = ((pair >> 32) as u32, pair as u32);
    for attr in [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE] {
        let mut data = [0u8; 16];
        if ty.GetBlob(&attr, &mut data, None).is_ok() {
            let a = u32::from_le_bytes(data[8..12].try_into().unwrap());
            let b = u32::from_le_bytes(data[12..16].try_into().unwrap());
            if (1..=w).contains(&a) && (1..=h).contains(&b) {
                return Ok((a, b));
            }
        }
    }
    Ok((w, h))
}
