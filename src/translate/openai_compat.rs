//! 高精度 OpenAI 兼容批量上下文翻译引擎（1 次 JSON 请求翻完一整张图）。

use crate::config::CustomApiConfig;
use crate::ocr::custom_vision::strip_markdown_json_fence;
use crate::translate::http::HttpTransport;
use crate::translate::TranslateBackend;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};

const OPENAI_TIMEOUT_MS: u32 = 20_000;

/// 记录运行期内拒绝 `reasoning_effort` 字段的 `(endpoint, model)`，避免重复 400/422 试探。
static NO_REASONING_EFFORT_ENDPOINTS: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn endpoint_rejects_reasoning_effort(endpoint: &str, model: &str) -> bool {
    NO_REASONING_EFFORT_ENDPOINTS
        .lock()
        .map(|s| s.contains(&(endpoint.to_string(), model.to_string())))
        .unwrap_or(false)
}

fn mark_endpoint_rejects_reasoning_effort(endpoint: &str, model: &str) {
    if let Ok(mut s) = NO_REASONING_EFFORT_ENDPOINTS.lock() {
        s.insert((endpoint.to_string(), model.to_string()));
    }
}

fn build_system_prompt(source_lang: &str, target_lang: &str) -> String {
    format!(
        "You are a professional UI/document screenshot translator. Translate every item from {source_lang} into {target_lang} naturally and concisely so translations fit nicely back on the original image. If an item contains multiple languages (e.g., separated by ·, /, |, or spaces), translate every non-{target_lang} segment in order while preserving separators and punctuation; keep brand names, code identifiers, and numbers intact. Return ONLY valid JSON in the exact shape: {{\"items\":[{{\"id\":0,\"text\":\"translated\"}}]}}."
    )
}

fn build_translate_payload(
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
    disable_reasoning: bool,
) -> Value {
    if disable_reasoning {
        json!({
            "model": model,
            "temperature": 0.1,
            "reasoning_effort": "none",
            "messages": [
                { "role": "system", "content": sys_prompt },
                { "role": "user", "content": user_prompt }
            ]
        })
    } else {
        json!({
            "model": model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": sys_prompt },
                { "role": "user", "content": user_prompt }
            ]
        })
    }
}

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
        let sys_prompt = build_system_prompt(source_lang, target_lang);
        let user_prompt = serde_json::to_string(&json!({ "items": items_json }))
            .map_err(|e| format!("构造翻译载荷失败: {e}"))?;

        let auth = format!("Bearer {}", self.api.api_key.trim());
        let headers = [
            ("Content-Type", "application/json"),
            ("Authorization", auth.as_str()),
        ];
        let timeout_ms =
            OPENAI_TIMEOUT_MS + (texts.len().saturating_sub(1).min(20) as u32) * 2000;

        let mut try_disable_reasoning =
            !endpoint_rejects_reasoning_effort(&endpoint, &self.api.model);
        let (status, bytes) = loop {
            let payload = build_translate_payload(
                &self.api.model,
                &sys_prompt,
                &user_prompt,
                try_disable_reasoning,
            );
            let body =
                serde_json::to_vec(&payload).map_err(|e| format!("序列化请求失败: {e}"))?;
            let (status, bytes) =
                self.transport
                    .request("POST", &endpoint, &headers, Some(&body), timeout_ms)?;
            // 少数旧 OpenAI 兼容服务端不认识 reasoning_effort，收到 400/422 时记住并立即去字段重试一次。
            if try_disable_reasoning
                && matches!(status, 400 | 422)
                && !self.transport.is_cancelled()
            {
                mark_endpoint_rejects_reasoning_effort(&endpoint, &self.api.model);
                try_disable_reasoning = false;
                continue;
            }
            break (status, bytes);
        };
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

    struct MockTransport {
        reject_reasoning_status: Option<u16>,
        bodies: Mutex<Vec<Value>>,
    }

    impl HttpTransport for MockTransport {
        fn request(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_ms: u32,
        ) -> Result<(u16, Vec<u8>), String> {
            let parsed: Value = serde_json::from_slice(body.unwrap_or_default()).unwrap();
            let has_reasoning = parsed.get("reasoning_effort").is_some();
            self.bodies.lock().unwrap().push(parsed);
            if has_reasoning {
                if let Some(code) = self.reject_reasoning_status {
                    return Ok((code, b"{\"error\":\"unknown field reasoning_effort\"}".to_vec()));
                }
            }
            let ok = json!({
                "choices": [{
                    "message": {
                        "content": "{\"items\":[{\"id\":0,\"text\":\"设置\"}]}"
                    }
                }]
            });
            Ok((200, serde_json::to_vec(&ok).unwrap()))
        }
    }

    #[test]
    fn system_prompt_instructs_full_multilingual_translation() {
        let prompt = build_system_prompt("auto", "zh-CN");
        assert!(prompt.contains("multiple languages"));
        assert!(prompt.contains("non-zh-CN"));
        assert!(prompt.contains("preserving separators"));
    }

    #[test]
    fn default_request_disables_reasoning_effort() {
        let transport = Arc::new(MockTransport {
            reject_reasoning_status: None,
            bodies: Mutex::new(Vec::new()),
        });
        let api = CustomApiConfig {
            base_url: "http://127.0.0.1:3065/v1".into(),
            model: "test-reasoning-ok".into(),
            api_key: "sk-test".into(),
            encrypted_api_key: String::new(),
        };
        let mut backend = OpenAiCompatTranslateBackend::new(api, Arc::clone(&transport));
        let out = backend
            .translate_batch(&["Settings".into()], "en", "zh-CN")
            .unwrap();
        assert_eq!(out, vec!["设置"]);
        let bodies = transport.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["reasoning_effort"], "none");
    }

    #[test]
    fn rejects_reasoning_effort_falls_back_and_remembers_endpoint() {
        let transport = Arc::new(MockTransport {
            reject_reasoning_status: Some(400),
            bodies: Mutex::new(Vec::new()),
        });
        let api = CustomApiConfig {
            base_url: "http://127.0.0.1:3066/v1".into(),
            model: "test-legacy-model".into(),
            api_key: "sk-test".into(),
            encrypted_api_key: String::new(),
        };
        let mut backend = OpenAiCompatTranslateBackend::new(api, Arc::clone(&transport));

        // 第一次：带 reasoning_effort 收到 400 -> 自动去掉后重试成功
        let out1 = backend
            .translate_batch(&["Settings".into()], "en", "zh-CN")
            .unwrap();
        assert_eq!(out1, vec!["设置"]);

        // 第二次：记住该 (endpoint, model) 不支持，直接发无 reasoning_effort 请求，仅 1 次请求
        let out2 = backend
            .translate_batch(&["Settings".into()], "en", "zh-CN")
            .unwrap();
        assert_eq!(out2, vec!["设置"]);

        let bodies = transport.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[0]["reasoning_effort"], "none");
        assert!(bodies[1].get("reasoning_effort").is_none());
        assert!(bodies[2].get("reasoning_effort").is_none());
    }

    #[test]
    fn auth_error_does_not_retry_without_reasoning_effort() {
        let transport = Arc::new(MockTransport {
            reject_reasoning_status: Some(401),
            bodies: Mutex::new(Vec::new()),
        });
        let api = CustomApiConfig {
            base_url: "http://127.0.0.1:3067/v1".into(),
            model: "test-auth-fail".into(),
            api_key: "sk-bad".into(),
            encrypted_api_key: String::new(),
        };
        let mut backend = OpenAiCompatTranslateBackend::new(api, Arc::clone(&transport));
        let err = backend
            .translate_batch(&["Settings".into()], "en", "zh-CN")
            .unwrap_err();
        assert!(err.contains("401"));
        assert_eq!(transport.bodies.lock().unwrap().len(), 1);
    }
}
