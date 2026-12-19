//! 系统渲染端点的 WASAPI 回环。用包时间定位采样点，静音和断流仍推进音轨。
use super::{media::Writer, now, SECOND};
use std::collections::VecDeque;
use windows::{
    core::{Result, HSTRING},
    Win32::{Media::Audio::*, System::Com::*},
};

const RATE: i64 = 48_000;
fn frames(t: i64) -> i64 {
    (t as i128 * RATE as i128 / SECOND as i128) as i64
}
fn time(n: i64) -> i64 {
    (n as i128 * SECOND as i128 / RATE as i128) as i64
}

struct Endpoint {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
impl Endpoint {
    unsafe fn start(device: &IMMDevice) -> Result<Self> {
        let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: 48000,
            nAvgBytesPerSec: 192000,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000,
            0,
            &format,
            None,
        )?;
        let capture = client.GetService()?;
        client.Start()?;
        Ok(Self { client, capture })
    }
}

#[derive(Default)]
struct Pcm {
    /// next 是下一帧 PCM 的全片索引。队列里的空洞以静音填充。
    next: i64,
    data: VecDeque<[i16; 2]>,
    gain: i32,
}
impl Pcm {
    fn push(&mut self, mut at: i64, samples: &[[i16; 2]]) {
        let end = self.next + self.data.len() as i64;
        if (end - at).abs() <= 24 && !self.data.is_empty() {
            at = end;
        }
        let skip = (end - at).max(0) as usize;
        if skip >= samples.len() || at > self.next + RATE {
            return;
        }
        let gap = (at - end).max(0) as usize;
        self.data.resize(self.data.len() + gap, [0; 2]);
        self.data.extend(
            samples[skip..]
                .iter()
                .take((RATE as usize).saturating_sub(self.data.len())),
        );
    }
    fn render(&mut self, count: usize, muted: bool, stop: Option<i64>, out: &mut [i16; 960]) {
        for i in 0..count {
            let frame = self.data.pop_front().unwrap_or_default();
            let fade = muted || stop.is_some_and(|n| n - self.next <= 240);
            self.gain = (self.gain + if fade { -1 } else { 1 }).clamp(0, 240);
            for ch in 0..2 {
                out[2 * i + ch] = (frame[ch] as i32 * self.gain / 240) as i16;
            }
            self.next += 1;
        }
    }
}

pub(super) struct Audio {
    endpoint: Option<Endpoint>,
    id: HSTRING,
    pcm: Pcm,
    retry: i64,
}
impl Audio {
    pub unsafe fn start() -> Result<Self> {
        let mgr: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let dev = mgr.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let name = dev.GetId()?;
        let id = name.to_hstring();
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Self {
            endpoint: Some(Endpoint::start(&dev)?),
            id: id?,
            pcm: Pcm::default(),
            retry: 0,
        })
    }
    pub fn paused(&mut self) {
        self.endpoint = None;
        self.pcm.data.clear();
        self.retry = 0;
    }
    pub fn ready(&self) -> bool {
        self.endpoint.is_some()
    }
    unsafe fn reconnect(&self) -> Result<Endpoint> {
        let mgr: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        Endpoint::start(&mgr.GetDevice(&self.id)?)
    }
    pub unsafe fn drain(&mut self, origin: i64, base: i64) {
        let t = now();
        if self.endpoint.is_none() && t >= self.retry {
            self.retry = t + 2 * SECOND;
            self.endpoint = self.reconnect().ok();
        }
        if let Some(source) = &self.endpoint {
            if Self::pull(&source.capture, origin, base, &mut self.pcm).is_err() {
                self.endpoint = None;
                self.retry = t + SECOND;
            }
        }
    }
    unsafe fn pull(
        capture: &IAudioCaptureClient,
        origin: i64,
        base: i64,
        pcm: &mut Pcm,
    ) -> Result<()> {
        for _ in 0..64 {
            if capture.GetNextPacketSize()? == 0 {
                break;
            }
            let (mut p, mut count, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
            capture.GetBuffer(&mut p, &mut count, &mut flags, None, Some(&mut qpc))?;
            if count == 0 {
                break;
            }
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !p.is_null() {
                let start = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0
                {
                    now() - time(count as i64)
                } else {
                    qpc as i64
                };
                let data = std::slice::from_raw_parts(p.cast::<[i16; 2]>(), count as usize);
                pcm.push(frames(base + start - origin), data);
            }
            capture.ReleaseBuffer(count)?;
        }
        Ok(())
    }
    pub unsafe fn write_to(
        &mut self,
        writer: &Writer,
        to: i64,
        muted: bool,
        finish: bool,
    ) -> Result<()> {
        let target = frames(to);
        let mut out = [0; 960];
        while target - self.pcm.next >= if finish { 1 } else { 480 } {
            let n = (target - self.pcm.next).min(480) as usize;
            let start = time(self.pcm.next);
            self.pcm
                .render(n, muted, finish.then_some(target), &mut out);
            writer.pcm(&out[..n * 2], start, time(self.pcm.next))?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn align_trim_and_fade() {
        let mut p = Pcm::default();
        p.push(-10, &[[600, 600]; 250]);
        assert_eq!(p.data.len(), 240);
        p.push(480, &[[900, 900]; 240]);
        let mut buf = [0; 960];
        p.render(480, false, None, &mut buf);
        assert_eq!(buf[478], 600);
        assert_eq!(buf[480], 0);
        p.render(240, false, Some(720), &mut buf);
        assert_eq!(buf[478], 0);
        assert_eq!(time(frames(900 * SECOND)), 900 * SECOND);
    }
}
