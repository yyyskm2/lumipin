use super::*;

#[test]
#[ignore = "需要支持 DX11 的实际显卡，测试数据均为合成 FP16 灰阶"]
fn native_hdr_conversion() {
    use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};
    unsafe {
        let gpu = crate::win::gpu::SharedGpu::new().unwrap();
        let dev = &gpu.d3d_device;
        let ctx = dev.GetImmediateContext().unwrap();
        let opts = Options {
            region: RectPx::new(0, 0, 130, 64),
            screen: RectPx::new(0, 0, 130, 64),
            fps: 60,
            sound: false,
            cursor: false,
            hevc: false,
        };
        let mut converter = source::Converter::new(dev, &opts).unwrap();
        converter.hdr = Some(hdr::Map::new(dev, 130, 64, 2000).unwrap());
        // 参考白是 160 尼特，源 scRGB 的 0 / 0.5 / 2 / 8 分别表示黑、灰、白和高光。
        let mut pixels = vec![[0u16; 4]; 130 * 64];
        for (i, p) in pixels.iter_mut().enumerate() {
            let y = [0, 0x3800, 0x4000, 0x4800][((i % 130) / 32).min(3)];
            *p = [y, y, y, 0x3c00];
        }
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: 130,
            Height: 64,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let (mut src, mut dst) = (None, None);
        dev.CreateTexture2D(
            &desc,
            Some(&D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: 130 * 8,
                ..Default::default()
            }),
            Some(&mut src),
        )
        .unwrap();
        converter.convert(&src.unwrap()).unwrap();
        desc.Format = DXGI_FORMAT_NV12;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        dev.CreateTexture2D(&desc, None, Some(&mut dst)).unwrap();
        let dst = dst.unwrap();
        ctx.CopyResource(&dst, &converter.last);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let y = [16, 48, 80, 112].map(|x| *m.pData.cast::<u8>().add(x));
        ctx.Unmap(&dst, 0);
        eprintln!("HDR 灰阶转 BT.709 输出 {y:?}");
        assert!(
            (14..=18).contains(&y[0])
                && (129..=137).contains(&y[1])
                && (221..=228).contains(&y[2])
                && y[3] > y[2]
                && y[3] <= 237
        );
    }
}

#[test]
fn repeat_start_is_ignored_but_explicit_stop_and_cancel_work() {
    let until = SECOND / 4;
    assert_eq!(Phase::Setup.tray_action(), Action::Primary);
    assert_eq!(Phase::Starting.tray_action(), Action::Close);
    assert!(!Phase::Starting.should_stop(Action::Primary, until, SECOND));
    for phase in [Phase::Live, Phase::Paused] {
        assert!(!phase.should_stop(Action::Primary, until, until - 1));
        assert!(phase.should_stop(Action::Primary, until, until));
        assert!(phase.should_stop(phase.tray_action(), until, 0));
        assert!(phase.should_stop(Action::Stop, until, 0));
    }
}
#[test]
fn fit_is_physical_and_bounded() {
    let work = RectPx::new(0, 0, 1920, 1040);
    assert_eq!(fit(800., 450., work, 82), 1.);
    let s = fit(3840., 2160., work, 82);
    assert!(s < 0.3 && s * 2160. + 82. <= 708.);
    assert!(fit(15360., 2160., work, 82) < 0.2);
    assert_eq!(duration(3661 * SECOND), "01:01:01");
}
#[test]
#[ignore = "只验证默认播放端点能否打开回环，不保存声音"]
fn native_loopback_opens() {
    let _com =
        crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_MULTITHREADED).unwrap();
    let mut a = unsafe { audio::Audio::start() }.unwrap();
    assert!(a.ready());
    a.paused();
    assert!(!a.ready());
}
#[test]
#[ignore = "短暂显示不抢焦点的测试色块，录制其内部并检查暂停、恢复、回读与播放器"]
fn native_screen_roundtrip() {
    use std::time::{Duration, Instant};
    use windows::{
        core::w,
        Win32::{
            Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::*,
        },
    };
    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            storage::discard(&self.0);
        }
    }
    unsafe {
        crate::win::enable_per_monitor_dpi_v2();
        let _com =
            crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)
                .unwrap();
        let gpu = crate::win::gpu::SharedGpu::new().unwrap();
        let monitor = crate::win::enumerate_virtual_desktop()
            .monitors
            .into_iter()
            .find(|m| m.is_primary)
            .unwrap();
        let a = monitor.bounds_px;
        let r = RectPx::new(a.left + 50, a.top + 50, a.left + 690, a.top + 410);
        let win = Window(
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("LumiPin 录屏自检 · 仅采集本测试区域"),
                WS_POPUP | WS_VISIBLE | WINDOW_STYLE(1),
                r.left - 20,
                r.top - 40,
                680,
                420,
                None,
                None,
                GetModuleHandleW(None).unwrap(),
                None,
            )
            .unwrap(),
        );
        let opts = Options {
            region: r,
            screen: a,
            fps: 60,
            sound: false,
            cursor: false,
            hevc: false,
        };
        let job = Job::new(gpu.d3d_device.clone(), opts).unwrap();
        let start = Instant::now();
        let mut step = 0;
        let mut step_at = Instant::now();
        let mut samples = 0;
        let mut checked = [false; 2];
        let mut pause_time = 0;
        let (file, _handoff) = loop {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let dc = GetDC(win.0);
            let brush = CreateSolidBrush(COLORREF(0x00edc478));
            FillRect(
                dc,
                &RECT {
                    left: 0,
                    top: 32,
                    right: 680,
                    bottom: 420,
                },
                brush,
            );
            let _ = DeleteObject(brush);
            let x = (samples * 5) % 600;
            FillRect(
                dc,
                &RECT {
                    left: 20 + x,
                    top: 70,
                    right: 60 + x,
                    bottom: 300,
                },
                HBRUSH(GetStockObject(BLACK_BRUSH).0),
            );
            ReleaseDC(win.0, dc);
            samples += 1;
            if let Ok(event) = job.rx.try_recv() {
                match event {
                    Event::Ready(_, _) => {
                        step_at = Instant::now();
                        job.send(Command::Start(opts));
                        step = 1;
                    }
                    Event::Running(_, _, _) => {
                        if step == 1 {
                            eprintln!("已预热，开始命令到收到首帧事件 {:?}", step_at.elapsed());
                        }
                        step += 1;
                        step_at = Instant::now();
                    }
                    Event::Paused(t) => {
                        assert!(t > SECOND / 3);
                        pause_time = t;
                        step = 3;
                        step_at = Instant::now();
                    }
                    Event::Done(Some((p, warning, handoff))) => {
                        let temp = Temp(p);
                        assert!(warning.is_empty(), "{warning}");
                        break (temp, handoff);
                    }
                    Event::Error(e) => panic!("采集失败：{e}"),
                    _ => {}
                }
            }
            let visible = step == 5;
            if (step == 2 || visible)
                && !checked[visible as usize]
                && step_at.elapsed() > Duration::from_millis(120)
            {
                use crate::win::overlay::{run_capture_overlay, OverlayMode, OverlayOutcome};
                let mon = MonitorInfo {
                    bounds_px: r,
                    work_area_px: r,
                    ..monitor
                };
                let snap = crate::capture::DesktopSnapshot {
                    desktop: crate::coords::VirtualDesktop::from_monitors(vec![mon]),
                    image: clipboard::BgraImage::new_solid(640, 360, 0, 0, 0, 255),
                };
                let thread = windows::Win32::System::Threading::GetCurrentThreadId();
                let timer = std::thread::spawn(move || {
                    // 只给本测试线程的合成截图窗口发送操作，不操作真实鼠标或其他应用。
                    std::thread::sleep(Duration::from_millis(90));
                    let overlay =
                        FindWindowW(w!("LumiPin_CaptureOverlayClass"), w!("LumiPin Overlay")).ok();
                    if let Some(hwnd) =
                        overlay.filter(|&h| GetWindowThreadProcessId(h, None) == thread)
                    {
                        let drag = |x, y, end_x, end_y| {
                            for (msg, a, b) in [
                                (WM_LBUTTONDOWN, x, y),
                                (WM_MOUSEMOVE, end_x, end_y),
                                (WM_LBUTTONUP, end_x, end_y),
                            ] {
                                let _ = PostMessageW(
                                    hwnd,
                                    msg,
                                    WPARAM(0),
                                    LPARAM((a | (b << 16)) as isize),
                                );
                            }
                        };
                        drag(40, 35, 595, 270);
                        let _ = PostMessageW(hwnd, WM_KEYDOWN, WPARAM(b'3' as usize), LPARAM(0));
                        drag(150, 150, 490, 150);
                    }
                    std::thread::sleep(Duration::from_millis(185));
                    PostThreadMessageW(
                        thread,
                        WM_HOTKEY,
                        WPARAM(HOTKEY_ID_PAUSE as usize),
                        LPARAM(0),
                    )
                    .unwrap();
                });
                let outcome = run_capture_overlay(
                    &gpu,
                    &AppConfig {
                        record_snapshot_visible: visible,
                        ..Default::default()
                    },
                    snap,
                    vec![],
                    vec![],
                    OverlayMode::DuringRecording,
                )
                .unwrap();
                timer.join().unwrap();
                assert!(matches!(
                    outcome,
                    OverlayOutcome::RecordingControl { pause: true }
                ));
                checked[visible as usize] = true;
            }
            if step == 2 && step_at.elapsed() > Duration::from_millis(650) {
                job.send(Command::Pause(now()));
                step = 20;
            }
            if step == 3 && step_at.elapsed() > Duration::from_millis(400) {
                job.send(Command::Resume);
                step = 4;
            }
            if step == 5 && step_at.elapsed() > Duration::from_millis(550) {
                step_at = Instant::now();
                job.send(Command::Stop(now()));
                step = 6;
            }
            assert!(start.elapsed().as_secs() < 15, "录制等待超时，阶段 {step}");
            std::thread::sleep(Duration::from_millis(14));
        };
        drop(win);
        assert_eq!(checked, [true, true]);
        let mut view = ui::Window::new(&gpu).unwrap();
        view.video().unwrap();
        view.zoom(opts.size(), 3, monitor.work_area_px);
        let (w, h) = view.resize_child();
        eprintln!("停止命令到预览窗口创建 {:?}", step_at.elapsed());
        let p = player::Player::new(&gpu.d3d_device, view.child, &file.0).unwrap();
        let until = Instant::now();
        let mut started = false;
        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            assert!(!p.failed(), "播放器加载失败");
            if p.engine.GetReadyState() >= 2 && !started {
                let d = p.engine.GetDuration();
                eprintln!(
                    "停止到播放器就绪 {:?}，视频时长 {d:.3} 秒",
                    step_at.elapsed()
                );
                assert!((1.05..1.65).contains(&d));
                p.resize(w, h, 1., &mut (0, 0));
                view.hide_controls(true);
                p.toggle();
                started = true;
            }
            if started && p.engine.GetCurrentTime() > 0.1 {
                view.hide_controls(false);
                p.engine.Pause().unwrap();
                p.seek(0.5);
                // 同一段 MP4 先隐藏再显示同一黑色截图，检查两种模式和退出后的恢复效果。
                use windows::Win32::Media::MediaFoundation::*;
                let reader = MFCreateSourceReaderFromURL(
                    &windows::core::HSTRING::from(file.0.as_os_str()),
                    None,
                )
                .unwrap();
                let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
                let ty = MFCreateMediaType().unwrap();
                ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
                ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).unwrap();
                reader.SetCurrentMediaType(stream, None, &ty).unwrap();
                let mut count = 0;
                let mut captured = false;
                let mut arrow = false;
                let mut restored = false;
                let mut hidden_frames = 0;
                for _ in 0..180 {
                    let (mut flags, mut s) = (0, None);
                    reader
                        .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut s))
                        .unwrap();
                    if let Some(s) = s {
                        let b = s.ConvertToContiguousBuffer().unwrap();
                        let mut pixels = std::ptr::null_mut();
                        b.Lock(&mut pixels, None, None).unwrap();
                        let y = *pixels.add(640 * 17 + 20);
                        // 在选择区域外取样，避开下方工具条。箭头位置应在连续的水平像素上变亮。
                        if y < 80 {
                            arrow |= (145..156).any(|row| {
                                (285..355)
                                    .filter(|&x| *pixels.add(row * 640 + x) > 40)
                                    .count()
                                    > 50
                            });
                        }
                        b.Unlock().unwrap();
                        if s.GetSampleTime().unwrap() < pause_time {
                            assert!(y > 110, "隐藏模式截图泄漏，帧 {count}，亮度 {y}");
                            hidden_frames += 1;
                        } else if y < 80 {
                            captured = true;
                        } else if captured && y > 110 {
                            restored = true;
                        }
                        count += 1;
                    }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                        break;
                    }
                }
                assert!(count > 1);
                assert!(arrow, "未检测到水平箭头");
                assert!(
                    hidden_frames > 1 && captured && restored,
                    "检查隐藏、可见和退出恢复：{hidden_frames} / {captured} / {restored}"
                );
                eprintln!("回读 {count} 帧，前 {hidden_frames} 帧隐藏截图，后段可见并恢复桌面");
                break;
            }
            assert!(until.elapsed().as_secs() < 8, "预览等待超时");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn odd_edges_stay_inside_negative_origin_monitor() {
    let bounds = RectPx::new(-1920, -1080, 0, 0);
    let m = MonitorInfo {
        bounds_px: bounds,
        work_area_px: bounds,
        dpi: 144,
        is_primary: false,
    };
    let (r, _) = region(RectPx::new(-1801, -901, -798, -142), &[m]).unwrap();
    assert_eq!(r, RectPx::new(-1801, -901, -799, -143));
    assert!(region(RectPx::new(-40, -60, 1, -10), &[m]).is_err());
    assert!(region(RectPx::new(-20, -20, -19, -10), &[m]).is_err());
}

#[test]
#[ignore = "需要支持 D3D11 视频处理的 Windows 显卡和系统媒体组件"]
fn native_video_roundtrip() {
    unsafe {
        use windows::core::HSTRING;
        use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};
        use windows::Win32::Media::MediaFoundation::*;
        let _com =
            crate::win::ComGuard::enter(windows::Win32::System::Com::COINIT_MULTITHREADED).unwrap();
        let _mf = media::Runtime::new().unwrap();
        let gpu = crate::win::gpu::SharedGpu::new().unwrap();
        let dev = &gpu.d3d_device;
        let opts = Options {
            region: RectPx::new(7, 11, 647, 371),
            screen: RectPx::new(0, 0, 800, 480),
            fps: 60,
            sound: true,
            cursor: true,
            hevc: false,
        };
        let v = source::Converter::new(dev, &opts).unwrap();
        let mut tex = None;
        let mut pixels = vec![0xFF0000FFu32; 800 * 480];
        for y in 11..371 {
            pixels[y * 800 + 7..y * 800 + 647].fill(0xFFEEEEEE);
        }
        dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: 800,
                Height: 480,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            },
            Some(&D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: 3200,
                SysMemSlicePitch: 0,
            }),
            Some(&mut tex),
        )
        .unwrap();
        let tex = tex.unwrap();
        let path = std::env::temp_dir().join(format!(
            "lumipin-synthetic-{:?}.mp4",
            windows::Win32::System::Com::CoCreateGuid().unwrap()
        ));
        if media::hevc_available() {
            let test = path.with_extension("hevc.mp4");
            let opts = Options {
                hevc: true,
                fps: 120,
                sound: false,
                ..opts
            };
            let wr = media::Writer::open(dev, &opts, &test, true).unwrap();
            assert!(wr.hardware);
            v.convert(&tex).unwrap();
            for n in 0..12 {
                wr.video(&v.last, n * SECOND / 120, (n + 1) * SECOND / 120)
                    .unwrap();
            }
            wr.finish().unwrap();
            assert_eq!(media::inspect(&test).unwrap(), (640, 360));
            let clipfile = path.with_extension("hevc.trim.mp4");
            let range = clip::Range {
                start: 0,
                end: SECOND / 10,
            };
            let cancel = storage::Transfer::default();
            clip::export(&test, &clipfile, range, None, false, &cancel).unwrap();
            assert_eq!(media::inspect(&clipfile).unwrap(), (640, 360));
            std::fs::remove_file(clipfile).unwrap();
            let file = path.with_extension("hevc.gif");
            clip::export(&test, &file, range, Some(800), false, &cancel).unwrap();
            let bytes = std::fs::read(&file).unwrap();
            assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 360);
            std::fs::remove_file(file).unwrap();
            std::fs::remove_file(test).unwrap();
            eprintln!("HEVC 120 fps 时间戳样本写入通过");
        } else {
            eprintln!("本机未枚举到配套 HEVC 硬编/解码器，隐藏此选项");
        }
        let writer = media::Writer::open(dev, &opts, &path, true).unwrap();
        eprintln!("硬件编码标志 {}", writer.hardware);
        // 每四帧改变中心色块，同时保持边缘灰阶不变，验证动态 GIF 不被合并。
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        for y in 90..240 {
            pixels[y * 800 + 150..y * 800 + 380].fill(0xFF000000);
        }
        let mut alternate = None;
        dev.CreateTexture2D(
            &desc,
            Some(&D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: 3200,
                SysMemSlicePitch: 0,
            }),
            Some(&mut alternate),
        )
        .unwrap();
        let alternate = alternate.unwrap();
        let mut audio = 0;
        for n in 0..60 {
            v.convert(if n / 4 % 2 == 0 { &tex } else { &alternate })
                .unwrap();
            writer
                .video(&v.last, n * SECOND / 60, (n + 1) * SECOND / 60)
                .unwrap();
            while audio * 100_000 < (n + 1) * SECOND / 60 {
                writer
                    .pcm(&[0; 960], audio * 100_000, (audio + 1) * 100_000)
                    .unwrap();
                audio += 1;
            }
        }
        writer.finish().unwrap();
        assert_eq!(media::inspect(&path).unwrap(), (640, 360));
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let output = MFCreateMediaType().unwrap();
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .unwrap();
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).unwrap();
        reader.SetCurrentMediaType(stream, None, &output).unwrap();
        let mut count = 0;
        for _ in 0..75 {
            let (mut flags, mut s) = (0, None);
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut s))
                .unwrap();
            if let Some(s) = s {
                let buf = s.ConvertToContiguousBuffer().unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                let y = *p;
                buf.Unlock().unwrap();
                assert!((212..=228).contains(&y), "边界像素亮度错误 {y}");
                count += 1;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        assert_eq!(count, 60);
        drop(reader);
        let range = clip::Range {
            start: 2_000_000,
            end: 7_000_000,
        };
        let cancel = storage::Transfer::default();
        let exported = path.with_extension("trim.mp4");
        clip::export(&path, &exported, range, None, false, &cancel).unwrap();
        let preview =
            MFCreateSourceReaderFromURL(&HSTRING::from(exported.as_os_str()), None).unwrap();
        let mut last = 0;
        let mut count = 0;
        for _ in 0..100 {
            let (mut flags, mut sample) = (0, None);
            preview
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            if let Some(s) = sample {
                count += 1;
                last = last.max(s.GetSampleTime().unwrap() + s.GetSampleDuration().unwrap());
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        eprintln!("选段视频尾部 {last}，共 {count} 帧");
        assert!((4_800_000..5_300_000).contains(&last));
        assert_eq!(count, 30);
        let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        assert_eq!(
            preview
                .GetNativeMediaType(audio, 0)
                .unwrap()
                .GetGUID(&MF_MT_SUBTYPE)
                .unwrap(),
            MFAudioFormat_AAC
        );
        drop(preview);
        std::fs::remove_file(exported).unwrap();
        let gif = path.with_extension("gif");
        clip::export(&path, &gif, range, Some(320), false, &cancel).unwrap();
        let bytes = std::fs::read(&gif).unwrap();
        assert!(bytes.starts_with(b"GIF89a"));
        assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 320);
        assert!(bytes.windows(11).any(|w| w == b"NETSCAPE2.0"));
        let frames = bytes
            .windows(3)
            .filter(|w| *w == [0x21, 0xf9, 0x04])
            .count();
        eprintln!("GIF 帧数 {frames}");
        assert!((6..10).contains(&frames));
        std::fs::remove_file(&gif).unwrap();
        let idle = path.with_extension("idle.mp4");
        let writer = media::Writer::open(
            dev,
            &Options {
                sound: false,
                ..opts
            },
            &idle,
            true,
        )
        .unwrap();
        v.convert(&tex).unwrap();
        let mut start = 0;
        while start < 4 * SECOND {
            let end = if start == 0 {
                SECOND / 60
            } else {
                (start + SECOND / 2).min(4 * SECOND)
            };
            writer.video(&v.last, start, end).unwrap();
            start = end;
        }
        writer.finish().unwrap();
        for (start, end) in [
            (12_500_000, 13_500_000),
            (11_100_000, 18_800_000),
            (1_500_000, 37_500_000),
        ] {
            let range = clip::Range { start, end };
            let result = path.with_extension("idle-trim.mp4");
            clip::export(&idle, &result, range, None, false, &cancel).unwrap();
            let duration = media::inspect_with_duration(&result).unwrap().1.unwrap();
            eprintln!("静态选段目标 {}，实际 {duration}", end - start);
            assert!(duration.abs_diff((end - start) as u64) < 10_000);
            std::fs::remove_file(&result).unwrap();
        }
        clip::export(
            &idle,
            &gif,
            clip::Range {
                start: 0,
                end: 4 * SECOND,
            },
            Some(320),
            false,
            &cancel,
        )
        .unwrap();
        let bytes = std::fs::read(&gif).unwrap();
        let delays = bytes
            .windows(6)
            .filter(|w| w[..3] == [0x21, 0xf9, 0x04])
            .map(|w| u16::from_le_bytes([w[4], w[5]]))
            .collect::<Vec<_>>();
        eprintln!("静态 GIF 帧延时 {delays:?}");
        assert!(delays.len() < 9);
        assert_eq!(delays.iter().sum::<u16>(), 400);
        std::fs::remove_file(idle).unwrap();
        std::fs::remove_file(gif).unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
