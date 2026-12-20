//! 复用正式绘制路径输出合成的工具条样张，不读取桌面像素。
use super::*;

fn examples() -> Vec<View> {
    let setup = View {
        title: "1920 × 1080".into(),
        snapshot_visible: true,
        mode: Mode::Setup {
            fps: 60,
            hevc: Some(false),
            cursor: true,
            sound: false,
        },
        ..Default::default()
    };
    let live = View {
        title: "00:01:28".into(),
        snapshot_visible: true,
        mode: Mode::Live {
            paused: false,
            audio: Some(true),
            disconnected: false,
        },
        ..Default::default()
    };
    let preview = View {
        title: "00:28 / 01:15".into(),
        video: Some((1280, 720)),
        progress: 370_000,
        mode: Mode::Preview {
            playing: Some(false),
            speed: 1.5,
            volume: Some(75),
            saved: true,
            exporting: false,
        },
        ..Default::default()
    };
    vec![
        setup.clone(),
        View {
            mode: Mode::Setup {
                fps: 120,
                hevc: Some(true),
                cursor: true,
                sound: true,
            },
            title: "3840 × 2160".into(),
            snapshot_visible: false,
            ..setup
        },
        live.clone(),
        View {
            mode: Mode::Live {
                paused: true,
                audio: Some(false),
                disconnected: false,
            },
            snapshot_visible: false,
            ..live.clone()
        },
        View {
            small: true,
            ..live
        },
        preview.clone(),
        View {
            title: "0.20 – 0.70 s".into(),
            marks: Some((200_000, 700_000)),
            ..preview.clone()
        },
        View {
            title: "保存 78% · 完成后关闭".into(),
            mode: Mode::Preview {
                playing: Some(false),
                speed: 1.,
                volume: Some(100),
                saved: false,
                exporting: true,
            },
            ..preview
        },
    ]
}

#[test]
fn shared_metrics_and_click_targets() {
    for view in examples() {
        for width in [390., 400., 512., 1440.] {
            let layout = Layout::new(&view, width);
            let right = if view.video.is_some() {
                width
            } else {
                layout.width()
            };
            for (i, item) in layout.items.iter().enumerate() {
                assert!(item.rc.left >= LEFT && item.rc.right <= right - RIGHT + 0.01);
                if i > 0 {
                    assert!(layout.items[i - 1].rc.right + GAP <= item.rc.left + 0.01);
                }
                if item.action.is_some() {
                    assert_eq!(item.rc.height(), BUTTON);
                    assert!(!item.tip.is_empty());
                    for scale in [1.0_f32, 1.25, 1.5, 2.] {
                        let x = ((item.rc.left + item.rc.right) * scale / 2.).round() / scale;
                        let y = ((item.rc.top + item.rc.bottom) * scale / 2.).round() / scale;
                        assert_eq!(layout.hit(x, y), Some(i));
                    }
                }
            }
        }
    }
}
#[test]
fn compact_stop_and_control_positions() {
    let views = examples();
    let area = |index: usize, action| {
        Layout::new(&views[index], 512.)
            .items
            .into_iter()
            .find(|b| b.action == Some(action))
            .unwrap()
            .rc
    };
    assert_eq!(area(0, Action::Start), area(1, Action::Start));
    assert_eq!(area(2, Action::Stop), area(3, Action::Stop));
    assert_eq!(area(4, Action::Stop).width(), BUTTON);
    assert_eq!(
        area(2, Action::ToggleSnapshotVisibility),
        area(3, Action::ToggleSnapshotVisibility)
    );
    assert_eq!(area(5, Action::Copy), area(6, Action::Copy));
    assert_eq!(area(7, Action::Close).width(), BUTTON);
    assert!(area(7, Action::CancelExport).width() > BUTTON);
}
#[test]
#[ignore = "需要实际 D3D11 设备，将合成工具条写入 target 供人工比对"]
fn native_toolbar_sheet() {
    use crate::win::clipboard::{encode_png_wic, BgraImage};
    use windows::{
        Foundation::Numerics::Matrix3x2,
        Win32::{
            Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            System::Com::COINIT_APARTMENTTHREADED,
        },
    };
    let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED).unwrap();
    let gpu = SharedGpu::new().unwrap();
    unsafe {
        let fonts = Fonts::new(&gpu).unwrap();
        let dc = gpu
            .d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .unwrap();
        for dpi in [96., 144.] {
            let scale = dpi / 96.;
            let size = D2D_SIZE_U {
                width: (640. * scale) as u32,
                height: (553. * scale) as u32,
            };
            let mut props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let target = dc.CreateBitmap(size, None, 0, &props).unwrap();
            dc.SetDpi(dpi, dpi);
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.SetTransform(&Matrix3x2::identity());
            dc.Clear(Some(&rgba(219, 228, 240, 1.)));
            let canvas = Canvas {
                gpu: &gpu,
                dc: &dc,
                fonts: &fonts,
            };
            let mut y = 18.;
            for (i, v) in examples().iter().enumerate() {
                let width = if i == 6 { 400. } else { 524. };
                let layout = Layout::new(v, width);
                let (w, h) = if v.video.is_some() {
                    (width, PREVIEW_HEIGHT as f32)
                } else {
                    (layout.width(), HEIGHT)
                };
                dc.SetTransform(&Matrix3x2 {
                    M31: (640. - w) / 2.,
                    M32: y,
                    ..Matrix3x2::identity()
                });
                dc.PushAxisAlignedClip(
                    &D2D_RECT_F {
                        left: 0.,
                        top: 0.,
                        right: w,
                        bottom: h,
                    },
                    D2D1_ANTIALIAS_MODE_ALIASED,
                );
                canvas.draw(v, &layout, w, h, None);
                dc.PopAxisAlignedClip();
                y += h + 19.;
            }
            dc.EndDraw(None, None).unwrap();
            dc.SetTarget(None);
            props.bitmapOptions = D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
            let staging = dc.CreateBitmap(size, None, 0, &props).unwrap();
            staging.CopyFromBitmap(None, &target, None).unwrap();
            let map = staging.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut img = BgraImage {
                width: size.width,
                height: size.height,
                pixels: Vec::new(),
            };
            for y in 0..size.height as usize {
                let row = std::slice::from_raw_parts(
                    map.bits.add(y * map.pitch as usize),
                    size.width as usize * 4,
                );
                for pixel in row.as_chunks::<4>().0 {
                    let alpha = 255 - pixel[3] as u32;
                    for j in 0..3 {
                        img.pixels.push(
                            (pixel[j] as u32 + alpha * [240, 228, 219][j] / 255).min(255) as u8,
                        );
                    }
                    img.pixels.push(255);
                }
            }
            staging.Unmap().unwrap();
            std::fs::write(
                format!("target/record-toolbar-{dpi}.png"),
                encode_png_wic(&img).unwrap(),
            )
            .unwrap();
        }
    }
}
