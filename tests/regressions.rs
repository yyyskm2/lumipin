#![cfg(test)]

#[test]
fn release_version_matches_windows_resources_and_changelog() {
    let version = env!("CARGO_PKG_VERSION");
    let numeric = version.replace('.', ",");
    let resource = include_str!("../assets/lumipin.rc");
    for directive in ["FILEVERSION", "PRODUCTVERSION"] {
        let expected = format!("{directive} {numeric},0");
        assert!(
            resource.lines().any(|line| line.trim() == expected),
            "{expected}"
        );
    }
    assert!(resource.contains(&format!(r#"VALUE "FileVersion", "{version}.0""#)));
    assert!(resource.contains(&format!(r#"VALUE "ProductVersion", "{version}""#)));
    assert!(include_str!("../assets/app.manifest")
        .contains(&format!(r#"<assemblyIdentity version="{version}.0""#)));
    assert!(include_str!("../CHANGELOG.md")
        .lines()
        .find(|line| line.starts_with("## "))
        .is_some_and(|heading| heading.starts_with(&format!("## v{version} "))));
}

use lumipin::{
    annotate::{
        render::bake_document_to_bgra, AnnotationDoc, AnnotationKind, AnnotationStyle, MosaicMode,
    },
    capture::session::CaptureSession,
    config::{load_config, save_config, AppConfig, DataPaths, TranslateEngineKind},
    coords::{MonitorInfo, PointPx, RectPx, VirtualDesktop},
    pin::{PinDocument, PinId},
    translate::{
        http::HttpTransport,
        openai_compat::parse_openai_batch_json,
        overlay_layout::{draw_translation_overlay_d2d, BackgroundStyle, OverlayBlockLayout},
        TranslateDispatcher,
    },
    win::{clipboard::BgraImage, gpu::SharedGpu},
};
use std::sync::{Arc, Mutex};
struct Dummy(Mutex<Vec<String>>);
impl HttpTransport for Dummy {
    fn request(
        &self,
        _: &str,
        url: &str,
        _: &[(&str, &str)],
        _: Option<&[u8]>,
        _: u32,
    ) -> Result<(u16, Vec<u8>), String> {
        self.0.lock().unwrap().push(url.to_string());
        if url.contains("googleapis.com") {
            return Ok((200, br#"[[["mock"]]]"#.to_vec()));
        }
        Err("simulated failure".to_string())
    }
}
#[test]
fn no_fallback() {
    let t = Arc::new(Dummy(Mutex::new(vec![])));
    let mut d = TranslateDispatcher::new(t.clone());
    let cfg = AppConfig {
        translate_engine: TranslateEngineKind::OpenAiCompat,
        translate_fallback_to_free: false,
        ..Default::default()
    };
    let res = d.translate_blocks(1, &["dummy123".into()], "auto", "zh-CN", &cfg);
    println!("mock only: {:?} {:?}", res, t.0.lock().unwrap());
    assert!(res.is_err() && t.0.lock().unwrap().is_empty());
}
#[test]
fn reject_no_text() {
    let out = parse_openai_batch_json(r#"{"items":[{"id":0}]}"#, 1);
    println!("no text => {out:?}");
    assert!(out.is_err());
}
#[test]
fn keep_undecodable_key() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lumipin-review-{stamp}"));
    std::fs::create_dir(&dir).unwrap();
    let paths = DataPaths {
        config_file: dir.join("config.json"),
        data_dir: dir,
        portable: false,
    };
    std::fs::write(
        &paths.config_file,
        r#"{"translate_api":{"encrypted_api_key":"dpapi:invalid"}}"#,
    )
    .unwrap();
    let mut cfg = load_config(&paths);
    cfg.last_save_dir = "demo".into();
    save_config(&paths, &cfg).unwrap();
    let saved = std::fs::read_to_string(&paths.config_file).unwrap();
    std::fs::remove_file(&paths.config_file).unwrap();
    std::fs::remove_dir(&paths.data_dir).unwrap();
    assert!(saved.contains("dpapi:invalid"));
}
#[test]
fn restore_history_after_monitor_change() {
    let b = RectPx::new(0, 0, 1920, 1080);
    let m = MonitorInfo {
        bounds_px: b,
        work_area_px: b,
        dpi: 96,
        is_primary: true,
    };
    let mut s = CaptureSession::new(VirtualDesktop::from_monitors(vec![m]), vec![]);
    s.recent_selections.push(RectPx::new(1919, 100, 2020, 200));
    s.step_selection_history(-1);
    println!("clipped={:?}", s.selection_px);
    s.nudge_selection(-1, 0, true);
}
#[test]
fn long_pin_size() {
    let p = PinDocument::new(
        PinId(1),
        BgraImage::new_solid(32, 30000, 0, 0, 0, 255),
        PointPx::new(0, 0),
    );
    println!(
        "display={}x{} window={:?}",
        p.display_image.width,
        p.display_image.height,
        p.window_pixel_size()
    );
    assert!(p.window_pixel_size().1 <= lumipin::pin::MAX_GPU_TEXTURE_DIM);
}
#[test]
#[ignore]
fn long_export() {
    let gpu = SharedGpu::new().unwrap();
    let img = BgraImage::new_solid(32, 30000, 0, 0, 0, 255);
    let result = bake_document_to_bgra(&gpu, &img, &AnnotationDoc::new(), |_| {});
    println!("long export error {:?}", result.as_ref().err());
    assert!(result.is_ok());
}
#[test]
#[ignore]
fn mask_over_translation() {
    let gpu = SharedGpu::new().unwrap();
    let base = BgraImage::new_solid(160, 64, 145, 150, 140, 255);
    let mut a = AnnotationDoc::new();
    let st = AnnotationStyle {
        mosaic_mode: MosaicMode::Solid,
        r: 0,
        g: 0,
        b: 0,
        ..Default::default()
    };
    a.push_item(
        st,
        AnnotationKind::MosaicRect {
            x0: 5.,
            y0: 5.,
            x1: 155.,
            y1: 59.,
        },
    );
    let rect = RectPx::new(10, 10, 150, 54);
    let lay = OverlayBlockLayout {
        block_id: 0,
        orig_rect_px: rect,
        render_rect_px: rect,
        original_text: "dummy".into(),
        translated_text: "12345".into(),
        background: BackgroundStyle::SolidSeamless {
            r: 255,
            g: 255,
            b: 255,
        },
        text_rgb: (0, 0, 0),
        font_size_px: 18.0,
    };
    let plain = bake_document_to_bgra(&gpu, &base, &a, |_| {}).unwrap();
    let out = bake_document_to_bgra(&gpu, &base, &a, |dc| {
        draw_translation_overlay_d2d(dc, &gpu.dwrite_factory, std::slice::from_ref(&lay), &[])
    })
    .unwrap();
    println!(
        "mask alone {:?}, with translation {:?}",
        plain.get_rgba(120, 32),
        out.get_rgba(120, 32)
    );
    assert_eq!(plain.get_rgba(120, 32), Some((0, 0, 0, 255)));
    assert!(out.pixels == plain.pixels, "mask changed");
}
#[test]
#[ignore]
fn eraser_on_wide_image() {
    let gpu = SharedGpu::new().unwrap();
    let mut a = AnnotationDoc::new();
    let st = AnnotationStyle {
        filled: true,
        r: 255,
        g: 0,
        b: 0,
        ..Default::default()
    };
    a.push_item(
        st,
        AnnotationKind::Rect {
            x0: 5.,
            y0: 5.,
            x1: 60.,
            y1: 60.,
        },
    );
    a.push_eraser_stroke(vec![(32., 32.)], 10.);
    for w in [8192, 8193] {
        let img = BgraImage::new_solid(w, 64, 0, 0, 0, 255);
        let out = bake_document_to_bgra(&gpu, &img, &a, |_| {}).unwrap();
        println!("width={w}, erased pixel={:?}", out.get_rgba(32, 32));
        assert_eq!(out.get_rgba(32, 32), img.get_rgba(32, 32));
    }
}
#[test]
fn ime_cancel_keeps_selection_text() {
    let mut edit = lumipin::win::text_input::MultilineTextInput::from_text("测试");
    edit.anchor = 0;
    edit.start_ime();
    edit.update_ime("abc".into());
    edit.end_ime();
    assert_eq!(edit.text, "测试");
}
#[test]
fn hover_refresh_keeps_tab_choice() {
    use lumipin::capture::detect::WindowRect;
    let b = RectPx::new(0, 0, 1920, 1080);
    let m = MonitorInfo {
        bounds_px: b,
        work_area_px: b,
        dpi: 96,
        is_primary: true,
    };
    let win = WindowRect {
        hwnd_raw: 1,
        rect_px: RectPx::new(50, 50, 650, 500),
        title: "test".into(),
        child_rects: vec![RectPx::new(110, 110, 300, 180)],
    };
    let mut s = CaptureSession::new(VirtualDesktop::from_monitors(vec![m]), vec![win]);
    let pt = PointPx::new(130, 130);
    s.on_mouse_move(pt);
    s.cycle_hover_depth(1);
    let picked = s.current_hover_rect();
    s.apply_window_uia_tree(1, vec![RectPx::new(110, 110, 300, 180)]);
    assert_eq!(s.current_hover_rect(), picked);
}

#[test]
#[ignore]
fn vector_annotation_survives_over_mask_and_translation() {
    use lumipin::annotate::render::bake_annotations_only;
    let gpu = SharedGpu::new().unwrap();
    let base = BgraImage::new_solid(160, 80, 140, 150, 160, 255);
    let mut doc = AnnotationDoc::new();
    doc.push_item(
        AnnotationStyle {
            mosaic_mode: MosaicMode::Solid,
            r: 0,
            g: 0,
            b: 0,
            ..Default::default()
        },
        AnnotationKind::MosaicRect {
            x0: 10.0,
            y0: 10.0,
            x1: 150.0,
            y1: 70.0,
        },
    );
    // 仅有打码时走免 GPU 快路径
    let mask_only = bake_annotations_only(&gpu, &base, &doc).unwrap();
    assert_eq!(mask_only.get_rgba(30, 40), Some((0, 0, 0, 255)));

    // 在打码区上方叠加实心红色矩形矢量标注
    doc.push_item(
        AnnotationStyle {
            filled: true,
            r: 255,
            g: 0,
            b: 0,
            stroke_width: 4.0,
            ..Default::default()
        },
        AnnotationKind::Rect {
            x0: 70.0,
            y0: 24.0,
            x1: 110.0,
            y1: 56.0,
        },
    );
    let rect = RectPx::new(15, 15, 145, 65);
    let lay = OverlayBlockLayout {
        block_id: 0,
        orig_rect_px: rect,
        render_rect_px: rect,
        original_text: "secret".into(),
        translated_text: "译文".into(),
        background: BackgroundStyle::SolidSeamless {
            r: 255,
            g: 255,
            b: 255,
        },
        text_rgb: (0, 0, 0),
        font_size_px: 18.0,
    };
    let out = bake_document_to_bgra(&gpu, &base, &doc, |dc| {
        draw_translation_overlay_d2d(dc, &gpu.dwrite_factory, std::slice::from_ref(&lay), &[])
    })
    .unwrap();
    // 打码区内未画矢量处仍严格保持纯黑，绝不被白色译文覆盖
    assert_eq!(out.get_rgba(30, 40), Some((0, 0, 0, 255)));
    // 打码区上方的红色矢量矩形在导出后清晰保留，与预览一致
    let (r, g, b, _) = out.get_rgba(70, 40).unwrap();
    assert!(
        r > 180 && g < 40 && b < 40,
        "打码上方的红框应保留，实际=({r},{g},{b})"
    );
}
