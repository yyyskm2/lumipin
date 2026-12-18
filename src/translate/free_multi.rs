//! 免配置免费多源合批翻译引擎（Bing 主源 -> Google / 有道降级 + 64 项 LRU + 分隔符遭破坏自动逐块降级）。

use crate::translate::http::{url_encode, HttpTransport};
use crate::translate::TranslateBackend;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const LRU_CAPACITY: usize = 64;
const SINGLE_PROVIDER_TIMEOUT_MS: u32 = 4_500;
const MAX_BATCH_CHARS: usize = 2_400;

#[derive(Debug, Clone)]
struct BingAuth {
    ig: String,
    key: String,
    token: String,
    fetched_at: Instant,
}

#[derive(Default)]
struct SharedFreeCache {
    lru: VecDeque<((String, String, String), String)>,
    bing_auth: Option<BingAuth>,
}

fn global_free_cache() -> &'static Mutex<SharedFreeCache> {
    static CACHE: OnceLock<Mutex<SharedFreeCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(SharedFreeCache {
            lru: VecDeque::with_capacity(LRU_CAPACITY),
            bing_auth: None,
        })
    })
}

/// 免费多源合批翻译实现（支持共享进程级 LRU/BingAuth 或测试独立隔离缓存）。
pub struct FreeMultiTranslateBackend<T: HttpTransport> {
    transport: Arc<T>,
    use_shared_cache: bool,
    local_cache: SharedFreeCache,
}

impl<T: HttpTransport> FreeMultiTranslateBackend<T> {
    pub fn new(transport: Arc<T>) -> Self {
        Self {
            transport,
            use_shared_cache: false,
            local_cache: SharedFreeCache {
                lru: VecDeque::with_capacity(LRU_CAPACITY),
                bing_auth: None,
            },
        }
    }

    /// 生产环境构造：跨截屏/贴图后台线程共享 64 项会话 LRU 与 20 分钟 Bing 鉴权令牌。
    pub fn new_shared(transport: Arc<T>) -> Self {
        Self {
            transport,
            use_shared_cache: true,
            local_cache: SharedFreeCache::default(),
        }
    }

    fn cache_get(&mut self, key: &(String, String, String)) -> Option<String> {
        if self.use_shared_cache {
            let mut g = global_free_cache().lock().ok()?;
            if let Some(pos) = g.lru.iter().position(|(k, _)| k == key) {
                let entry = g.lru.remove(pos)?;
                let val = entry.1.clone();
                g.lru.push_back(entry);
                return Some(val);
            }
            None
        } else {
            if let Some(pos) = self.local_cache.lru.iter().position(|(k, _)| k == key) {
                let entry = self.local_cache.lru.remove(pos)?;
                let val = entry.1.clone();
                self.local_cache.lru.push_back(entry);
                return Some(val);
            }
            None
        }
    }

    fn cache_put(&mut self, key: (String, String, String), val: String) {
        let put = |lru: &mut VecDeque<((String, String, String), String)>| {
            if let Some(pos) = lru.iter().position(|(k, _)| k == &key) {
                lru.remove(pos);
            } else if lru.len() >= LRU_CAPACITY {
                lru.pop_front();
            }
            lru.push_back((key, val));
        };
        if self.use_shared_cache {
            if let Ok(mut g) = global_free_cache().lock() {
                put(&mut g.lru);
            }
        } else {
            put(&mut self.local_cache.lru);
        }
    }

    fn get_cached_bing_auth(&self) -> Option<BingAuth> {
        if self.use_shared_cache {
            global_free_cache()
                .lock()
                .ok()
                .and_then(|g| g.bing_auth.clone())
        } else {
            self.local_cache.bing_auth.clone()
        }
    }

    fn set_cached_bing_auth(&mut self, auth: Option<BingAuth>) {
        if self.use_shared_cache {
            if let Ok(mut g) = global_free_cache().lock() {
                g.bing_auth = auth;
            }
        } else {
            self.local_cache.bing_auth = auth;
        }
    }

    /// 执行单次多源降级请求（不写入 LRU，供合批请求调用避免拼接串污染单块缓存）。
    fn translate_raw_uncached(
        &mut self,
        text: &str,
        src: &str,
        dst: &str,
    ) -> Result<String, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        let primary_err = match self.translate_bing(trimmed, src, dst) {
            Ok(res) => return Ok(res),
            Err(e) => e,
        };
        if let Ok(res) = self.translate_google(trimmed, src, dst) {
            return Ok(res);
        }
        if let Ok(res) = self.translate_youdao_mobile(trimmed, src, dst) {
            return Ok(res);
        }
        Err(format!("免费多源翻译均不可用 ({primary_err})"))
    }

    fn translate_single(&mut self, text: &str, src: &str, dst: &str) -> Result<String, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        let key = (trimmed.to_string(), src.to_string(), dst.to_string());
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        let res = self.translate_raw_uncached(trimmed, src, dst)?;
        self.cache_put(key, res.clone());
        Ok(res)
    }

    fn get_bing_auth(&mut self, force_refresh: bool) -> Result<BingAuth, String> {
        if !force_refresh {
            if let Some(auth) = self.get_cached_bing_auth() {
                if auth.fetched_at.elapsed() < Duration::from_secs(1200) {
                    return Ok(auth);
                }
            }
        }
        let (status, bytes) = self.transport.request(
            "GET",
            "https://cn.bing.com/translator",
            &[],
            None,
            SINGLE_PROVIDER_TIMEOUT_MS,
        )?;
        if status != 200 {
            return Err(format!("Bing 页面鉴权 HTTP {status}"));
        }
        let html = String::from_utf8_lossy(&bytes);
        let auth = parse_bing_auth_from_html(&html)
            .ok_or_else(|| "Bing 页面解析 IG/Token 失败".to_string())?;
        self.set_cached_bing_auth(Some(auth.clone()));
        Ok(auth)
    }

    fn translate_bing(&mut self, text: &str, src: &str, dst: &str) -> Result<String, String> {
        let from = map_lang_bing(src, true);
        let to = map_lang_bing(dst, false);

        for attempt in 0..2 {
            let auth = self.get_bing_auth(attempt > 0)?;
            let url = format!(
                "https://cn.bing.com/ttranslatev3?isVertical=1&&IG={}&IID=translator.5028.1",
                url_encode(&auth.ig)
            );
            let form = format!(
                "fromLang={}&text={}&to={}&token={}&key={}",
                from,
                url_encode(text),
                to,
                url_encode(&auth.token),
                url_encode(&auth.key)
            );
            let headers = [("Content-Type", "application/x-www-form-urlencoded")];
            let (status, bytes) = self.transport.request(
                "POST",
                &url,
                &headers,
                Some(form.as_bytes()),
                SINGLE_PROVIDER_TIMEOUT_MS,
            )?;
            if status != 200 {
                if attempt == 0 {
                    self.set_cached_bing_auth(None);
                    continue;
                }
                return Err(format!("Bing HTTP {status}"));
            }
            let json: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) if attempt == 0 => {
                    self.set_cached_bing_auth(None);
                    continue;
                }
                Err(_) => return Err("Bing JSON 解析失败".to_string()),
            };
            if let Some(translated) = json
                .get(0)
                .and_then(|o| o.get("translations"))
                .and_then(|a| a.get(0))
                .and_then(|o| o.get("text"))
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Ok(translated.to_string());
            }
            if attempt == 0 {
                self.set_cached_bing_auth(None);
                continue;
            }
            return Err("Bing 响应缺少译文".to_string());
        }
        Err("Bing 翻译鉴权重试失败".to_string())
    }

    fn translate_google(&self, text: &str, src: &str, dst: &str) -> Result<String, String> {
        let sl = map_lang_google(src, true);
        let tl = map_lang_google(dst, false);
        let url = format!(
            "https://translate.googleapis.com/translate_a/single?client=gtx&sl={sl}&tl={tl}&dt=t&q={}",
            url_encode(text)
        );
        let (status, bytes) =
            self.transport
                .request("GET", &url, &[], None, SINGLE_PROVIDER_TIMEOUT_MS)?;
        if status != 200 {
            return Err(format!("Google HTTP {status}"));
        }
        let json: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Google JSON 解析失败".to_string())?;
        let segments = json
            .get(0)
            .and_then(|v| v.as_array())
            .ok_or_else(|| "Google 响应结构异常".to_string())?;
        let mut combined = String::new();
        for seg in segments {
            if let Some(piece) = seg.get(0).and_then(|v| v.as_str()) {
                combined.push_str(piece);
            }
        }
        let result = combined.trim().to_string();
        if result.is_empty() {
            return Err("Google 响应为空".to_string());
        }
        Ok(result)
    }

    fn translate_youdao_mobile(&self, text: &str, src: &str, dst: &str) -> Result<String, String> {
        // 有道移动网页仅稳定支持中英/自动转中，其他目标语种跳过。
        let typ = if dst.eq_ignore_ascii_case("en") && src.to_ascii_lowercase().starts_with("zh") {
            "ZH_CN2EN"
        } else if dst.to_ascii_lowercase().starts_with("zh") {
            "AUTO"
        } else {
            return Err("有道移动源仅支持中英方向".to_string());
        };
        let form = format!("inputtext={}&type={}", url_encode(text), typ);
        let headers = [("Content-Type", "application/x-www-form-urlencoded")];
        let (status, bytes) = self.transport.request(
            "POST",
            "https://m.youdao.com/translate",
            &headers,
            Some(form.as_bytes()),
            SINGLE_PROVIDER_TIMEOUT_MS,
        )?;
        if status != 200 {
            return Err(format!("Youdao HTTP {status}"));
        }
        let html = String::from_utf8_lossy(&bytes);
        parse_youdao_mobile_html(&html).ok_or_else(|| "Youdao 未提取到译文".to_string())
    }
}

/// 将多条文本用防翻译改写锚点拼接为单次合批文本。
pub fn pack_batch_payload(texts: &[String]) -> String {
    let mut out = String::new();
    for (i, t) in texts.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!("[[LP{i}]]\n{}", t.trim()));
    }
    out
}

/// 解析合批译文；若任意锚点被翻译源吞掉或破坏则返回 `None` 触发安全逐块降级。
pub fn unpack_batch_payload(translated_all: &str, expected_count: usize) -> Option<Vec<String>> {
    if expected_count == 0 {
        return Some(Vec::new());
    }
    if expected_count == 1 {
        let single = translated_all
            .trim()
            .strip_prefix("[[LP0]]")
            .unwrap_or(translated_all)
            .trim()
            .to_string();
        return Some(vec![single]);
    }

    let mut positions = Vec::with_capacity(expected_count);
    let mut search_from = 0usize;
    for i in 0..expected_count {
        let marker = format!("[[LP{i}]]");
        let rel = translated_all[search_from..].find(&marker)?;
        let abs = search_from + rel;
        positions.push((abs, abs + marker.len()));
        search_from = abs + marker.len();
    }

    let mut parts = Vec::with_capacity(expected_count);
    for i in 0..expected_count {
        let start = positions[i].1;
        let end = if i + 1 < expected_count {
            positions[i + 1].0
        } else {
            translated_all.len()
        };
        let piece = translated_all[start..end].trim();
        // 若某非空源块的译文被吞空，拒绝拆包并退化为逐块翻译。
        if piece.is_empty() {
            return None;
        }
        parts.push(piece.to_string());
    }
    Some(parts)
}

impl<T: HttpTransport> TranslateBackend for FreeMultiTranslateBackend<T> {
    fn name(&self) -> &'static str {
        "FreeMulti"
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
        if texts.len() == 1 {
            return Ok(vec![self.translate_single(
                &texts[0],
                source_lang,
                target_lang,
            )?]);
        }

        // 先查 LRU 缓存，仅对未命中条目做智能分批打包。
        let mut results = vec![String::new(); texts.len()];
        let mut missing_indices = Vec::new();
        for (i, t) in texts.iter().enumerate() {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = (
                trimmed.to_string(),
                source_lang.to_string(),
                target_lang.to_string(),
            );
            if let Some(hit) = self.cache_get(&key) {
                results[i] = hit;
            } else {
                missing_indices.push(i);
            }
        }
        if missing_indices.is_empty() {
            return Ok(results);
        }

        // 按最大字符长度切分为 1..N 个小批次。
        let mut chunk_start = 0usize;
        while chunk_start < missing_indices.len() {
            let mut chunk = Vec::new();
            let mut char_sum = 0usize;
            while chunk_start < missing_indices.len() {
                let idx = missing_indices[chunk_start];
                let len = texts[idx].chars().count() + 16;
                if !chunk.is_empty() && char_sum + len > MAX_BATCH_CHARS {
                    break;
                }
                chunk.push(idx);
                char_sum += len;
                chunk_start += 1;
            }

            // 单块直接走单条翻译，不加锚点标记防止锚点被翻译源改写透传给用户。
            if chunk.len() == 1 {
                let orig_idx = chunk[0];
                let single = self.translate_single(&texts[orig_idx], source_lang, target_lang)?;
                results[orig_idx] = single;
                continue;
            }

            let chunk_texts: Vec<String> = chunk.iter().map(|&i| texts[i].clone()).collect();
            let packed = pack_batch_payload(&chunk_texts);
            let batch_parsed = self
                .translate_raw_uncached(&packed, source_lang, target_lang)
                .ok()
                .and_then(|raw| unpack_batch_payload(&raw, chunk.len()));

            if let Some(unpacked) = batch_parsed {
                for (&orig_idx, translated) in chunk.iter().zip(unpacked) {
                    let key = (
                        texts[orig_idx].trim().to_string(),
                        source_lang.to_string(),
                        target_lang.to_string(),
                    );
                    self.cache_put(key, translated.clone());
                    results[orig_idx] = translated;
                }
            } else {
                // 分隔符被某翻译源破坏或合批失败：自动无损退化为逐块单独翻译！
                for &orig_idx in &chunk {
                    let single =
                        self.translate_single(&texts[orig_idx], source_lang, target_lang)?;
                    results[orig_idx] = single;
                }
            }
        }

        Ok(results)
    }
}

fn map_lang_bing(code: &str, is_source: bool) -> &'static str {
    match code.to_ascii_lowercase().as_str() {
        "auto" if is_source => "auto-detect",
        "zh" | "zh-cn" | "zh-hans" => "zh-Hans",
        "zh-tw" | "zh-hk" | "zh-hant" => "zh-Hant",
        "en" | "en-us" | "en-gb" => "en",
        "ja" | "ja-jp" => "ja",
        "ko" | "ko-kr" => "ko",
        "fr" | "fr-fr" => "fr",
        "de" | "de-de" => "de",
        "ru" | "ru-ru" => "ru",
        "es" | "es-es" => "es",
        _ => {
            if is_source {
                "auto-detect"
            } else {
                "zh-Hans"
            }
        }
    }
}

fn map_lang_google(code: &str, is_source: bool) -> &'static str {
    match code.to_ascii_lowercase().as_str() {
        "auto" if is_source => "auto",
        "zh" | "zh-cn" | "zh-hans" => "zh-CN",
        "zh-tw" | "zh-hk" | "zh-hant" => "zh-TW",
        "en" | "en-us" | "en-gb" => "en",
        "ja" | "ja-jp" => "ja",
        "ko" | "ko-kr" => "ko",
        "fr" | "fr-fr" => "fr",
        "de" | "de-de" => "de",
        "ru" | "ru-ru" => "ru",
        "es" | "es-es" => "es",
        _ => {
            if is_source {
                "auto"
            } else {
                "zh-CN"
            }
        }
    }
}

fn parse_bing_auth_from_html(html: &str) -> Option<BingAuth> {
    let ig_marker = "IG:\"";
    let ig_start = html.find(ig_marker)? + ig_marker.len();
    let ig_end = html[ig_start..].find('"')? + ig_start;
    let ig = html[ig_start..ig_end].trim().to_string();

    let helper_marker = "params_AbusePreventionHelper";
    let helper_pos = html.find(helper_marker)?;
    let bracket_start = html[helper_pos..].find('[')? + helper_pos + 1;
    let slice = &html[bracket_start..];
    let comma = slice.find(',')?;
    let key = slice[..comma].trim().trim_matches('"').to_string();
    let after_comma = &slice[comma + 1..];
    let q1 = after_comma.find('"')? + 1;
    let q2 = after_comma[q1..].find('"')? + q1;
    let token = after_comma[q1..q2].trim().to_string();

    if ig.is_empty() || key.is_empty() || token.is_empty() {
        return None;
    }
    Some(BingAuth {
        ig,
        key,
        token,
        fetched_at: Instant::now(),
    })
}

fn parse_youdao_mobile_html(html: &str) -> Option<String> {
    let marker = "id=\"translateResult\"";
    let pos = html.find(marker)?;
    let sub = &html[pos..];
    let li_start = sub.find("<li>")? + 4;
    let li_end = sub[li_start..].find("</li>")? + li_start;
    let raw = sub[li_start..li_end].trim();
    if raw.is_empty() {
        None
    } else {
        Some(
            raw.replace("&amp;", "&")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\""),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockCorruptedBatchTransport {
        calls: AtomicUsize,
    }

    impl HttpTransport for MockCorruptedBatchTransport {
        fn request(
            &self,
            _method: &str,
            url: &str,
            _headers: &[(&str, &str)],
            _body: Option<&[u8]>,
            _timeout_ms: u32,
        ) -> Result<(u16, Vec<u8>), String> {
            if url.contains("bing.com") {
                return Err("simulated bing down".to_string());
            }
            if url.contains("translate.googleapis.com") {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    r#"[[["合并破坏了定界符","orig",null,null,0]]]"#.to_string()
                } else {
                    format!(r#"[[["译文#{n}","orig",null,null,0]]]"#)
                };
                return Ok((200, body.into_bytes()));
            }
            Err("unused".to_string())
        }
    }

    #[test]
    fn test_batch_pack_unpack_and_corrupted_delimiter_falls_back_per_item() {
        let texts = vec!["Hello".to_string(), "World".to_string()];
        let packed = pack_batch_payload(&texts);
        let unpacked = unpack_batch_payload(&packed, 2).unwrap();
        assert_eq!(unpacked, texts);
        assert!(unpack_batch_payload("没有分隔符", 2).is_none());

        let transport = Arc::new(MockCorruptedBatchTransport {
            calls: AtomicUsize::new(0),
        });
        let mut backend = FreeMultiTranslateBackend::new(Arc::clone(&transport));
        let out = backend.translate_batch(&texts, "auto", "zh-CN").unwrap();
        assert_eq!(out, vec!["译文#1".to_string(), "译文#2".to_string()]);
    }

    #[test]
    fn test_unpack_rejects_empty_segment_for_non_empty_source() {
        // 翻译源保留锚点但吞空第 1 块正文时，unpack 必须拒绝以触发逐块降级
        assert!(unpack_batch_payload("[[LP0]]\n\n[[LP1]]\n译文二", 2).is_none());
    }
}
