//! Windows 原生 WinHTTP 传输层抽象（自动读取系统代理、零第三方 TLS 依赖、闲置零内存）。

use crate::win::to_wide_null;
use std::ffi::c_void;
use std::io::Write;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 可 Mock 单元测试的轻量 HTTP 传输层抽象。
pub trait HttpTransport: Send + Sync + 'static {
    fn is_cancelled(&self) -> bool {
        false
    }

    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), String>;
}

/// Windows 原生 WinHTTP 传输实现。
#[derive(Debug, Default, Clone)]
pub struct WinHttpTransport;

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn parse_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("不支持的 URL 协议: {url}"));
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    if authority.is_empty()
        || authority.contains(['@', '\\', '?', '#'])
        || url.chars().any(char::is_control)
    {
        return Err("接口地址不合法".into());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !authority.ends_with(']') => (h, p.parse::<u16>().map_err(|_| "无效端口")?),
        _ => (authority, if secure { 443 } else { 80 }),
    };
    if !secure && !is_loopback(host) {
        return Err("非本机接口必须使用 HTTPS，请检查接口地址".into());
    }
    if host.is_empty() || port == 0 {
        return Err("接口地址或端口无效".into());
    }
    Ok((secure, host.to_string(), port, path.to_string()))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 每次发送前检查版本，阻止已取消的请求继续分批或切换免费源。
pub struct CurrentTransport(pub crate::win::jobs::Ticket);
impl HttpTransport for CurrentTransport {
    fn is_cancelled(&self) -> bool {
        !self.0.valid()
    }

    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), String> {
        if !self.0.valid() {
            return Err("任务已取消".into());
        }
        WinHttpTransport.request(method, url, headers, body, timeout_ms)
    }
}
impl HttpTransport for WinHttpTransport {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), String> {
        let (secure, host, port, path) = parse_url(url)?;
        let ua = to_wide_null(DEFAULT_USER_AGENT);
        let host_w = to_wide_null(&host);
        let method_w = to_wide_null(method);
        let path_w = to_wide_null(&path);

        unsafe {
            let session = WinHttpHandle(WinHttpOpen(
                PCWSTR(ua.as_ptr()),
                if is_loopback(&host) {
                    windows::Win32::Networking::WinHttp::WINHTTP_ACCESS_TYPE_NO_PROXY
                } else {
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
                },
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ));
            if session.0.is_null() {
                return Err("WinHttpOpen 初始化失败".to_string());
            }

            let t = timeout_ms.min(i32::MAX as u32) as i32;
            WinHttpSetTimeouts(session.0, t, t, t, t).map_err(|e| e.to_string())?;

            let connect =
                WinHttpHandle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0));
            if connect.0.is_null() {
                return Err(format!("无法连接到目标主机: {host}"));
            }

            let flags = if secure { WINHTTP_FLAG_SECURE.0 } else { 0 };
            let req = WinHttpHandle(WinHttpOpenRequest(
                connect.0,
                PCWSTR(method_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_OPEN_REQUEST_FLAGS(flags),
            ));
            if req.0.is_null() {
                return Err("WinHttpOpenRequest 创建失败".to_string());
            }

            // 自定义请求可能带图片或密钥，不自动跟随重定向转发。
            if !secure
                || body.is_some()
                || headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            {
                use windows::Win32::Networking::WinHttp::{
                    WinHttpSetOption, WINHTTP_OPTION_REDIRECT_POLICY,
                    WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
                };
                WinHttpSetOption(
                    Some(req.0),
                    WINHTTP_OPTION_REDIRECT_POLICY,
                    Some(&WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes()),
                )
                .map_err(|e| e.to_string())?;
            }
            for (k, v) in headers {
                let line = to_wide_null(&format!("{k}: {v}\r\n"));
                if v.contains(['\r', '\n', '\0']) {
                    return Err("请求头含无效字符".into());
                }
                WinHttpAddRequestHeaders(req.0, &line[..line.len() - 1], WINHTTP_ADDREQ_FLAG_ADD)
                    .map_err(|e| e.to_string())?;
            }

            let (body_ptr, body_len) = match body {
                Some(bytes) if !bytes.is_empty() => {
                    (Some(bytes.as_ptr() as *const c_void), bytes.len() as u32)
                }
                _ => (None, 0),
            };

            WinHttpSendRequest(req.0, None, body_ptr, body_len, body_len, 0)
                .map_err(|e| format!("HTTP 请求发送失败: {e}"))?;
            WinHttpReceiveResponse(req.0, std::ptr::null_mut())
                .map_err(|e| format!("HTTP 响应超时或中断: {e}"))?;

            let mut status_code: u32 = 0;
            let mut status_size = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status_code as *mut u32 as *mut c_void),
                &mut status_size,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("读取 HTTP 状态码失败: {e}"))?;

            let mut out = Vec::new();
            loop {
                let mut avail: u32 = 0;
                WinHttpQueryDataAvailable(req.0, &mut avail)
                    .map_err(|e| format!("读取响应长度失败: {e}"))?;
                if avail == 0 {
                    break;
                }
                if avail as usize > 8 * 1024 * 1024 - out.len() {
                    return Err("接口响应超过 8 MiB".into());
                }
                let mut chunk = vec![0u8; avail as usize];
                let mut read: u32 = 0;
                WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut c_void, avail, &mut read)
                    .map_err(|e| format!("读取响应数据失败: {e}"))?;
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }

            Ok((status_code as u16, out))
        }
    }
}

/// 通过 Windows 原生 WinHTTP 流式下载大文件到磁盘（先写 `.part` 临时文件再原子替换，支持自动重定向与进度回调）。
pub fn download_file_to_path(
    url: &str,
    dest: &Path,
    timeout_ms: u32,
    mut on_progress: impl FnMut(u64, Option<u64>) -> Result<(), String>,
) -> Result<u64, String> {
    let (secure, host, port, path) = parse_url(url)?;
    if !secure {
        return Err("模型与运行时下载必须使用 HTTPS".to_string());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目标目录失败 {}: {e}", parent.display()))?;
    }
    let ua = to_wide_null(DEFAULT_USER_AGENT);
    let host_w = to_wide_null(&host);
    let method_w = to_wide_null("GET");
    let path_w = to_wide_null(&path);

    unsafe {
        let session = WinHttpHandle(WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen 初始化失败".to_string());
        }
        // 下载按分块读取限制单次阻塞，取消时不用等待数分钟。
        let t = timeout_ms.min(20_000) as i32;
        WinHttpSetTimeouts(session.0, t, t, t, t).map_err(|e| e.to_string())?;

        let connect = WinHttpHandle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0));
        if connect.0.is_null() {
            return Err(format!("无法连接到下载主机: {host}"));
        }

        let req = WinHttpHandle(WinHttpOpenRequest(
            connect.0,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_OPEN_REQUEST_FLAGS(WINHTTP_FLAG_SECURE.0),
        ));
        if req.0.is_null() {
            return Err("WinHttpOpenRequest 创建失败".to_string());
        }

        WinHttpSendRequest(req.0, None, None, 0, 0, 0)
            .map_err(|e| format!("下载请求发送失败: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("下载响应超时或中断: {e}"))?;

        let mut status_code: u32 = 0;
        let mut status_size = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_size,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("读取下载 HTTP 状态码失败: {e}"))?;

        if !(200..300).contains(&status_code) {
            return Err(format!("下载失败，HTTP 状态码 {status_code}: {url}"));
        }

        // 尝试读取 Content-Length（支持 >4GB 文本解析）
        let mut len_buf = [0u16; 32];
        let mut len_bytes = (len_buf.len() * 2) as u32;
        let total_len = if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(len_buf.as_mut_ptr() as *mut c_void),
            &mut len_bytes,
            std::ptr::null_mut(),
        )
        .is_ok()
        {
            let chars = (len_bytes as usize) / 2;
            String::from_utf16_lossy(&len_buf[..chars])
                .trim_matches('\0')
                .trim()
                .parse::<u64>()
                .ok()
        } else {
            None
        };

        let tmp_path = dest.with_extension("part");
        let mut file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("创建临时下载文件失败 {}: {e}", tmp_path.display()))?;
        let mut downloaded: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];

        let copy_res: Result<(), String> = (|| {
            on_progress(0, total_len)?;
            loop {
                let mut read: u32 = 0;
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                )
                .map_err(|e| format!("读取下载数据失败: {e}"))?;
                if read == 0 {
                    break;
                }
                file.write_all(&buf[..read as usize])
                    .map_err(|e| format!("写入下载文件失败: {e}"))?;
                downloaded += read as u64;
                on_progress(downloaded, total_len)?;
            }
            file.flush().map_err(|e| format!("刷新下载文件失败: {e}"))?;
            Ok(())
        })();

        drop(file);
        if let Err(err) = copy_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if total_len.is_some_and(|n| n != downloaded) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("下载不完整，请重试".into());
        }
        if downloaded == 0 {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("下载文件为空".to_string());
        }
        std::fs::rename(&tmp_path, dest)
            .map_err(|e| format!("替换目标文件失败 {}: {e}", dest.display()))?;
        Ok(downloaded)
    }
}
#[test]
fn local_http_only() {
    for u in [
        "http://127.0.0.1:8080/ocr",
        "http://localhost/api",
        "http://[::1]:8000/ocr",
        "https://example.org/",
    ] {
        assert!(parse_url(u).is_ok());
    }
    for u in [
        "http://example.org",
        "http://localhost@example.org",
        "http://localhost.other",
        "http://[::1].invalid",
    ] {
        assert!(parse_url(u).is_err());
    }
}
