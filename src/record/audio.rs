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
            // 只增加回环缓存余量，正常仍以小包排空。允许短暂的编码或写盘阻塞。
            SECOND,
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
    muted: bool,
    switches: VecDeque<(i64, bool)>,
    peak: usize,
    padded: i64,
    overflow: bool,
}
impl Pcm {
    fn push(&mut self, mut at: i64, samples: &[[i16; 2]]) {
        let end = self.next + self.data.len() as i64;
        if (end - at).abs() <= 24 && !self.data.is_empty() {
            at = end;
        }
        let skip = (end - at).max(0) as usize;
        if skip >= samples.len() {
            return;
        }
        let gap = (at - end).max(0) as usize;
        let room = (RATE as usize).saturating_sub(self.data.len());
        let take = (samples.len() - skip).min(room.saturating_sub(gap));
        self.overflow |= take < samples.len() - skip;
        if take == 0 {
            return;
        }
        self.padded += gap as i64;
        self.data.resize(self.data.len() + gap, [0; 2]);
        self.data.extend(&samples[skip..skip + take]);
        self.peak = self.peak.max(self.data.len());
    }
    fn switch(&mut self, at: i64, muted: bool) {
        let at = at.max(self.next);
        if self.switches.back().is_some_and(|&(n, _)| n == at) {
            self.switches.pop_back();
        }
        if self.switches.back().map_or(self.muted, |&(_, v)| v) != muted {
            self.switches.push_back((at, muted));
        }
    }
    fn render(&mut self, count: usize, stop: Option<i64>, out: &mut [i16; 960]) {
        self.padded += count.saturating_sub(self.data.len()) as i64;
        for i in 0..count {
            while self.switches.front().is_some_and(|&(n, _)| n <= self.next) {
                self.muted = self.switches.pop_front().unwrap().1;
            }
            let frame = self.data.pop_front().unwrap_or_default();
            // 淡出仅使用静音之前的样本。静音区间即使遇到迟到命令也必须为零。
            let fade = stop.is_some_and(|n| n - self.next <= 240)
                || self
                    .switches
                    .front()
                    .is_some_and(|&(n, m)| m && n - self.next <= 240);
            self.gain = if self.muted {
                0
            } else {
                (self.gain + if fade { -1 } else { 1 }).clamp(0, 240)
            };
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
    discontinuities: u32,
    longest_reconnect: i64,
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
            discontinuities: 0,
            longest_reconnect: 0,
        })
    }
    pub fn paused(&mut self) {
        self.endpoint = None;
        self.pcm.data.clear();
        self.retry = 0;
    }
    pub fn switch(&mut self, at: i64, muted: bool) {
        self.pcm.switch(frames(at), muted);
    }
    pub fn ready(&self) -> bool {
        self.endpoint.is_some()
    }
    unsafe fn reconnect(&self) -> Result<Endpoint> {
        let mgr: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        Endpoint::start(&mgr.GetDevice(&self.id)?)
    }
    pub unsafe fn reconnect_if_needed(&mut self) {
        let t = now();
        if self.endpoint.is_none() && t >= self.retry {
            self.retry = t + 2 * SECOND;
            self.endpoint = self.reconnect().ok();
            self.longest_reconnect = self.longest_reconnect.max(now() - t);
        }
    }
    pub fn warning(&self, write_time: i64) -> Option<String> {
        // 无播放时系统可能不发送任何包。仅在断续、溢出或长时间阻塞时展示诊断。
        if self.discontinuities == 0 && !self.pcm.overflow && write_time < SECOND / 4 {
            return None;
        }
        Some(format!(
            "系统音断续 {} 次{}。最长写入 {} ms，缓冲峰值 {} ms，重连最长 {} ms，补静音 {} ms（含无播放时段）",
            self.discontinuities, if self.pcm.overflow { "，缓冲已满" } else { "" },
            write_time / 10000, self.pcm.peak / 48, self.longest_reconnect / 10000, self.pcm.padded / 48,
        ))
    }
    pub unsafe fn drain(&mut self, origin: i64, base: i64) {
        self.reconnect_if_needed();
        if let Some(source) = &self.endpoint {
            if Self::pull(
                &source.capture,
                origin,
                base,
                &mut self.pcm,
                &mut self.discontinuities,
            )
            .is_err()
            {
                self.endpoint = None;
                self.retry = now() + SECOND;
            }
        }
    }
    unsafe fn pull(
        capture: &IAudioCaptureClient,
        origin: i64,
        base: i64,
        pcm: &mut Pcm,
        discontinuities: &mut u32,
    ) -> Result<()> {
        // 足够一次排空约一秒的 10 ms 包，避免先补静音再丢弃积压包。
        for _ in 0..128 {
            if capture.GetNextPacketSize()? == 0 {
                break;
            }
            let (mut p, mut count, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
            capture.GetBuffer(&mut p, &mut count, &mut flags, None, Some(&mut qpc))?;
            if count == 0 {
                break;
            }
            if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0
                && pcm.next > frames(base)
            {
                *discontinuities = discontinuities.saturating_add(1);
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
    pub unsafe fn write_to(&mut self, writer: &Writer, to: i64, finish: bool) -> Result<()> {
        let target = frames(to);
        let mut out = [0; 960];
        while target - self.pcm.next >= if finish { 1 } else { 480 } {
            let n = (target - self.pcm.next).min(480) as usize;
            let start = time(self.pcm.next);
            self.pcm.render(n, finish.then_some(target), &mut out);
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
        p.render(480, None, &mut buf);
        assert_eq!(buf[478], 600);
        assert_eq!(buf[480], 0);
        p.render(240, Some(720), &mut buf);
        assert_eq!(buf[478], 0);
        assert_eq!(time(frames(900 * SECOND)), 900 * SECOND);
    }
    #[test]
    fn slow_writer_keeps_one_second_bounded_and_recovers() {
        let mut p = Pcm::default();
        for packet in 0..110 {
            p.push(packet * 480, &[[900; 2]; 480]);
        }
        assert!(p.overflow);
        assert_eq!(p.peak, RATE as usize);
        let mut out = [0; 960];
        for _ in 0..100 {
            p.render(480, None, &mut out);
            assert_eq!(out[959], 900);
        }
        p.push(110 * 480, &[[600; 2]; 480]);
        for _ in 0..10 {
            p.render(480, None, &mut out);
            assert!(out.iter().all(|&v| v == 0));
        }
        p.render(480, None, &mut out);
        assert_eq!(out[959], 600);
        assert_eq!(p.padded, 4800);
    }
    #[test]
    fn mute_applies_to_samples_even_when_writer_lags() {
        let mut pcm = Pcm::default();
        let mut out = [0; 960];
        for tick in 1..=280 {
            let t = tick * 100_000;
            let input = if (101..=200).contains(&tick) {
                12000
            } else {
                0
            };
            pcm.push(frames(t - 100_000), &[[input; 2]; 480]);
            if tick == 100 || tick == 200 {
                pcm.switch(frames(t), tick == 100);
            }
            while frames(t - 800_000) - pcm.next >= 480 {
                pcm.render(480, None, &mut out);
                assert!(out.iter().all(|&v| v == 0));
            }
        }
    }
    #[test]
    fn switch_inside_packet_and_while_paused() {
        let mut p = Pcm::default();
        p.push(0, &[[2400; 2]; 960]);
        let mut out = [0; 960];
        p.render(480, None, &mut out);
        p.switch(505, true);
        p.switch(555, false);
        p.switch(555, true);
        p.switch(555, false);
        p.render(480, None, &mut out);
        assert!(out[50..150].iter().all(|&v| v == 0));
        assert!(out[150] > 0 && out[150] < 2400);
        assert_eq!(out[959], 2400);
    }
}
