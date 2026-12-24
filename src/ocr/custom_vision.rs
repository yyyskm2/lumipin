//! 预留高精度视觉 OCR（OpenAI 兼容 Vision API）与 LumiPin 统一轻量 JSON HTTP OCR 契约实现。

use crate::config::{base64_encode, CustomApiConfig, OcrEngineKind};
use crate::coords::RectPx;
use crate::ocr::{OcrBackend, OcrBlock, OcrDocument, OcrLine, OcrWord};
use crate::translate::http::HttpTransport;
use crate::win::clipboard::{encode_png_wic, BgraImage};
use serde_json::{json, Value};
use std::sync::Arc;

const VISION_TIMEOUT_MS: u32 = 25_000;

/// 可选高精度云端/自建 OCR 后端（明确标记为非本地离线，绝不被贴图后台预 OCR 静默触发）。
pub struct CustomVisionOcrBackend<T: HttpTransport> {
    pub kind: OcrEngineKind,
    pub api: CustomApiConfig,
    pub transport: Arc<T>,
}

impl<T: HttpTransport> CustomVisionOcrBackend<T> {
    pub fn new(kind: OcrEngineKind, api: CustomApiConfig, transport: Arc<T>) -> Self {
        Self {
            kind,
            api,
            transport,
        }
    }
}

/// 剥离大模型可能包裹的 Markdown ```json ... ``` 代码围栏。
pub(crate) fn strip_markdown_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after) = trimmed.strip_prefix("```") {
        let body = match after.find('\n') {
            Some(idx) => &after[idx + 1..],
            None => after,
        };
        if let Some(end) = body.rfind("```") {
            return body[..end].trim();
        }
        return body.trim();
    }
    trimmed
}

/// 解析 OpenAI Vision 返回的结构化坐标 JSON（支持归一化 `[ymin, xmin, ymax, xmax]` 0..1000；无坐标时平滑降级为纯文本块）。
pub fn parse_vision_ocr_json(raw: &str, img_w: u32, img_h: u32) -> Result<OcrDocument, String> {
    let cleaned = strip_markdown_json_fence(raw);
    if cleaned.is_empty() {
        return Ok(OcrDocument::default());
    }

    if let Ok(val) = serde_json::from_str::<Value>(cleaned) {
        let detected_lang = val
            .get("detected_lang")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let Some(arr) = val.get("blocks").and_then(|v| v.as_array()) {
            let mut blocks = Vec::new();
            let mut missing = Vec::new();
            let mut lines = Vec::new();
            for item in arr {
                let text = item
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                let coords = item
                    .get("box")
                    .and_then(|v| v.as_array())
                    .filter(|b| b.len() == 4 && b.iter().all(|n| n.as_f64().is_some()));
                if coords.is_none() {
                    missing.push(lines.len());
                }
                let rect = if let Some(b) = coords {
                    if b.len() == 4 {
                        let ymin = b[0].as_f64().unwrap_or(0.0).clamp(0.0, 1000.0);
                        let xmin = b[1].as_f64().unwrap_or(0.0).clamp(0.0, 1000.0);
                        let ymax = b[2].as_f64().unwrap_or(1000.0).clamp(0.0, 1000.0);
                        let xmax = b[3].as_f64().unwrap_or(1000.0).clamp(0.0, 1000.0);
                        RectPx::new(
                            ((xmin / 1000.0) * img_w as f64).round() as i32,
                            ((ymin / 1000.0) * img_h as f64).round() as i32,
                            ((xmax / 1000.0) * img_w as f64).round() as i32,
                            ((ymax / 1000.0) * img_h as f64).round() as i32,
                        )
                    } else {
                        fallback_center_rect(img_w, img_h)
                    }
                } else {
                    fallback_center_rect(img_w, img_h)
                };
                if rect.is_empty() {
                    continue;
                }
                let idx = lines.len();
                lines.push(OcrLine {
                    rect_px: rect,
                    text: text.to_string(),
                    words: vec![OcrWord {
                        rect_px: rect,
                        text: text.to_string(),
                    }],
                });
                blocks.push(OcrBlock {
                    id: blocks.len(),
                    rect_px: rect,
                    text: text.to_string(),
                    line_indices: vec![idx],
                });
            }
            // 无坐标的段落不能全部画在中心。优先选择未被已知文字框占用的最大纵向空白。
            if missing.len() > 1 || (!missing.is_empty() && lines.len() > 1) {
                let area = fallback_center_rect(img_w, img_h);
                let mut intervals: Vec<_> = lines
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !missing.contains(i))
                    .map(|(_, l)| (l.rect_px.top, l.rect_px.bottom))
                    .collect();
                intervals.sort_unstable();
                intervals.push((area.bottom, area.bottom));
                let mut start = area.top;
                let mut best = (start, start);
                for (t, b) in intervals {
                    if t.min(area.bottom) - start > best.1 - best.0 {
                        best = (start, t.min(area.bottom));
                    }
                    start = start.max(b);
                }
                let n = missing.len() as i64;
                if best.1 - best.0 < n as i32 {
                    return Err("文字定位不完整，请缩小选区或使用本地 OCR".into());
                }
                let boundary = |i: i64| best.0 + (((best.1 - best.0) as i64 * i) / n) as i32;
                for (j, i) in missing.into_iter().enumerate() {
                    let r = RectPx::new(
                        area.left,
                        boundary(j as i64),
                        area.right,
                        boundary(j as i64 + 1),
                    );
                    lines[i].rect_px = r;
                    lines[i].words[0].rect_px = r;
                    blocks[i].rect_px = r;
                }
            }
            return Ok(OcrDocument {
                blocks,
                lines,
                detected_language: detected_lang,
            });
        }
    }

    // 模型返回纯文本无坐标时平滑降级为居中可读块，不抛错崩溃。
    let rect = fallback_center_rect(img_w, img_h);
    Ok(OcrDocument {
        blocks: vec![OcrBlock {
            id: 0,
            rect_px: rect,
            text: cleaned.to_string(),
            line_indices: vec![0],
        }],
        lines: vec![OcrLine {
            rect_px: rect,
            text: cleaned.to_string(),
            words: vec![OcrWord {
                rect_px: rect,
                text: cleaned.to_string(),
            }],
        }],
        detected_language: None,
    })
}

fn fallback_center_rect(w: u32, h: u32) -> RectPx {
    let pad_x = (w / 12).min(24) as i32;
    let pad_y = (h / 12).min(24) as i32;
    RectPx::new(
        pad_x,
        pad_y,
        (w as i32 - pad_x).max(pad_x + 16),
        (h as i32 - pad_y).max(pad_y + 16),
    )
}

/// 解析 LumiPin 统一轻量 JSON HTTP OCR 契约响应：`{ "blocks": [{ "rect": [x, y, w, h], "text": "..." }], "detected_lang": "..." }`。
pub fn parse_custom_http_ocr_json(raw: &str) -> Result<OcrDocument, String> {
    let val: Value = serde_json::from_str(strip_markdown_json_fence(raw))
        .map_err(|e| format!("自定义 HTTP OCR JSON 解析失败: {e}"))?;
    let detected_lang = val
        .get("detected_lang")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let arr = val
        .get("blocks")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "自定义 HTTP OCR 响应缺少 blocks 数组".to_string())?;
    let mut blocks = Vec::new();
    let mut lines = Vec::new();
    for item in arr {
        let text = item
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let Some(rc) = item.get("rect").and_then(|v| v.as_array()) else {
            continue;
        };
        if text.is_empty() || rc.len() != 4 {
            continue;
        }
        let x = rc[0].as_i64().unwrap_or(0) as i32;
        let y = rc[1].as_i64().unwrap_or(0) as i32;
        let w = rc[2].as_i64().unwrap_or(0) as i32;
        let h = rc[3].as_i64().unwrap_or(0) as i32;
        let rect = RectPx::new(x, y, x + w, y + h);
        if rect.is_empty() {
            continue;
        }
        let idx = lines.len();
        lines.push(OcrLine {
            rect_px: rect,
            text: text.to_string(),
            words: vec![OcrWord {
                rect_px: rect,
                text: text.to_string(),
            }],
        });
        blocks.push(OcrBlock {
            id: blocks.len(),
            rect_px: rect,
            text: text.to_string(),
            line_indices: vec![idx],
        });
    }
    Ok(OcrDocument {
        blocks,
        lines,
        detected_language: detected_lang,
    })
}

impl<T: HttpTransport> OcrBackend for CustomVisionOcrBackend<T> {
    fn is_local_offline(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        match self.kind {
            OcrEngineKind::OpenAiVision => "OpenAI Vision OCR",
            OcrEngineKind::CustomHttp => "Custom HTTP OCR",
            OcrEngineKind::WinRt => "WinRT",
            OcrEngineKind::RapidOcr => "RapidOCR",
        }
    }

    fn recognize(&self, image: &BgraImage, source_lang: &str) -> Result<OcrDocument, String> {
        let base_url = self.api.base_url.trim().trim_end_matches('/');
        if base_url.is_empty() {
            return Err("未配置自定义视觉 OCR 接口地址".to_string());
        }
        let png = encode_png_wic(image)?;
        let b64 = base64_encode(&png);

        match self.kind {
            OcrEngineKind::CustomHttp => {
                let payload = json!({
                    "image_base64": b64,
                    "source_lang": source_lang,
                });
                let body =
                    serde_json::to_vec(&payload).map_err(|e| format!("序列化请求失败: {e}"))?;
                let mut headers = vec![("Content-Type", "application/json")];
                let auth_val = if !self.api.api_key.trim().is_empty() {
                    Some(format!("Bearer {}", self.api.api_key.trim()))
                } else {
                    None
                };
                if let Some(ref a) = auth_val {
                    headers.push(("Authorization", a.as_str()));
                }
                let (status, bytes) = self.transport.request(
                    "POST",
                    base_url,
                    &headers,
                    Some(&body),
                    VISION_TIMEOUT_MS,
                )?;
                if !(200..300).contains(&status) {
                    return Err(format!("自定义 HTTP OCR 返回状态码 {status}"));
                }
                let text = String::from_utf8_lossy(&bytes);
                parse_custom_http_ocr_json(&text)
            }
            OcrEngineKind::OpenAiVision => {
                if self.api.api_key.trim().is_empty() {
                    return Err("未配置 OpenAI 视觉 OCR API Key".to_string());
                }
                let endpoint = if base_url.ends_with("/chat/completions") {
                    base_url.to_string()
                } else {
                    format!("{base_url}/chat/completions")
                };
                let prompt = format!(
                    "Extract all visible text blocks from this image (source language hint: {source_lang}). \
                     Return ONLY valid JSON: {{\"detected_lang\":\"<iso>\",\"blocks\":[{{\"box\":[ymin,xmin,ymax,xmax],\"text\":\"...\"}}]}} \
                     where box coordinates are integers in 0..1000."
                );
                let data_url = format!("data:image/png;base64,{b64}");
                let payload = json!({
                    "model": self.api.model,
                    "temperature": 0.0,
                    "messages": [{
                        "role": "user",
                        "content": [
                            {"type": "text", "text": prompt},
                            {"type": "image_url", "image_url": {"url": data_url}}
                        ]
                    }]
                });
                let body = serde_json::to_vec(&payload)
                    .map_err(|e| format!("序列化 Vision 请求失败: {e}"))?;
                let auth = format!("Bearer {}", self.api.api_key.trim());
                let headers = [
                    ("Content-Type", "application/json"),
                    ("Authorization", auth.as_str()),
                ];
                let (status, bytes) = self.transport.request(
                    "POST",
                    &endpoint,
                    &headers,
                    Some(&body),
                    VISION_TIMEOUT_MS,
                )?;
                if !(200..300).contains(&status) {
                    return Err(format!("OpenAI Vision OCR HTTP {status}"));
                }
                let json_resp: Value = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("解析 Vision API 响应失败: {e}"))?;
                let content = json_resp
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(|s| s.as_str())
                    .ok_or_else(|| "Vision API 响应缺少 content 字段".to_string())?;
                parse_vision_ocr_json(content, image.width, image.height)
            }
            OcrEngineKind::WinRt | OcrEngineKind::RapidOcr => {
                Err("CustomVisionOcrBackend 不用于本地离线 OCR 模式".to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_boxes_do_not_stack() {
        let d = parse_vision_ocr_json(
            r#"{"blocks":[{"text":"One"},{"text":"Two"},{"text":"Three","box":[0,0,200,500]}]}"#,
            500,
            400,
        )
        .unwrap();
        assert_eq!(d.blocks.len(), 3);
        assert!(d.blocks[0].rect_px.bottom <= d.blocks[1].rect_px.top);
        assert!(d.blocks[2].rect_px.bottom <= d.blocks[0].rect_px.top);
    }
    #[test]
    fn test_parse_vision_ocr_json_with_fenced_normalized_coords() {
        let raw = "```json\n{\"detected_lang\":\"ja\",\"blocks\":[{\"box\":[100,200,250,800],\"text\":\"こんにちは世界\"}]}\n```";
        let doc = parse_vision_ocr_json(raw, 1000, 500).unwrap();
        assert_eq!(doc.detected_language.as_deref(), Some("ja"));
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].text, "こんにちは世界");
        assert_eq!(doc.blocks[0].rect_px, RectPx::new(200, 50, 800, 125));
    }

    #[test]
    fn test_parse_vision_ocr_falls_back_cleanly_on_plain_text() {
        let doc = parse_vision_ocr_json("纯文本模型回复没有坐标", 400, 200).unwrap();
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].text, "纯文本模型回复没有坐标");
        assert!(!doc.blocks[0].rect_px.is_empty());
    }

    #[test]
    fn test_parse_custom_http_ocr_contract() {
        let json = r#"{"detected_lang":"en","blocks":[{"rect":[10,20,100,30],"text":"Login"}]}"#;
        let doc = parse_custom_http_ocr_json(json).unwrap();
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].rect_px, RectPx::new(10, 20, 110, 50));
        assert_eq!(doc.blocks[0].text, "Login");
    }
}
