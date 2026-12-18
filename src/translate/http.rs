//! Windows 原生 WinHTTP 传输层抽象（自动读取系统代理、零第三方 TLS 依赖、闲置零内存）。

use crate::win::to_wide_null;
use std::ffi::c_void;
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// 可 Mock 单元测试的轻量 HTTP 传输层抽象。
pub trait HttpTransport: Send + Sync + 'static {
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

    let (host, port) = match authority.rfind(':') {
        Some(idx) if !authority[idx + 1..].is_empty() => {
            let p = authority[idx + 1..]
                .parse::<u16>()
                .map_err(|_| format!("无效端口: {authority}"))?;
            (authority[..idx].to_string(), p)
        }
        _ => (authority.to_string(), if secure { 443 } else { 80 }),
    };

    Ok((secure, host, port, path.to_string()))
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
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ));
            if session.0.is_null() {
                return Err("WinHttpOpen 初始化失败".to_string());
            }

            let t = timeout_ms.min(i32::MAX as u32) as i32;
            let _ = WinHttpSetTimeouts(session.0, t, t, t, t);

            let connect = WinHttpHandle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0));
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

            for (k, v) in headers {
                let line = to_wide_null(&format!("{k}: {v}\r\n"));
                let _ = WinHttpAddRequestHeaders(
                    req.0,
                    &line[..line.len() - 1],
                    WINHTTP_ADDREQ_FLAG_ADD,
                );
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
                let mut chunk = vec![0u8; avail as usize];
                let mut read: u32 = 0;
                WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut c_void, avail, &mut read)
                    .map_err(|e| format!("读取响应数据失败: {e}"))?;
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..read as usize]);
                if out.len() > 8 * 1024 * 1024 {
                    break;
                }
            }

            Ok((status_code as u16, out))
        }
    }
}
