//! 预览导出使用独立读取器。只将选定区间重新编码，避免把区间外样本发送出去。
use super::{
    media,
    storage::{self, Published, Transfer},
    SECOND,
};
use std::{path::Path, sync::atomic::Ordering};
use windows::{
    core::{w, Error, Interface, Result, GUID, HSTRING, PROPVARIANT},
    Win32::{
        Foundation::{E_FAIL, GENERIC_WRITE},
        Graphics::Imaging::*,
        Media::MediaFoundation::*,
        System::Com::{
            CoCreateGuid, CoCreateInstance, StructuredStorage::InitPropVariantFromBuffer,
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        },
    },
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Range {
    pub start: i64,
    pub end: i64,
}
impl Range {
    fn audio(self, t: i64, bytes: u32) -> Option<(u32, u32, i64, i64)> {
        // 只取完整的双声道采样帧，前端向上取整，末端向下取整。
        let a = ((self.start - t).max(0) * 48000 + SECOND - 1) / SECOND;
        let b = (((self.end - t).max(0) * 48000) / SECOND).min(bytes as i64 / 4);
        if b <= a {
            return None;
        }
        Some((
            (4 * a) as u32,
            (4 * (b - a)) as u32,
            (t + a * SECOND / 48000 - self.start).max(0),
            (b - a) * SECOND / 48000,
        ))
    }
}
fn err(text: &str) -> Error {
    Error::new(E_FAIL, text)
}
pub(super) fn export(
    src: &Path,
    dst: &Path,
    range: Range,
    gif: Option<u32>,
    replace: bool,
    cancel: &Transfer,
) -> std::io::Result<Published> {
    cancel.check()?;
    if range.start < 0 || range.end <= range.start {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let _com = crate::win::ComGuard::enter(COINIT_MULTITHREADED).map_err(std::io::Error::other)?;
    let _mf = media::Runtime::new().map_err(std::io::Error::other)?;
    let id = unsafe { CoCreateGuid() }.map_err(std::io::Error::other)?;
    let tmp = dst.with_file_name(format!(
        ".lumipin-{id:?}.{}",
        if gif.is_some() { "gif" } else { "mp4" }
    ));
    let folder = dst.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(folder)?;
    storage::check_space(dst, 1024 * 1024)?;
    let parent = folder.canonicalize()?;
    if super::storage::root()
        .canonicalize()
        .is_ok_and(|d| parent.starts_with(d))
    {
        return Err(std::io::Error::other("请另选导出目录"));
    }
    let result = (|| unsafe {
        if let Some(limit) = gif {
            animated(src, &tmp, range, limit, cancel)?;
        } else {
            trim(src, &tmp, range, cancel)?;
            let (_, duration) = media::inspect_with_duration(&tmp)
                .map_err(|e| Error::new(e.code(), "导出后读取视频失败"))?;
            // 容器时间允许少量 AAC 尾包填充，但不能发布明显越界的片段。
            if duration.is_none_or(|d| d.abs_diff((range.end - range.start) as u64) > 500_000) {
                return Err(err("选段时长校验失败，已保留原片"));
            }
        }
        Ok::<_, Error>(())
    })()
    .map_err(std::io::Error::other)
    .and_then(|()| storage::publish(&tmp, dst, replace, cancel));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

unsafe fn read_video(r: &IMFSourceReader, stream: u32, subtype: GUID) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
    r.SetCurrentMediaType(stream, None, &t)?;
    r.GetCurrentMediaType(stream)
}
unsafe fn jump(r: &IMFSourceReader, t: i64) -> Result<()> {
    if t > 0 {
        r.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(t))?;
    }
    Ok(())
}
/// HEVC 解码器可能返回对齐后的表面。先裁亮度平面，再从原始 UV 偏移复制色度平面。
unsafe fn crop_nv12(
    buf: &IMFMediaBuffer,
    coded: (u32, u32),
    visible: (u32, u32),
) -> Result<IMFMediaBuffer> {
    let (w, h) = (visible.0 as usize, visible.1 as usize);
    let (pitch, rows) = (coded.0 as usize, coded.1 as usize);
    if w > pitch
        || h > rows
        || pitch > 16384
        || rows > 16384
        || w == 0
        || h == 0
        || (w | h | pitch | rows) & 1 != 0
    {
        return Err(err("无法裁去视频填充区"));
    }
    let bytes = (w * h * 3 / 2) as u32;
    let result = MFCreateMemoryBuffer(bytes)?;
    let (mut src, mut dst, mut len) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
    buf.Lock(&mut src, None, Some(&mut len))?;
    if src.is_null() || len as usize != pitch * rows * 3 / 2 {
        buf.Unlock()?;
        return Err(err("解码器返回的 NV12 行距不受支持"));
    }
    if let Err(e) = result.Lock(&mut dst, None, None) {
        buf.Unlock()?;
        return Err(e);
    }
    for i in 0..h + h / 2 {
        let y = if i < h { i } else { rows + i - h };
        std::ptr::copy_nonoverlapping(src.add(y * pitch), dst.add(i * w), w);
    }
    let unlock = result.Unlock();
    buf.Unlock()?;
    unlock?;
    result.SetCurrentLength(bytes)?;
    Ok(result)
}

unsafe fn trim(src: &Path, dst: &Path, range: Range, cancel: &Transfer) -> Result<()> {
    let r = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), None)?;
    let mut vid = None;
    let mut aud = None;
    for i in 0..4 {
        let Ok(t) = r.GetNativeMediaType(i, 0) else {
            break;
        };
        let kind = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
        if kind == MFMediaType_Video {
            vid = Some(i)
        }
        if kind == MFMediaType_Audio {
            aud = Some(i)
        }
    }
    let v = vid.ok_or_else(|| err("缺少视频轨"))?;
    let input = read_video(&r, v, MFVideoFormat_NV12)
        .map_err(|e| Error::new(e.code(), "缺少 NV12 解码支持"))?;
    let visible = media::visible_size(&r.GetNativeMediaType(v, 0)?)?;
    let size = input.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let mut coded = ((size >> 32) as u32, size as u32);
    // 读取器报告的是整段平均帧率，静止段可能只有 2 fps。为两端声明相同
    // 的标称帧率，避免自动插入帧率转换器，实际节奏以样本的时间和时长为准。
    let fps = if input
        .GetUINT64(&MF_MT_FRAME_RATE)
        .is_ok_and(|r| (r >> 32) > 60 * u64::from(r as u32))
    {
        120
    } else {
        60
    };
    input.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 1)?;
    let attrs = attrs.unwrap();
    attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
    attrs.SetUINT32(&MF_XVP_DISABLE_FRC, 1)?;
    attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
    let out = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &attrs)?;
    let video = out.AddStream(&media::video_type(
        MFVideoFormat_H264,
        visible.0,
        visible.1,
        fps,
    )?)?;
    let audio = if let Some(a) = aud {
        let pcm = media::audio_type(false)?;
        r.SetCurrentMediaType(a, None, &pcm)?;
        let i = out.AddStream(&media::audio_type(true)?)?;
        out.SetInputMediaType(i, &pcm, None)?;
        Some(i)
    } else {
        None
    };
    let output_input = if coded == visible {
        input
    } else {
        media::video_type(MFVideoFormat_NV12, visible.0, visible.1, fps)?
    };
    out.SetInputMediaType(video, &output_input, None)
        .map_err(|e| Error::new(e.code(), "选段视频格式不支持"))?;
    out.BeginWriting()
        .map_err(|e| Error::new(e.code(), "选段编码器未能启动"))?;
    jump(&r, range.start).map_err(|e| Error::new(e.code(), "无法定位至选段起点"))?;
    let mut have_video = false;
    let (mut done_v, mut done_a) = (false, aud.is_none());
    while !done_v || !done_a {
        if cancel.cancelled.load(Ordering::Acquire) {
            return Err(err("导出已取消"));
        }
        let (mut i, mut flags, mut pts, mut sample) = (0, 0, 0, None);
        r.ReadSample(
            if done_a {
                v
            } else if done_v {
                aud.ok_or_else(|| err("音轨缺失"))?
            } else {
                MF_SOURCE_READER_ANY_STREAM.0 as u32
            },
            0,
            Some(&mut i),
            Some(&mut flags),
            Some(&mut pts),
            Some(&mut sample),
        )
        .map_err(|e| Error::new(e.code(), "读取选段失败"))?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(err("视频解码出错"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 && i == v {
            let media = r.GetCurrentMediaType(v)?;
            if media.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                return Err(err("解码输出格式改变"));
            }
            let pair = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
            coded = ((pair >> 32) as u32, pair as u32);
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || pts >= range.end {
            if i == v {
                done_v = true
            } else {
                done_a = true
            }
            continue;
        }
        let Some(sample) = sample else { continue };
        cancel.progress(
            (pts - range.start).max(0) as u64,
            (range.end - range.start) as u64,
        );
        let clean = MFCreateSample()?;
        if i == v {
            let end =
                (pts + sample.GetSampleDuration().unwrap_or(SECOND / fps as i64)).min(range.end);
            if end <= range.start || end <= pts {
                continue;
            }
            let t = if have_video {
                (pts - range.start).max(0)
            } else {
                0
            };
            let mut buf = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| Error::new(e.code(), "视频解码失败"))?;
            if coded != visible {
                buf = crop_nv12(&buf, coded, visible)?;
            }
            clean.AddBuffer(&buf)?;
            clean.SetSampleTime(t)?;
            clean.SetSampleDuration(end - range.start - t)?;
            out.WriteSample(video, &clean)
                .map_err(|e| Error::new(e.code(), "无法写入选段视频"))?;
            have_video = true;
        } else if let Some(a) = audio {
            let buf = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| Error::new(e.code(), "音频解码失败"))?;
            if let Some((offset, len, t, d)) = range.audio(pts, buf.GetCurrentLength()?) {
                clean.AddBuffer(
                    &MFCreateMediaBufferWrapper(&buf, offset, len)
                        .map_err(|e| Error::new(e.code(), "音频区间无效"))?,
                )?;
                clean.SetSampleTime(t)?;
                clean.SetSampleDuration(d)?;
                out.WriteSample(a, &clean)
                    .map_err(|e| Error::new(e.code(), "无法写入选段音频"))?;
            }
        }
    }
    if !have_video {
        return Err(err("选段中无视频帧"));
    }
    out.Finalize()
        .map_err(|e| Error::new(e.code(), "无法封装选段"))
}

unsafe fn gif_frame(
    factory: &IWICImagingFactory,
    encoder: &IWICBitmapEncoder,
    bitmap: &IWICBitmap,
    delay: u16,
) -> Result<()> {
    let mut frame = None;
    let mut bag = None;
    encoder.CreateNewFrame(&mut frame, &mut bag)?;
    let frame = frame.unwrap();
    frame.Initialize(bag.as_ref())?;
    let (mut w, mut h) = (0, 0);
    bitmap.GetSize(&mut w, &mut h)?;
    frame.SetSize(w, h)?;
    let mut fmt = GUID_WICPixelFormat8bppIndexed;
    frame.SetPixelFormat(&mut fmt)?;
    let pal = factory.CreatePalette()?;
    pal.InitializeFromBitmap(bitmap, 256, false)?;
    frame.SetPalette(&pal)?;
    let converter = factory.CreateFormatConverter()?;
    converter.Initialize(
        bitmap,
        &fmt,
        WICBitmapDitherTypeNone,
        &pal,
        0.,
        WICBitmapPaletteTypeCustom,
    )?;
    let meta = frame.GetMetadataQueryWriter()?;
    meta.SetMetadataByName(w!("/grctlext/Delay"), &PROPVARIANT::from(delay.max(1)))?;
    meta.SetMetadataByName(w!("/grctlext/Disposal"), &PROPVARIANT::from(1u8))?;
    frame.WriteSource(&converter, std::ptr::null())?;
    frame.Commit()
}

unsafe fn bitmap(
    factory: &IWICImagingFactory,
    sample: &IMFSample,
    visible: (u32, u32),
    stride: i32,
    rows: u32,
    limit: u32,
    pixels: &mut Vec<u8>,
) -> Result<Option<IWICBitmap>> {
    let (w, h) = visible;
    let buf = sample.ConvertToContiguousBuffer()?;
    let mut changed = pixels.is_empty();
    pixels.resize((w * h * 4) as usize, 0);
    // 复用整幅缓冲，完全相同的画面不再缩放、量化或生成新调色板。
    let mut update = |row: &mut [u8], ptr: *const u8| {
        let data = std::slice::from_raw_parts(ptr, row.len());
        if changed || row != data {
            row.copy_from_slice(data);
            changed = true;
        }
    };
    if let Ok(two) = buf.cast::<IMF2DBuffer>() {
        let mut p = std::ptr::null_mut();
        let mut pitch = 0;
        two.Lock2D(&mut p, &mut pitch)?;
        if pitch.unsigned_abs() < w * 4 || p.is_null() {
            two.Unlock2D()?;
            return Err(err("视频行距无效"));
        }
        for (y, row) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
            update(row, p.offset(y as isize * pitch as isize));
        }
        two.Unlock2D()?;
    } else {
        let mut p = std::ptr::null_mut();
        let mut len = 0;
        buf.Lock(&mut p, None, Some(&mut len))?;
        let pitch = stride.unsigned_abs();
        if pitch < w * 4 || u64::from(pitch) * u64::from(rows) > u64::from(len) || p.is_null() {
            buf.Unlock()?;
            return Err(err("视频帧长度无效"));
        }
        for (y, row) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
            let index = if stride < 0 { rows as usize - 1 - y } else { y };
            update(row, p.add(index * pitch as usize));
        }
        buf.Unlock()?;
    }
    if !changed {
        return Ok(None);
    }
    let raw = factory.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGR, w * 4, pixels)?;
    let edge = w.max(h);
    if edge <= limit {
        return Ok(Some(raw));
    }
    let scaler = factory.CreateBitmapScaler()?;
    scaler.Initialize(
        &raw,
        (w * limit / edge).max(1),
        (h * limit / edge).max(1),
        WICBitmapInterpolationModeFant,
    )?;
    factory
        .CreateBitmapFromSource(&scaler, WICBitmapCacheOnLoad)
        .map(Some)
}
unsafe fn animated(
    src: &Path,
    dst: &Path,
    range: Range,
    limit: u32,
    cancel: &Transfer,
) -> Result<()> {
    let mut attr = None;
    MFCreateAttributes(&mut attr, 1)?;
    let attr = attr.unwrap();
    attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    let r = MFCreateSourceReaderFromURL(&HSTRING::from(src.as_os_str()), &attr)?;
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    r.SetStreamSelection(stream, true)?;
    let ty = read_video(&r, stream, MFVideoFormat_RGB32)?;
    let mut size = ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (w, h) = media::visible_size(&r.GetNativeMediaType(stream, 0)?)?;
    if w > (size >> 32) as u32 || h > size as u32 {
        return Err(err("视频显示区域超出解码范围"));
    }
    if w == 0 || h == 0 || w > 16384 || h > 16384 || w * h > 33_554_432 {
        return Err(err("GIF 源尺寸超出预算"));
    }
    let mut stride = ty
        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
        .unwrap_or((size >> 32) as u32 * 4) as i32;
    jump(&r, range.start).map_err(|e| Error::new(e.code(), "无法定位至选段起点"))?;
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let file = factory.CreateStream()?;
    file.InitializeFromFilename(&HSTRING::from(dst.as_os_str()), GENERIC_WRITE.0)?;
    let encoder = factory.CreateEncoder(&GUID_ContainerFormatGif, std::ptr::null())?;
    encoder.Initialize(&file, WICBitmapEncoderNoCache)?;
    let meta = encoder.GetMetadataQueryWriter()?;
    meta.SetMetadataByName(
        w!("/appext/Application"),
        &InitPropVariantFromBuffer(b"NETSCAPE2.0".as_ptr().cast(), 11)?,
    )?;
    meta.SetMetadataByName(
        w!("/appext/Data"),
        &InitPropVariantFromBuffer([3u8, 1, 0, 0].as_ptr().cast(), 4)?,
    )?;
    let fps = if limit == 800 { 12 } else { 15 };
    let mut last: Option<(IWICBitmap, i64)> = None;
    let mut pixels = Vec::new();
    let write = |bmp: &IWICBitmap, mut delay: i64| -> Result<()> {
        // GIF 帧时长上限为 655.35 秒，超长静帧必须拆开。
        while delay > u16::MAX as i64 {
            gif_frame(&factory, &encoder, bmp, u16::MAX)?;
            delay -= u16::MAX as i64;
        }
        gif_frame(&factory, &encoder, bmp, delay.max(1) as u16)
    };
    let mut slot = -1;
    loop {
        if cancel.cancelled.load(Ordering::Acquire) {
            return Err(err("导出已取消"));
        }
        let (mut flags, mut pts, mut sample) = (0, 0, None);
        r.ReadSample(
            stream,
            0,
            None,
            Some(&mut flags),
            Some(&mut pts),
            Some(&mut sample),
        )
        .map_err(|e| Error::new(e.code(), "读取选段失败"))?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(err("视频解码出错"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            let media = r.GetCurrentMediaType(stream)?;
            size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
            if media.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_RGB32
                || w > (size >> 32) as u32
                || h > size as u32
                || size >> 32 > 16384
                || size as u32 > 16384
            {
                return Err(err("解码输出格式改变"));
            }
            stride = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .unwrap_or((size >> 32) as u32 * 4) as i32;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || pts >= range.end {
            break;
        }
        let Some(s) = sample else { continue };
        cancel.progress(
            (pts - range.start).max(0) as u64,
            (range.end - range.start) as u64,
        );
        if pts + s.GetSampleDuration().unwrap_or(1) <= range.start {
            continue;
        }
        let tick = (pts - range.start).max(0) * fps / SECOND;
        if tick <= slot {
            continue;
        }
        let cs = if slot < 0 {
            0
        } else {
            ((pts - range.start) + 50_000) / 100_000
        };
        if let Some(next) = bitmap(
            &factory,
            &s,
            (w, h),
            stride,
            size as u32,
            limit,
            &mut pixels,
        )? {
            if let Some((bmp, at)) = last.replace((next, cs)) {
                write(&bmp, cs - at)?;
            }
        }
        slot = tick;
    }
    let (bmp, at) = last.ok_or_else(|| err("选段未读到画面"))?;
    write(&bmp, (range.end - range.start + 50_000) / 100_000 - at)?;
    encoder.Commit()
}

#[test]
fn audio_crop_never_crosses_user_marks() {
    let r = Range {
        start: SECOND,
        end: 2 * SECOND,
    };
    assert_eq!(r.audio(SECOND - 50_000, 1920), Some((960, 960, 0, 50_000)));
    assert_eq!(
        r.audio(2 * SECOND - 50_000, 1920),
        Some((0, 960, 9_950_000, 50_000))
    );
    assert_eq!(r.audio(2 * SECOND, 1920), None);
}
