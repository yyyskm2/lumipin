//! 仅使用程序生成的公开示例文字，不抓取真实桌面。执行时将调用已配置的在线服务。
use super::*;
use crate::config::{load_config, DataPaths, OcrEngineKind, TranslateEngineKind};
use crate::win::clipboard::save_image_wic;
use std::time::Instant;
use windows::Win32::Graphics::DirectWrite::*;

fn scene(gpu: &SharedGpu, kind: &str) -> BgraImage {
    let dark = kind == "editor";
    let bg = if dark { (25, 32, 44) } else { (250, 251, 253) };
    let base = BgraImage::new_solid(860, 360, bg.0, bg.1, bg.2, 255);
    bake_document_to_bgra(gpu, &base, &AnnotationDoc::new(), |dc| unsafe {
        let draw = |x: f32, y: f32, size: f32, text: &str| {
            let fmt = gpu
                .dwrite_factory
                .CreateTextFormat(
                    windows::core::w!("Segoe UI"),
                    None,
                    if size > 25. {
                        DWRITE_FONT_WEIGHT_BOLD
                    } else {
                        DWRITE_FONT_WEIGHT_NORMAL
                    },
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    windows::core::w!("en-US"),
                )
                .unwrap();
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).unwrap();
            let ink = if dark {
                rgba(224, 233, 245, 1.)
            } else {
                rgba(34, 47, 61, 1.)
            };
            let brush = dc.CreateSolidColorBrush(&ink, None).unwrap();
            dc.DrawText(
                &text.encode_utf16().collect::<Vec<_>>(),
                &fmt,
                &D2D_RECT_F {
                    left: x,
                    top: y,
                    right: 856.,
                    bottom: 355.,
                },
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        };
        match kind {
            "web" => {
                draw(28., 18., 35., "A practical guide to better photos");
                draw(
                    28.,
                    90.,
                    22.,
                    "Start with soft light and a simple background. Move closer to the",
                );
                draw(
                    28.,
                    122.,
                    22.,
                    "subject and leave a little space around the edges of the frame.",
                );
                draw(28., 198., 27., "Try it yourself");
                draw(
                    28.,
                    254.,
                    21.,
                    "Compare the two results before saving your changes.",
                );
            }
            "columns" => {
                for (x, h, lines) in [
                    (
                        24.,
                        "Local storage",
                        [
                            "Keep files on this device.",
                            "No network connection needed.",
                            "Open folder",
                        ],
                    ),
                    (
                        454.,
                        "Cloud backup",
                        [
                            "Sync files across devices.",
                            "Choose a backup schedule.",
                            "Manage account",
                        ],
                    ),
                ] {
                    draw(x, 28., 30., h);
                    for (i, line) in lines.into_iter().enumerate() {
                        draw(x, [108., 142., 245.][i], 21., line);
                    }
                }
            }
            "table" => {
                for (i, row) in [
                    ["Product name", "Quantity", "Status", "Total cost"],
                    ["Travel bag", "12", "Ready to ship", "$240.00"],
                    ["Desk lamp", "18", "Out of stock", "$360.00"],
                    ["Coffee mug", "24", "In progress", "$120.00"],
                ]
                .into_iter()
                .enumerate()
                {
                    let y = 25. + i as f32 * 76.;
                    for (j, label) in row.into_iter().enumerate() {
                        draw([27., 285., 472., 698.][j], y, 21., label);
                    }
                    let brush = dc
                        .CreateSolidColorBrush(&rgba(175, 182, 191, 1.), None)
                        .unwrap();
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: 25.,
                            right: 835.,
                            top: y + 46.,
                            bottom: y + 48.,
                        },
                        &brush,
                    );
                }
            }
            "editor" => {
                draw(26., 20., 32., "Workspace settings");
                draw(26., 102., 22., "Show line numbers");
                draw(655., 102., 22., "Enabled");
                draw(26., 156., 22., "Save files automatically");
                draw(655., 156., 22., "After delay");
                draw(26., 210., 22., "Default file encoding");
                draw(655., 210., 22., "UTF-8");
                draw(560., 295., 21., "Cancel");
                draw(735., 295., 21., "Apply");
            }
            _ => unreachable!(),
        }
    })
    .unwrap()
}

#[test]
#[ignore = "会调用用户配置的 AI 和第三方免费翻译，可能产生费用"]
fn real_overlay_switch() {
    let mut cfg = load_config(&DataPaths::detect_runtime());
    assert_eq!(cfg.translate_engine, TranslateEngineKind::OpenAiCompat);
    cfg.translate_fallback_to_free = false;
    cfg.ocr_engine = OcrEngineKind::RapidOcr;
    cfg.target_lang = "zh-CN".into();
    let gpu = SharedGpu::new().unwrap();
    let dir = std::path::PathBuf::from("target/live");
    std::fs::create_dir_all(&dir).unwrap();
    let mut errors = Vec::new();
    for (i, kind) in ["web", "columns", "table", "editor"]
        .into_iter()
        .enumerate()
    {
        let image = scene(&gpu, kind);
        save_image_wic(&image, &dir.join(format!("{kind}-original.png"))).unwrap();
        let b = RectPx::new(0, 0, 860, 360);
        let mon = MonitorInfo {
            bounds_px: b,
            work_area_px: b,
            dpi: [96, 120, 144, 192][i],
            is_primary: true,
        };
        let snap = DesktopSnapshot {
            desktop: crate::coords::VirtualDesktop::from_monitors(vec![mon]),
            image,
        };
        let mut rt = prepare_overlay(&gpu, &cfg, snap, vec![], vec![]).unwrap();
        rt.session.selection_px = Some(b);
        rt.session.phase = CapturePhase::Selected;
        rt.repaint_all();
        for (j, label) in ["ai", "free", "back"].into_iter().enumerate() {
            if j == 2 && i != 0 {
                break;
            }
            let start = Instant::now();
            if j == 0 {
                rt.trigger_in_place_translate()
            } else {
                let buttons = &rt.windows[0].hit_buttons;
                let scale = mon.scale_factor();
                for (rc, btn) in buttons {
                    assert!(
                        rc.left >= 0.
                            && rc.top >= 0.
                            && rc.right * scale <= 861.
                            && rc.bottom * scale <= 361.,
                        "{kind} {btn:?} {rc:?}"
                    );
                }
                let (rc, _) = buttons
                    .iter()
                    .find(|(_, b)| *b == ToolbarBtn::SwitchSource)
                    .unwrap();
                let hit = buttons
                    .iter()
                    .rev()
                    .find(|(r, _)| {
                        r.contains((rc.left + rc.right) * 0.5, (rc.top + rc.bottom) * 0.5)
                    })
                    .unwrap();
                assert_eq!(hit.1, ToolbarBtn::SwitchSource);
                rt.handle_toolbar_button(hit.1, rt.primary_hwnd);
            }
            if j == 1 {
                crate::win::jobs::QUICK.flush();
            } else {
                TRANSLATE.flush();
            }
            rt.drain_async_messages();
            assert_eq!(
                rt.source.engine(&cfg),
                if j == 1 {
                    TranslateEngineKind::FreeMulti
                } else {
                    TranslateEngineKind::OpenAiCompat
                }
            );
            let status = rt.status_toast.as_deref().unwrap_or("");
            if !status.starts_with("已翻译") {
                println!("{kind}/{label}: {status}");
                errors.push(format!("{kind}/{label}"));
                continue;
            }
            let layouts = &rt.overlay_layouts;
            if kind == "editor" && layouts.len() != 9 {
                errors.push(format!("{kind}: 界面行错误合并"));
            }
            if kind == "table" {
                for value in ["12", "18", "24", "$240.00", "$360.00", "$120.00"] {
                    if !layouts
                        .iter()
                        .any(|l| l.original_text == value && l.translated_text == value)
                    {
                        errors.push(format!("{label} 金额或数量变化 {value}"));
                    }
                }
            }
            let pairs = layouts
                .iter()
                .map(|l| (&l.original_text, &l.translated_text))
                .collect::<Vec<_>>();
            std::fs::write(
                dir.join(format!("{kind}-{label}.json")),
                serde_json::to_vec(&pairs).unwrap(),
            )
            .unwrap();
            let overlap = layouts
                .iter()
                .enumerate()
                .map(|(a, x)| {
                    layouts[..a]
                        .iter()
                        .filter(|z| !x.render_rect_px.intersect(z.render_rect_px).is_empty())
                        .count()
                })
                .sum::<usize>();
            println!(
                "{kind}/{label} {:?} blocks={} overlaps={} min_font={:.1}",
                start.elapsed(),
                layouts.len(),
                overlap,
                layouts.iter().map(|l| l.font_size_px).fold(100., f32::min)
            );
            for l in layouts {
                println!(
                    "{} => {} ({:.1})",
                    l.original_text, l.translated_text, l.font_size_px
                );
            }
            if overlap > 0
                || layouts.is_empty()
                || !layouts.iter().any(|x| {
                    x.translated_text
                        .chars()
                        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                })
            {
                errors.push(format!("{kind}/{label}"));
            }
            let (_, out) = rt.bake_final_selection_image().unwrap();
            save_image_wic(&out, &dir.join(format!("{kind}-{label}.png"))).unwrap();
        }
        rt.reset_recognition();
        assert_eq!(rt.source.engine(&cfg), TranslateEngineKind::OpenAiCompat);
    }
    assert!(errors.is_empty(), "{errors:?}");
}

/// 复用在线测试留下的文本对，在本地重复排版，不再调用翻译服务。
#[test]
#[ignore = "需要先运行 real_overlay_switch 并安装本地 OCR 模型"]
fn replay_overlay() {
    let cfg = load_config(&DataPaths::detect_runtime());
    let gpu = SharedGpu::new().unwrap();
    let dir = std::path::Path::new("target/live");
    let out = dir.join("replay");
    std::fs::create_dir_all(&out).unwrap();
    for kind in ["web", "columns", "table", "editor"] {
        let base = scene(&gpu, kind);
        let doc = crate::ocr::recognize_local_offline(&base, &cfg).unwrap();
        for label in ["ai", "free", "back"] {
            if label == "back" && kind != "web" {
                continue;
            }
            let name = format!("{kind}-{label}");
            let pairs: Vec<(String, String)> =
                serde_json::from_slice(&std::fs::read(dir.join(format!("{name}.json"))).unwrap())
                    .unwrap();
            assert_eq!(pairs.len(), doc.blocks.len());
            let texts = pairs
                .into_iter()
                .zip(&doc.blocks)
                .map(|((source, text), b)| {
                    assert_eq!(source, b.text);
                    text
                })
                .collect::<Vec<_>>();
            let layouts = layout_translation_overlay(&base, &doc.blocks, &texts);
            for (i, l) in layouts.iter().enumerate() {
                assert!(layouts[..i]
                    .iter()
                    .all(|prev| prev.render_rect_px.intersect(l.render_rect_px).is_empty()));
            }
            let result = bake_document_to_bgra(&gpu, &base, &AnnotationDoc::new(), |dc| {
                crate::translate::overlay_layout::draw_translation_overlay_d2d(
                    dc,
                    &gpu.dwrite_factory,
                    &layouts,
                    &[],
                )
            })
            .unwrap();
            save_image_wic(&result, &out.join(format!("{name}.png"))).unwrap();
        }
    }
}
