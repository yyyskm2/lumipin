//! 高精度 OpenAI 兼容批量上下文翻译引擎（1 次 JSON 请求翻完一整张图）。

use crate::config::CustomApiConfig;
use crate::ocr::custom_vision::strip_markdown_json_fence;
use crate::translate::http::HttpTransport;
use crate::translate::TranslateBackend;
use serde_json::{json, Value};
use std::sync::Arc;

const OPENAI_TIMEOUT_MS: u32 = 20_000;

/// OpenAI 兼容批量翻译引擎（支持 DeepSeek / 豆包 / Gemini / GPT / 任意兼容端点）。
pub struct OpenAiCompatTranslateBackend<T: HttpTransport> {
    api: CustomApiConfig,
    transport: Arc<T>,
}

impl<T: HttpTransport> OpenAiCompatTranslateBackend<T> {
    pub fn new(api: CustomApiConfig, transport: Arc<T>) -> Self {
        Self { api, transport }
    }
}

/// 解析大模型返回的结构化批量 JSON（容错剥离 Markdown 代码块围栏并按 `id` 精准对齐）。
pub fn parse_openai_batch_json(raw: &str, expected_count: usize) -> Result<Vec<String>, String> {
    let cleaned = strip_markdown_json_fence(raw);
    let val: Value =
        serde_json::from_str(cleaned).map_err(|e| format!("模型译文 JSON 解析失败: {e}"))?;
    let arr = val
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())
        .ok_or_else(|| "模型译文 JSON 缺少 items 数组".to_string())?;

    let mut out = vec![None::<String>; expected_count];
    for (fallback_idx, item) in arr.iter().enumerate() {
        let id = item
            .get("id")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(fallback_idx);
        let text = item
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if id < expected_count {
            out[id] = Some(text);
        }
    }
    if out.iter().any(|x| x.is_none()) {
        return Err("模型返回的译文条目数不完整".to_string());
    }
    Ok(out.into_iter().map(|x| x.unwrap_or_default()).collect())
}

impl<T: HttpTransport> TranslateBackend for OpenAiCompatTranslateBackend<T> {
    fn name(&self) -> &'static str {
        "OpenAI-Compat"
    }

    fn translate_batch(
        &mut self,
        texts: &[String],
        source_lang: &str,
        target_lang: &str,
    ) -> Result<Vec<String>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let base_url = self.api.base_url.trim().trim_end_matches('/');
        if base_url.is_empty() || self.api.api_key.trim().is_empty() {
            return Err("未配置 OpenAI 兼容翻译 API 地址或 Key".to_string());
        }
        let endpoint = if base_url.ends_with("/chat/completions") {
            base_url.to_string()
        } else {
            format!("{base_url}/chat/completions")
        };

        let items_json: Vec<Value> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| json!({ "id": i, "text": t }))
            .collect();
        let sys_prompt = format!(
            "You are a professional UI/document screenshot translator. Translate every item from {source_lang} into {target_lang} naturally and concisely so translations fit nicely back on the original image. Return ONLY valid JSON in the exact shape: {{\"items\":[{{\"id\":0,\"text\":\"translated\"}}]}}."
        );
        let user_prompt = serde_json::to_string(&json!({ "items": items_json }))
            .map_err(|e| format!("构造翻译载荷失败: {e}"))?;

        let payload = json!({
            "model": self.api.model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": sys_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });
        let body = serde_json::to_vec(&payload).map_err(|e| format!("序列化请求失败: {e}"))?;
        let auth = format!("Bearer {}", self.api.api_key.trim());
        let headers = [
            ("Content-Type", "application/json"),
            ("Authorization", auth.as_str()),
        ];

        let (status, bytes) =
            self.transport
                .request("POST", &endpoint, &headers, Some(&body), OPENAI_TIMEOUT_MS)?;
        if !(200..300).contains(&status) {
            return Err(format!("OpenAI 兼容翻译接口返回 HTTP {status}"));
        }
        let resp: Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("响应 JSON 解析失败: {e}"))?;
        let content = resp
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| "响应缺少 choices[0].message.content".to_string())?;
        parse_openai_batch_json(content, texts.len())
    }
}

/// 测试自定义 OpenAI 兼容端点连通性（供设置中心“测试连接”按钮使用）。
pub fn test_openai_connection<T: HttpTransport>(
    api: &CustomApiConfig,
    transport: Arc<T>,
) -> Result<String, String> {
    let mut backend = OpenAiCompatTranslateBackend::new(api.clone(), transport);
    let sample = vec!["Hello".to_string()];
    let out = backend.translate_batch(&sample, "en", "zh-CN")?;
    Ok(format!("连接成功，示例译文：{}", out.first().map(String::as_str).unwrap_or("")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_openai_batch_json_orders_by_id_and_strips_markdown_fence() {
        let raw =
            "```json\n{\"items\":[{\"id\":1,\"text\":\"设置\"},{\"id\":0,\"text\":\"文件\"}]}\n```";
        let out = parse_openai_batch_json(raw, 2).unwrap();
        assert_eq!(out, vec!["文件".to_string(), "设置".to_string()]);
    }
}
