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

    if arr.len() != expected_count {
        return Err("译文条目数与请求不一致".into());
    }
    let mut out = vec![String::new(); expected_count];
    for item in arr {
        let slot = item
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| usize::try_from(id).ok())
            .and_then(|id| out.get_mut(id))
            .filter(|slot| slot.is_empty())
            .ok_or("译文编号缺失、重复或越界")?;
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("模型漏译或返回空白译文")?;
        slot.push_str(text);
    }
    Ok(out)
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

        let (status, bytes) = self.transport.request(
            "POST",
            &endpoint,
            &headers,
            Some(&body),
            OPENAI_TIMEOUT_MS + (texts.len().saturating_sub(1).min(20) as u32) * 2000,
        )?;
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
    Ok(format!(
        "连接成功，示例译文：{}",
        out.first().map(String::as_str).unwrap_or("")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_missing_or_duplicate_translation() {
        for sample in [
            r#"[{"id":0}]"#,
            r#"[{"id":1,"text":"x"}]"#,
            r#"[{"id":0,"text":" "}]"#,
        ] {
            assert!(parse_openai_batch_json(sample, 1).is_err());
        }
        assert!(
            parse_openai_batch_json(r#"[{"id":0,"text":"a"},{"id":0,"text":"b"}]"#, 2).is_err()
        );
    }

    #[test]
    fn test_parse_openai_batch_json_orders_by_id_and_strips_markdown_fence() {
        let raw =
            "```json\n{\"items\":[{\"id\":1,\"text\":\"设置\"},{\"id\":0,\"text\":\"文件\"}]}\n```";
        let out = parse_openai_batch_json(raw, 2).unwrap();
        assert_eq!(out, vec!["文件".to_string(), "设置".to_string()]);
    }
}
