//! 双轨可插拔翻译引擎抽象、语种定义、合批调度、单调请求号防乱序与原位覆盖排版。

pub mod free_multi;
pub mod http;
pub mod openai_compat;
pub mod overlay_layout;

use crate::config::{AppConfig, TranslateEngineKind};
use crate::translate::free_multi::FreeMultiTranslateBackend;
use crate::translate::http::HttpTransport;
use crate::translate::openai_compat::OpenAiCompatTranslateBackend;
#[cfg(test)]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 一次翻译独立选择来源，配置和密钥均留在原处。
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionSource(pub Option<TranslateEngineKind>);

impl SessionSource {
    /// 仅当当前默认选了 OpenAI 或已填好模型与地址时，才允许一键切换 AI ↔ 免费。
    pub fn can_toggle(cfg: &AppConfig) -> bool {
        cfg.translate_engine == TranslateEngineKind::OpenAiCompat
            || (!cfg.translate_api.base_url.trim().is_empty()
                && !cfg.translate_api.model.trim().is_empty())
    }
    pub fn engine(self, cfg: &AppConfig) -> TranslateEngineKind {
        self.0.unwrap_or(cfg.translate_engine)
    }
    pub fn toggle(&mut self, cfg: &AppConfig) {
        self.0 = Some(match self.engine(cfg) {
            TranslateEngineKind::OpenAiCompat => TranslateEngineKind::FreeMulti,
            TranslateEngineKind::FreeMulti => TranslateEngineKind::OpenAiCompat,
        });
    }
    pub fn label(self, cfg: &AppConfig) -> &'static str {
        if !Self::can_toggle(cfg) {
            return "";
        }
        match self.engine(cfg) {
            TranslateEngineKind::OpenAiCompat => "AI → 免费",
            TranslateEngineKind::FreeMulti => "免费 → AI",
        }
    }
    pub fn request(self, cfg: &AppConfig) -> AppConfig {
        let mut local = cfg.clone();
        local.translate_engine = self.engine(cfg);
        if self.0.is_some() {
            local.translate_fallback_to_free = false;
        }
        local
    }
}

#[test]
fn can_toggle_requires_configured_ai_or_ai_default() {
    let mut cfg = AppConfig {
        translate_engine: TranslateEngineKind::FreeMulti,
        ..Default::default()
    };
    cfg.translate_api.base_url.clear();
    cfg.translate_api.model.clear();
    assert!(!SessionSource::can_toggle(&cfg));
    assert_eq!(SessionSource::default().label(&cfg), "");

    cfg.translate_api.base_url = "https://api.openai.com/v1".into();
    cfg.translate_api.model = "gpt-4o-mini".into();
    assert!(SessionSource::can_toggle(&cfg));
    assert_eq!(SessionSource::default().label(&cfg), "免费 → AI");

    cfg.translate_engine = TranslateEngineKind::OpenAiCompat;
    assert!(SessionSource::can_toggle(&cfg));
    assert_eq!(SessionSource::default().label(&cfg), "AI → 免费");
}

#[test]
fn manual_switch_is_private_to_one_session() {
    let cfg = AppConfig {
        translate_engine: TranslateEngineKind::OpenAiCompat,
        translate_fallback_to_free: true,
        ..Default::default()
    };
    let mut source = SessionSource::default();
    source.toggle(&cfg);
    assert_eq!(
        source.request(&cfg).translate_engine,
        TranslateEngineKind::FreeMulti
    );
    assert_eq!(
        SessionSource::default().engine(&cfg),
        TranslateEngineKind::OpenAiCompat
    );
    source.toggle(&cfg);
    assert!(!source.request(&cfg).translate_fallback_to_free);
    assert!(cfg.translate_fallback_to_free);
}

/// 内置常用语言条目 `(code, display_label)`。
pub const SOURCE_LANGUAGES: &[(&str, &str)] = &[
    ("auto", "自动识别"),
    ("en", "英语"),
    ("zh-CN", "中文"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("ru", "俄语"),
    ("es", "西班牙语"),
];

/// 内置目标翻译语言条目（默认简体中文 `zh-CN`）。
pub const TARGET_LANGUAGES: &[(&str, &str)] = &[
    ("zh-CN", "简体中文"),
    ("zh-TW", "繁体中文"),
    ("en", "英语"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("fr", "法语"),
    ("de", "德语"),
    ("ru", "俄语"),
];

/// 查找语言显示标签。
pub fn lang_display_label(code: &str) -> &'static str {
    SOURCE_LANGUAGES
        .iter()
        .chain(TARGET_LANGUAGES.iter())
        .find(|(c, _)| c.eq_ignore_ascii_case(code))
        .map(|(_, l)| *l)
        .unwrap_or("简体中文")
}

/// 批量翻译结果载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTranslateOutput {
    pub request_id: u64,
    pub translations: Vec<String>,
    pub provider: String,
    pub used_fallback: bool,
}

/// 翻译引擎统一抽象。
pub trait TranslateBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn translate_batch(
        &mut self,
        texts: &[String],
        source_lang: &str,
        target_lang: &str,
    ) -> Result<Vec<String>, String>;
}

/// 带单调 `request_id` 防并发乱序与双轨回退的翻译调度器。
pub struct TranslateDispatcher<T: HttpTransport> {
    latest_request_id: Arc<AtomicU64>,
    free: FreeMultiTranslateBackend<T>,
    transport: Arc<T>,
}

fn is_numeric_cell(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_digit() || c.is_whitespace() || "$€£¥￥%.,+-/:()".contains(c))
}

#[test]
fn amount_is_not_a_shell_prompt() {
    let blocks = ["Total", "$ 240.00", "2026-12-25", "12 items", "-5%"]
        .into_iter()
        .enumerate()
        .map(|(id, s)| crate::ocr::OcrBlock {
            id,
            text: s.into(),
            rect_px: crate::coords::RectPx::new(id as i32 * 80, 0, id as i32 * 80 + 75, 24),
            line_indices: vec![id],
        })
        .collect::<Vec<_>>();
    assert_eq!(command_blocks(&blocks), [false, true, true, false, true]);
}

fn command_blocks(blocks: &[crate::ocr::OcrBlock]) -> Vec<bool> {
    let mut keep = vec![false; blocks.len()];
    let mut order: Vec<_> = (0..blocks.len()).collect();
    order.sort_by_key(|&i| blocks[i].rect_px.left);
    for &i in &order {
        let b = &blocks[i];
        let text = b.text.trim();
        // “$ 240.00” 是金额，不能按命令提示符跳过整行。
        if is_numeric_cell(text) {
            keep[i] = true;
            continue;
        }
        if b.line_indices.len() > 1
            || !(text.starts_with("$ ")
                || text.split_whitespace().any(|w| {
                    w.strip_prefix("--")
                        .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_alphabetic()))
                })
                || text.starts_with('-')
                    && text.contains(' ')
                    && text.len() > 2
                    && text.as_bytes()[1].is_ascii_alphabetic())
        {
            continue;
        }
        let mut row = b.rect_px;
        let h = row.height().max(1);
        for &j in order.iter().rev().chain(order.iter()) {
            let other = &blocks[j];
            let r = other.rect_px;
            if other.line_indices.len() <= 1
                && (r.top - row.top).abs() <= h / 3
                && (r.bottom - row.bottom).abs() <= h / 3
                && r.left <= row.right + 2 * h
                && r.right >= row.left - 2 * h
            {
                keep[j] = true;
                row.left = row.left.min(r.left);
                row.right = row.right.max(r.right);
            }
        }
    }
    keep
}

impl<T: HttpTransport> TranslateDispatcher<T> {
    pub fn new(transport: Arc<T>) -> Self {
        Self {
            latest_request_id: Arc::new(AtomicU64::new(0)),
            free: FreeMultiTranslateBackend::new(Arc::clone(&transport)),
            transport,
        }
    }

    /// 生产环境构造：跨截屏/贴图后台线程共享 64 项会话 LRU 与 Bing 鉴权缓存。
    pub fn new_shared(transport: Arc<T>) -> Self {
        Self {
            latest_request_id: Arc::new(AtomicU64::new(0)),
            free: FreeMultiTranslateBackend::new_shared(Arc::clone(&transport)),
            transport,
        }
    }

    /// 申请一个新的单调递增请求号（用于在并发切换目标语言时丢弃过时响应）。
    pub fn next_request_id(&self) -> u64 {
        self.latest_request_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 判断某个响应的 `request_id` 是否仍为最新有效请求。
    pub fn is_latest(&self, request_id: u64) -> bool {
        self.latest_request_id.load(Ordering::SeqCst) == request_id
    }

    /// 保留命令行的原始像素。WinRT 会把同一行参数拆成多个框，按同行相邻关系一起保护。
    pub fn translate_ocr(
        &mut self,
        request_id: u64,
        blocks: &[crate::ocr::OcrBlock],
        source: &str,
        target: &str,
        cfg: &AppConfig,
    ) -> Result<BatchTranslateOutput, String> {
        let protected = command_blocks(blocks);
        let texts: Vec<_> = blocks
            .iter()
            .zip(&protected)
            .filter(|(_, keep)| !**keep)
            .map(|(b, _)| b.text.clone())
            .collect();
        let mut out = self.translate_blocks(request_id, &texts, source, target, cfg)?;
        if out.translations.len() != texts.len() {
            return Err("译文段落数与原文不一致，请重试".into());
        }
        let mut translated = out.translations.into_iter();
        out.translations = blocks
            .iter()
            .zip(protected)
            .map(|(b, keep)| {
                if keep {
                    b.text.clone()
                } else {
                    translated.next().unwrap_or_default()
                }
            })
            .collect();
        if texts.is_empty() {
            out.provider = "已保留命令行".into();
        }
        Ok(out)
    }

    /// 按当前配置执行整图批量翻译（高精度优先，失败或未配置时按开关自动回退免费多源）。
    pub fn translate_blocks(
        &mut self,
        request_id: u64,
        texts: &[String],
        source_lang: &str,
        target_lang: &str,
        config: &AppConfig,
    ) -> Result<BatchTranslateOutput, String> {
        if texts.is_empty() {
            return Ok(BatchTranslateOutput {
                request_id,
                translations: Vec::new(),
                provider: "None".to_string(),
                used_fallback: false,
            });
        }

        let model = config.translate_engine == TranslateEngineKind::OpenAiCompat;
        if self.transport.is_cancelled() {
            return Err("任务已取消".into());
        }
        if model {
            let mut ai = OpenAiCompatTranslateBackend::new(
                config.translate_api.clone(),
                Arc::clone(&self.transport),
            );
            let result = ai.translate_batch(texts, source_lang, target_lang);
            if self.transport.is_cancelled() {
                return Err("任务已取消".into());
            }
            match result {
                Ok(translations) => {
                    return Ok(BatchTranslateOutput {
                        request_id,
                        translations,
                        provider: config.translate_api.model.clone(),
                        used_fallback: false,
                    });
                }
                Err(error) if !config.translate_fallback_to_free => return Err(error),
                Err(_) => {}
            }
        }

        let translations = self.free.translate_batch(texts, source_lang, target_lang)?;
        let provider = if model {
            "免费源 · 本次自动回退".to_owned()
        } else {
            self.free.name().to_string()
        };
        Ok(BatchTranslateOutput {
            request_id,
            translations,
            provider,
            used_fallback: model,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_split_command_without_swallowing_other_columns() {
        let blocks = [
            ("rust-anything selftest", 89, 292),
            ("-lang s", 314, 386),
            ("-on ly hard-coded-table", 407, 610),
            ("一 only good 一 port", 631, 769),
            ("Translate this", 900, 1020),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (s, x, right))| crate::ocr::OcrBlock {
            id,
            text: s.into(),
            rect_px: crate::coords::RectPx::new(x, 414, right, 429),
            line_indices: vec![id],
        })
        .collect::<Vec<_>>();
        assert_eq!(command_blocks(&blocks), [true, true, true, true, false]);
        let mut disp = TranslateDispatcher::new(Arc::new(MockFallbackTransport));
        let out = disp
            .translate_ocr(1, &blocks[..4], "auto", "zh-CN", &AppConfig::default())
            .unwrap();
        assert_eq!(out.translations[0], blocks[0].text);
        assert_eq!(out.translations.len(), 4);
    }

    struct MockFallbackTransport;

    #[derive(Default)]
    struct ModelSequence {
        calls: AtomicU8,
        cancelled: std::sync::atomic::AtomicBool,
    }

    impl HttpTransport for ModelSequence {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Acquire)
        }

        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            timeout: u32,
        ) -> Result<(u16, Vec<u8>), String> {
            if !url.ends_with("/chat/completions") {
                assert!(!headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
                return MockFallbackTransport.request(method, url, headers, body, timeout);
            }
            match self.calls.fetch_add(1, Ordering::AcqRel) {
                0 => Ok((429, Vec::new())),
                1 => Ok((
                    200,
                    serde_json::to_vec(&serde_json::json!({
                        "choices": [{"message": {"content": r#"[{"id":0,"text":"模型译文"}]"#}}]
                    }))
                    .unwrap(),
                )),
                2 => Ok((200, b"{}".to_vec())),
                3 => Err("超时".into()),
                _ => Ok((503, Vec::new())),
            }
        }
    }

    #[test]
    fn fallback_does_not_change_the_next_request() {
        let transport = Arc::new(ModelSequence::default());
        let mut cfg = AppConfig {
            translate_engine: TranslateEngineKind::OpenAiCompat,
            ..Default::default()
        };
        cfg.translate_api.api_key = "test".into();
        let run = |c: &AppConfig| {
            TranslateDispatcher::new_shared(transport.clone()).translate_blocks(
                1,
                &["Fallback sequence".into()],
                "en",
                "zh-CN",
                c,
            )
        };
        assert!(run(&cfg).unwrap().used_fallback);
        let mut current = SessionSource::default();
        current.toggle(&cfg);
        assert!(!run(&current.request(&cfg)).unwrap().used_fallback);
        assert_eq!(transport.calls.load(Ordering::Acquire), 1);
        current.toggle(&cfg);
        assert_eq!(
            run(&current.request(&cfg)).unwrap().translations,
            ["模型译文"]
        );
        for _ in 0..5 {
            assert!(run(&cfg).unwrap().used_fallback);
        }
        assert_eq!(transport.calls.load(Ordering::Acquire), 7);
        assert!(run(&current.request(&cfg)).is_err());
        assert_eq!(cfg.translate_engine, TranslateEngineKind::OpenAiCompat);
        transport.cancelled.store(true, Ordering::Release);
        assert!(run(&cfg).is_err());
        assert_eq!(transport.calls.load(Ordering::Acquire), 8);
    }

    #[test]
    fn disabled_fallback_never_sends_missing_key_to_free_provider() {
        let cfg = AppConfig {
            translate_engine: TranslateEngineKind::OpenAiCompat,
            translate_fallback_to_free: false,
            ..Default::default()
        };
        let mut dispatcher = TranslateDispatcher::new(Arc::new(MockFallbackTransport));
        let err = dispatcher
            .translate_blocks(1, &["示例".into()], "auto", "en", &cfg)
            .unwrap_err();
        assert!(err.contains("Key"));
    }

    impl HttpTransport for MockFallbackTransport {
        fn request(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
            _timeout_ms: u32,
        ) -> Result<(u16, Vec<u8>), String> {
            if url.contains("chat/completions") {
                return Ok((500, b"upstream error".to_vec()));
            }
            if url.contains("translate.googleapis.com") {
                return Ok((
                    200,
                    r#"[[["回退译文","orig",null,null,0]]]"#.as_bytes().to_vec(),
                ));
            }
            Err("bing mock down".to_string())
        }
    }

    #[test]
    fn test_dispatcher_monotonic_request_id_and_openai_fallback_to_free() {
        let mut disp = TranslateDispatcher::new(Arc::new(MockFallbackTransport));
        let r1 = disp.next_request_id();
        let r2 = disp.next_request_id();
        assert!(!disp.is_latest(r1), "旧请求号必须被识别为过时");
        assert!(disp.is_latest(r2));

        let mut cfg = AppConfig {
            translate_engine: TranslateEngineKind::OpenAiCompat,
            ..Default::default()
        };
        cfg.translate_api.api_key = "sk-test".to_string();
        cfg.translate_fallback_to_free = true;

        let out = disp
            .translate_blocks(r2, &["Hello".to_string()], "auto", "zh-CN", &cfg)
            .unwrap();
        assert!(out.used_fallback);
        assert_eq!(out.translations, vec!["回退译文".to_string()]);
    }
}
