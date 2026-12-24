//! 预留高精度视觉 OCR（OpenAI 兼容 Vision API）与 LumiPin 统一轻量 JSON HTTP OCR 契约实现。

use crate::config::{base64_encode, CustomApiConfig, OcrEngineKind};
use crate::coords::RectPx;
use crate::ocr::{OcrBackend, OcrBlock, OcrDocument, OcrLine, OcrWord};
use crate::translate::http::HttpTransport;
use crate::win::clipboard::{encode_png_wic, BgraImage};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};

const VISION_TIMEOUT_MS: u32 = 25_000;
const MAX_STRIP_ROWS_PER_BATCH: usize = 40;

/// 记录运行期内拒绝 `reasoning_effort` 字段的视觉端点。
static NO_VISION_REASONING_ENDPOINTS: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// 记录运行期内明确不支持图片输入的文本端点（去掉 reasoning_effort 后仍 400/422）。
static NO_VISION_ENDPOINTS: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn endpoint_key(endpoint: &str, model: &str) -> (String, String) {
    (endpoint.to_string(), model.to_string())
}

fn send_openai_vision_chat<T: HttpTransport>(
    api: &CustomApiConfig,
    prompt: &str,
    png_bytes: &[u8],
    transport: &Arc<T>,
    respect_no_vision_cache: bool,
) -> Result<String, String> {
    let base_url = api.base_url.trim().trim_end_matches('/');
    if base_url.is_empty() || api.api_key.trim().is_empty() || api.model.trim().is_empty() {
        return Err("未配置完整的 OpenAI 兼容视觉接口地址、模型或 Key".to_string());
    }
    let endpoint = if base_url.ends_with("/chat/completions") {
        base_url.to_string()
    } else {
        format!("{base_url}/chat/completions")
    };
    let cache_key = endpoint_key(&endpoint, &api.model);
    if respect_no_vision_cache
        && NO_VISION_ENDPOINTS
            .lock()
            .map(|s| s.contains(&cache_key))
            .unwrap_or(false)
    {
        return Err("当前模型不支持视觉输入".to_string());
    }

    let b64 = base64_encode(png_bytes);
    let data_url = format!("data:image/png;base64,{b64}");
    let auth = format!("Bearer {}", api.api_key.trim());
    let headers = [
        ("Content-Type", "application/json"),
        ("Authorization", auth.as_str()),
    ];

    let mut try_disable_reasoning = !NO_VISION_REASONING_ENDPOINTS
        .lock()
        .map(|s| s.contains(&cache_key))
        .unwrap_or(false);

    let (status, bytes) = loop {
        let payload = if try_disable_reasoning {
            json!({
                "model": api.model,
                "temperature": 0.0,
                "reasoning_effort": "none",
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image_url", "image_url": {"url": data_url}}
                    ]
                }]
            })
        } else {
            json!({
                "model": api.model,
                "temperature": 0.0,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image_url", "image_url": {"url": data_url}}
                    ]
                }]
            })
        };
        let body =
            serde_json::to_vec(&payload).map_err(|e| format!("序列化 Vision 请求失败: {e}"))?;
        let (status, bytes) =
            transport.request("POST", &endpoint, &headers, Some(&body), VISION_TIMEOUT_MS)?;
        if try_disable_reasoning && matches!(status, 400 | 422) && !transport.is_cancelled() {
            if let Ok(mut s) = NO_VISION_REASONING_ENDPOINTS.lock() {
                s.insert(cache_key.clone());
            }
            try_disable_reasoning = false;
            continue;
        }
        if !try_disable_reasoning && matches!(status, 400 | 422) && respect_no_vision_cache {
            if let Ok(mut s) = NO_VISION_ENDPOINTS.lock() {
                s.insert(cache_key.clone());
            }
        }
        break (status, bytes);
    };

    if !(200..300).contains(&status) {
        return Err(format!("OpenAI Vision OCR HTTP {status}"));
    }
    let json_resp: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析 Vision API 响应失败: {e}"))?;
    json_resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Vision API 响应缺少 content 字段".to_string())
}

// 5x7 像素数字点阵（0..=9），用于纯 Rust 绘制高对比度行号标签，零外部依赖。
const DIGIT_5X7: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111], // 2
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100], // 9
];

fn draw_digit_2x(img: &mut BgraImage, digit: usize, x0: u32, y0: u32, bgra: [u8; 4]) {
    let glyph = DIGIT_5X7[digit % 10];
    for (row, &bits) in glyph.iter().enumerate() {
        for col in 0..5u32 {
            if (bits >> (4 - col)) & 1 == 1 {
                for dy in 0..2u32 {
                    for dx in 0..2u32 {
                        let px = x0 + col * 2 + dx;
                        let py = y0 + (row as u32) * 2 + dy;
                        if px < img.width && py < img.height {
                            let off = ((py * img.width + px) as usize) * 4;
                            img.pixels[off..off + 4].copy_from_slice(&bgra);
                        }
                    }
                }
            }
        }
    }
}

/// 将 DBNet 检测到的待识别区域裁剪并纵向拼接成带清晰编号标签的紧凑拼图。
pub(crate) fn build_numbered_crop_strip(src: &BgraImage, rects: &[RectPx]) -> BgraImage {
    const LABEL_W: u32 = 44;
    const PAD_X: u32 = 6;
    const PAD_Y: u32 = 5;
    const SEP_H: u32 = 2;
    const MIN_ROW_H: u32 = 24;

    if rects.is_empty() || src.width == 0 || src.height == 0 {
        return BgraImage {
            width: 1,
            height: 1,
            pixels: vec![255, 255, 255, 255],
        };
    }

    let mut slices: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    let mut max_crop_w = 32u32;
    let mut total_h = 0u32;
    for &r in rects {
        let l = (r.left - 2).clamp(0, src.width as i32) as u32;
        let t = (r.top - 2).clamp(0, src.height as i32) as u32;
        let ri = (r.right + 2).clamp(0, src.width as i32) as u32;
        let b = (r.bottom + 2).clamp(0, src.height as i32) as u32;
        let cw = ri.saturating_sub(l).max(1);
        let ch = b.saturating_sub(t).max(1);
        max_crop_w = max_crop_w.max(cw);
        let row_h = ch.max(MIN_ROW_H) + PAD_Y * 2;
        total_h += row_h + SEP_H;
        slices.push((l, t, cw, ch));
    }

    let out_w = LABEL_W + PAD_X + max_crop_w + PAD_X;
    let out_h = total_h.max(1);
    let mut out = BgraImage {
        width: out_w,
        height: out_h,
        pixels: vec![255u8; (out_w as usize) * (out_h as usize) * 4],
    };

    let mut cur_y = 0u32;
    for (idx, (l, t, cw, ch)) in slices.into_iter().enumerate() {
        let row_h = ch.max(MIN_ROW_H) + PAD_Y * 2;

        // 左侧深蓝底编号区（BGRA: #1E3A8A）
        for y in cur_y..(cur_y + row_h).min(out_h) {
            for x in 0..LABEL_W.min(out_w) {
                let off = ((y * out_w + x) as usize) * 4;
                out.pixels[off..off + 4].copy_from_slice(&[138, 58, 30, 255]);
            }
        }
        // 绘制白色居中编号数字
        let num_y = cur_y + row_h.saturating_sub(14) / 2;
        if idx < 10 {
            draw_digit_2x(&mut out, idx, 17, num_y, [255, 255, 255, 255]);
        } else {
            draw_digit_2x(&mut out, idx / 10, 10, num_y, [255, 255, 255, 255]);
            draw_digit_2x(&mut out, idx % 10, 23, num_y, [255, 255, 255, 255]);
        }

        // 复制原图裁剪区域（垂直居中放置）
        let dst_x0 = LABEL_W + PAD_X;
        let dst_y0 = cur_y + row_h.saturating_sub(ch) / 2;
        for dy in 0..ch {
            let sy = (t + dy).min(src.height - 1);
            let dy_out = dst_y0 + dy;
            if dy_out >= out_h {
                break;
            }
            let src_off = ((sy * src.width + l) as usize) * 4;
            let dst_off = ((dy_out * out_w + dst_x0) as usize) * 4;
            let len = (cw as usize) * 4;
            if src_off + len <= src.pixels.len() && dst_off + len <= out.pixels.len() {
                out.pixels[dst_off..dst_off + len]
                    .copy_from_slice(&src.pixels[src_off..src_off + len]);
            }
        }

        // 行间淡灰分隔线
        for sy in (cur_y + row_h)..(cur_y + row_h + SEP_H).min(out_h) {
            for x in 0..out_w {
                let off = ((sy * out_w + x) as usize) * 4;
                out.pixels[off..off + 4].copy_from_slice(&[226, 218, 210, 255]);
            }
        }
        cur_y += row_h + SEP_H;
    }

    out
}

/// 解析多模态模型按行号转录的 JSON（容错允许噪点行返回空串或被跳过）。
pub(crate) fn parse_numbered_ocr_json(
    raw: &str,
    expected_count: usize,
) -> Result<Vec<String>, String> {
    let cleaned = strip_markdown_json_fence(raw);
    let val: Value =
        serde_json::from_str(cleaned).map_err(|e| format!("视觉补识 JSON 解析失败: {e}"))?;
    let arr = val
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())
        .ok_or_else(|| "视觉补识 JSON 缺少 items 数组".to_string())?;
    let mut out = vec![String::new(); expected_count];
    for item in arr {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&id| id < expected_count)
        else {
            continue;
        };
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            out[id] = text.trim().to_string();
        }
    }
    Ok(out)
}

/// 使用多模态视觉大模型对 DBNet 检测出的未识别/低置信度框进行按框精准转录（通吃全球全语种）。
pub fn recognize_boxes_with_vision<T: HttpTransport>(
    image: &BgraImage,
    rects: &[RectPx],
    api: &CustomApiConfig,
    transport: Arc<T>,
) -> Result<Vec<String>, String> {
    if rects.is_empty() {
        return Ok(Vec::new());
    }
    let mut all_texts = Vec::with_capacity(rects.len());
    for chunk in rects.chunks(MAX_STRIP_ROWS_PER_BATCH) {
        if transport.is_cancelled() {
            return Err("任务已取消".to_string());
        }
        let strip = build_numbered_crop_strip(image, chunk);
        let png = encode_png_wic(&strip)?;
        let prompt = format!(
            "Each row in this image has a blue numeric label on the left (0 to {}) followed by a cropped text line from a screenshot in any language (including Arabic, Korean, Russian, Thai, Hebrew, Hindi, Greek, CJK, Latin, etc.). Transcribe the exact text of every row in its original language without translating. Return ONLY valid JSON: {{\"items\":[{{\"id\":0,\"text\":\"...\"}}]}}. Return \"\" for any row with no readable text.",
            chunk.len().saturating_sub(1)
        );
        let content = send_openai_vision_chat(api, &prompt, &png, &transport, true)?;
        let texts = parse_numbered_ocr_json(&content, chunk.len())?;
        all_texts.extend(texts);
    }
    Ok(all_texts)
}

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
                let prompt = format!(
                    "Extract all visible text blocks from this image (source language hint: {source_lang}). \
                     Return ONLY valid JSON: {{\"detected_lang\":\"<iso>\",\"blocks\":[{{\"box\":[ymin,xmin,ymax,xmax],\"text\":\"...\"}}]}} \
                     where box coordinates are integers in 0..1000."
                );
                let content =
                    send_openai_vision_chat(&self.api, &prompt, &png, &self.transport, false)?;
                parse_vision_ocr_json(&content, image.width, image.height)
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

    #[test]
    fn numbered_strip_and_json_parser_handle_multilingual_rows() {
        let src = BgraImage {
            width: 120,
            height: 80,
            pixels: vec![240u8; 120 * 80 * 4],
        };
        let rects = [RectPx::new(10, 10, 100, 32), RectPx::new(10, 42, 90, 64)];
        let strip = build_numbered_crop_strip(&src, &rects);
        assert!(strip.width > 120);
        assert!(strip.height >= 60);

        let raw = "```json\n{\"items\":[{\"id\":1,\"text\":\"إعدادات الحساب\"},{\"id\":0,\"text\":\"\"}]}\n```";
        let out = parse_numbered_ocr_json(raw, 2).unwrap();
        assert_eq!(out, vec![String::new(), "إعدادات الحساب".to_string()]);
    }

    struct MockVisionTransport {
        status_with_reasoning: u16,
        status_without_reasoning: u16,
        calls: Mutex<usize>,
    }

    impl HttpTransport for MockVisionTransport {
        fn request(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_ms: u32,
        ) -> Result<(u16, Vec<u8>), String> {
            *self.calls.lock().unwrap() += 1;
            let parsed: Value = serde_json::from_slice(body.unwrap_or_default()).unwrap();
            let status = if parsed.get("reasoning_effort").is_some() {
                self.status_with_reasoning
            } else {
                self.status_without_reasoning
            };
            if status != 200 {
                return Ok((status, b"{}".to_vec()));
            }
            let ok = json!({
                "choices": [{
                    "message": {
                        "content": "{\"items\":[{\"id\":0,\"text\":\"الاسم الكامل\"}]}"
                    }
                }]
            });
            Ok((200, serde_json::to_vec(&ok).unwrap()))
        }
    }

    #[test]
    fn vision_fallback_retries_without_reasoning_and_caches_unsupported_endpoint() {
        let src = BgraImage {
            width: 80,
            height: 40,
            pixels: vec![255u8; 80 * 40 * 4],
        };
        let rects = [RectPx::new(5, 5, 70, 30)];

        // 1. 仅拒绝 reasoning_effort -> 去掉后成功
        let t1 = Arc::new(MockVisionTransport {
            status_with_reasoning: 400,
            status_without_reasoning: 200,
            calls: Mutex::new(0),
        });
        let api1 = CustomApiConfig {
            base_url: "http://127.0.0.1:3901/v1".into(),
            model: "vision-no-reasoning".into(),
            api_key: "sk-test".into(),
            encrypted_api_key: String::new(),
        };
        let out = recognize_boxes_with_vision(&src, &rects, &api1, Arc::clone(&t1)).unwrap();
        assert_eq!(out, vec!["الاسم الكامل".to_string()]);
        assert_eq!(*t1.calls.lock().unwrap(), 2);

        // 2. 文本专用模型不支持图片 -> 缓存后第二次直接跳过不发请求
        let t2 = Arc::new(MockVisionTransport {
            status_with_reasoning: 400,
            status_without_reasoning: 400,
            calls: Mutex::new(0),
        });
        let api2 = CustomApiConfig {
            base_url: "http://127.0.0.1:3902/v1".into(),
            model: "text-only-model".into(),
            api_key: "sk-test".into(),
            encrypted_api_key: String::new(),
        };
        assert!(recognize_boxes_with_vision(&src, &rects, &api2, Arc::clone(&t2)).is_err());
        let calls_after_first = *t2.calls.lock().unwrap();
        assert!(recognize_boxes_with_vision(&src, &rects, &api2, Arc::clone(&t2)).is_err());
        assert_eq!(*t2.calls.lock().unwrap(), calls_after_first);
    }
}
