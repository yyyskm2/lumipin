use super::*;

impl OverlayRuntime<'_> {
    pub(super) fn current_ocr_selected_text(&self) -> Option<String> {
        let (a, b) = (self.ocr_sel_anchor?, self.ocr_sel_head?);
        let txt = extract_selected_text(&self.ocr_glyphs, a, b);
        if txt.is_empty() {
            None
        } else {
            Some(txt)
        }
    }

    pub(super) fn current_trans_selected_text(&self) -> Option<String> {
        let (a, b) = (self.trans_sel_anchor?, self.trans_sel_head?);
        let txt = extract_selected_text(&self.trans_glyphs, a, b);
        if txt.is_empty() {
            None
        } else {
            Some(txt)
        }
    }

    /// 所见即所得返回当前可见文字层（译图态划选译文 / 原图或 OCR 态划选原文）的选中文本。
    pub(super) fn current_active_selected_text(&self) -> Option<String> {
        if self.translate_mode_active && self.show_translated {
            self.current_trans_selected_text()
        } else if self.ocr_mode_active || (self.translate_mode_active && !self.show_translated) {
            self.current_ocr_selected_text()
        } else {
            None
        }
    }

    pub(super) fn trigger_ocr_and_qr(&mut self) {
        let Ok((_, base)) = self.selection_base_image() else {
            return;
        };
        let img = if self.annotations.has_masks() {
            self.annotations.apply_mosaics_to_image(&base)
        } else {
            base
        };
        self.reset_recognition();
        self.commit_active_text_edit();
        self.active_tool = None;
        self.ocr_mode_active = true;
        self.translate_mode_active = false;
        self.show_translated = false;
        self.ocr_glyphs.clear();
        self.ocr_sel_anchor = None;
        self.ocr_sel_head = None;
        self.ocr_dragging = false;
        self.status_toast = Some("正在识别文字与二维码...".to_string());
        self.repaint_all();

        let ticket = self.latest_async_id.next();
        let rid = ticket.1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.cfg.clone();
        let src_lang = self.source_lang.clone();

        if let Err(e) = OCR.latest(&ticket.clone(), move || {
            if !ticket.valid() {
                return;
            }
            let qrs = detect_qr_codes(&img);
            if !ticket.valid() {
                return;
            }
            let ocr = run_configured_ocr(&img, &src_lang, &cfg, &ticket);
            let _ = tx.send(OverlayAsyncMsg::OcrQrReady {
                request_id: rid,
                ocr,
                qrs,
            });
            unsafe {
                let _ = PostMessageW(
                    HWND(notify as *mut c_void),
                    WM_APP_OCR_READY,
                    WPARAM(rid as usize),
                    LPARAM(0),
                );
            }
        }) {
            self.status_toast = Some(e);
            self.repaint_all();
        }
    }

    pub(super) fn trigger_in_place_translate(&mut self) {
        self.translate_region(None);
    }
    pub(super) fn translate_region(&mut self, block: Option<usize>) {
        let Ok((_, base)) = self.selection_base_image() else {
            return;
        };
        let img = if self.annotations.has_masks() {
            self.annotations.apply_mosaics_to_image(&base)
        } else {
            base
        };
        let previous = self.overlay_layouts.clone();
        let source = self.source;
        let cached = self.ocr_doc.take();
        self.reset_recognition();
        self.source = source;
        self.ocr_doc = cached.clone();
        if let Some(document) = cached.as_ref().filter(|_| !previous.is_empty()) {
            self.overlay_layouts = previous.clone();
            self.show_translated = true;
            self.trans_glyphs = build_translation_selectable_glyphs(&previous);
            self.ocr_glyphs = build_selectable_glyphs(document);
        }
        self.commit_active_text_edit();
        self.active_tool = None;
        self.translate_mode_active = true;
        self.ocr_mode_active = false;
        self.trans_sel_anchor = None;
        self.trans_sel_head = None;
        self.trans_dragging = false;
        self.ocr_sel_anchor = None;
        self.ocr_sel_head = None;
        self.ocr_dragging = false;
        self.status_toast = Some(format!(
            "正在原位翻译 ({} → {})...",
            lang_display_label(&self.source_lang),
            lang_display_label(&self.target_lang)
        ));
        self.repaint_all();

        let ticket = self.latest_async_id.next();
        let rid = ticket.1;
        let tx = self.async_tx.clone();
        let notify = self.primary_hwnd.0 as isize;
        let cfg = self.source.request(self.cfg);
        let src_lang = self.source_lang.clone();
        let dst_lang = self.target_lang.clone();

        let mut disp = TranslateDispatcher::new_shared(Arc::new(CurrentTransport(ticket.clone())));
        let queue = if cfg.translate_engine == crate::config::TranslateEngineKind::FreeMulti {
            &crate::win::jobs::QUICK
        } else {
            &TRANSLATE
        };
        if let Err(e) = queue.latest(&ticket.clone(), move || {
            if !ticket.valid() {
                return;
            }
            match cached
                .map(Ok)
                .unwrap_or_else(|| run_configured_ocr(&img, &src_lang, &cfg, &ticket))
            {
                Ok(ocr_doc) if !ocr_doc.blocks.is_empty() => {
                    if !ticket.valid() {
                        return;
                    }
                    let _ = tx.send(OverlayAsyncMsg::Recognized {
                        request_id: rid,
                        doc: ocr_doc.clone(),
                    });
                    unsafe {
                        let _ = PostMessageW(
                            HWND(notify as *mut c_void),
                            WM_APP_TRANSLATE_READY,
                            WPARAM(rid as usize),
                            LPARAM(0),
                        );
                    }
                    let one = block.and_then(|id| ocr_doc.blocks.iter().find(|b| b.id == id));
                    let request = one.map(std::slice::from_ref).unwrap_or(&ocr_doc.blocks);
                    let tr_id = disp.next_request_id();
                    match disp.translate_ocr(tr_id, request, &src_lang, &dst_lang, &cfg) {
                        Ok(mut out) => {
                            if !ticket.valid() {
                                return;
                            }
                            if let Some(selected) = one {
                                let translated = out
                                    .translations
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| selected.text.clone());
                                out.translations = ocr_doc
                                    .blocks
                                    .iter()
                                    .map(|b| {
                                        if b.id == selected.id {
                                            translated.clone()
                                        } else {
                                            previous
                                                .iter()
                                                .find(|p| p.block_id == b.id)
                                                .map(|p| p.translated_text.clone())
                                                .unwrap_or_else(|| b.text.clone())
                                        }
                                    })
                                    .collect();
                            }
                            let layouts = layout_translation_overlay(
                                &img,
                                &ocr_doc.blocks,
                                &out.translations,
                            );
                            let _ = tx.send(OverlayAsyncMsg::TranslateReady {
                                request_id: rid,
                                ocr: ocr_doc,
                                layouts,
                                provider: out.provider,
                                fallback: out.used_fallback,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                                request_id: rid,
                                error: e,
                            });
                        }
                    }
                }
                Ok(_) => {
                    let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                        request_id: rid,
                        error: "选区内未识别到可翻译文字".to_string(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(OverlayAsyncMsg::TranslateFailed {
                        request_id: rid,
                        error: e,
                    });
                }
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(notify as *mut c_void),
                    WM_APP_TRANSLATE_READY,
                    WPARAM(rid as usize),
                    LPARAM(0),
                );
            }
        }) {
            self.status_toast = Some(e);
            self.repaint_all();
        }
    }

    pub(super) fn drain_async_messages(&mut self) {
        let latest = self.latest_async_id.current();
        let mut dirty = false;
        while let Ok(msg) = self.async_rx.try_recv() {
            match msg {
                OverlayAsyncMsg::OcrQrReady {
                    request_id,
                    ocr,
                    qrs,
                } => {
                    if request_id != latest {
                        continue;
                    }
                    self.qr_codes = qrs;
                    match ocr {
                        Ok(doc) => {
                            let line_n = doc.lines.len();
                            let qr_n = self.qr_codes.len();
                            self.ocr_glyphs = build_selectable_glyphs(&doc);
                            self.ocr_sel_anchor = None;
                            self.ocr_sel_head = None;
                            self.ocr_doc = Some(doc);
                            self.status_toast = Some(if qr_n > 0 {
                                format!("识别到 {line_n} 行文字与 {qr_n} 个二维码（可直接拖拽划选任意字词）")
                            } else if line_n > 0 {
                                format!(
                                    "识别到 {line_n} 行文字（直接拖动自由划选，Ctrl+C 复制选中）"
                                )
                            } else {
                                "未检测到文字或二维码".to_string()
                            });
                        }
                        Err(e) => {
                            self.status_toast = Some(e);
                        }
                    }
                    dirty = true;
                }
                OverlayAsyncMsg::Recognized { request_id, doc } => {
                    if request_id == latest {
                        self.status_toast =
                            Some(format!("正在翻译 {} 段 · Esc 取消", doc.blocks.len()));
                        self.ocr_glyphs = build_selectable_glyphs(&doc);
                        self.ocr_doc = Some(doc);
                        dirty = true;
                    }
                }
                OverlayAsyncMsg::TranslateReady {
                    request_id,
                    ocr,
                    layouts,
                    provider,
                    fallback,
                } => {
                    if request_id != latest {
                        continue;
                    }
                    if fallback {
                        self.source.0 = Some(crate::config::TranslateEngineKind::FreeMulti);
                    }
                    self.ocr_glyphs = build_selectable_glyphs(&ocr);
                    let mut layouts = layouts;
                    layouts.retain(|l| !self.annotations.overlaps_mask(l.render_rect_px));
                    self.trans_glyphs = build_translation_selectable_glyphs(&layouts);
                    self.trans_sel_anchor = None;
                    self.trans_sel_head = None;
                    self.ocr_sel_anchor = None;
                    self.ocr_sel_head = None;
                    self.ocr_doc = Some(ocr);
                    self.overlay_layouts = layouts;
                    self.show_translated = true;
                    self.status_toast = Some(format!(
                        "已翻译 [{provider}] · 按住空格看原文 · Ctrl+单击重译该段"
                    ));
                    dirty = true;
                }
                OverlayAsyncMsg::TranslateFailed { request_id, error } => {
                    if request_id != latest {
                        continue;
                    }
                    self.status_toast = Some(format!("翻译失败：{error}"));
                    dirty = true;
                }
            }
        }
        if dirty {
            self.repaint_all();
        }
    }
}
