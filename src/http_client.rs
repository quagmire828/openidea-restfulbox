use openidea_plugin::{Error, HttpRequest, host};
use serde::{Deserialize, Serialize};

/// Maximum response body bytes kept for WebView inline preview.
/// OpenIDEA limits `post_view_message` to 8 MiB, and JSON escaping can expand
/// strings (quotes/newlines/unicode), so 2 MiB stays safely under the cap
/// while keeping DOM rendering responsive.
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
/// Maximum response bytes retained in memory for exporting via `openidea.saveFile`
/// (OpenIDEA's `plugin_web_save_file` caps files at 64 MiB).
const MAX_EXPORT_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound for draining oversized responses to compute total size before closing.
const MAX_DRAIN_BYTES: usize = 128 * 1024 * 1024;
/// Per-read chunk size (host caps each read at 1 MiB).
const STREAM_CHUNK_BYTES: u32 = 512 * 1024;
/// Per-read poll window so cancellation and progress updates stay responsive.
const STREAM_READ_SLICE_MS: u32 = 5_000;
/// Raw bytes sent per export chunk to the WebView (2 MiB -> ~2.67 MiB base64, safely < 8 MiB).
pub const EXPORT_CHUNK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct CachedResponseExport {
    pub seq: u64,
    pub filename: String,
    pub bytes: Vec<u8>,
    pub complete: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRequest {
    pub seq: u64,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_ms: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyResponse {
    pub op: &'static str,
    pub seq: u64,
    pub ok: bool,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub elapsed_ms: u64,
    pub size_bytes: usize,
    pub truncated: bool,
    pub can_export: bool,
    pub export_capped: bool,
    pub export_filename: String,
    pub denied_https_host: Option<String>,
    pub error: Option<String>,
    pub needs_settings_hint: bool,
}

fn error_response(
    seq: u64,
    elapsed_ms: u64,
    size_bytes: usize,
    msg: String,
    needs_settings_hint: bool,
    denied_https_host: Option<String>,
) -> ProxyResponse {
    ProxyResponse {
        op: "httpResponse",
        seq,
        ok: false,
        status: 0,
        headers: vec![],
        body: String::new(),
        elapsed_ms,
        size_bytes,
        truncated: false,
        can_export: false,
        export_capped: false,
        export_filename: String::new(),
        denied_https_host,
        error: Some(msg),
        needs_settings_hint,
    }
}

pub fn execute_request(req: ProxyRequest, default_timeout_ms: u32) -> (ProxyResponse, Option<CachedResponseExport>) {
    let url = req.url.trim().to_owned();
    if url.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return (
            error_response(req.seq, 0, 0, "请输入以 http:// 或 https:// 开头的完整 URL".into(), false, None),
            None,
        );
    }

    let timeout = req.timeout_ms.unwrap_or(default_timeout_ms).clamp(1000, 120_000);
    let body_bytes = req
        .body
        .filter(|b| !b.is_empty() && !matches!(req.method.as_str(), "GET" | "HEAD"))
        .map(|b| b.into_bytes());

    let http_req = HttpRequest {
        method: req.method.clone(),
        url: url.clone(),
        headers: req.headers,
        body: body_bytes,
        timeout_ms: Some(timeout),
    };

    let task_title = format!("RestfulBox: {} {}", req.method, url);
    let task = host::begin_task(&task_title, true);

    let start = std::time::Instant::now();
    let stream = match host::fetch_stream(&http_req) {
        Ok(s) => s,
        Err(err) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let (msg, needs_settings, denied_host) = format_fetch_error(&err, &url);
            return (error_response(req.seq, elapsed_ms, 0, msg, needs_settings, denied_host), None);
        }
    };

    let status = stream.status();
    let headers = stream.headers();
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut hit_drain_cap = false;

    loop {
        if task.is_cancelled() {
            stream.close();
            let elapsed_ms = start.elapsed().as_millis() as u64;
            return (error_response(req.seq, elapsed_ms, total_bytes, "请求已取消".into(), false, None), None);
        }

        let elapsed_ms = start.elapsed().as_millis() as u64;
        if elapsed_ms >= u64::from(timeout) {
            stream.close();
            return (
                error_response(
                    req.seq,
                    elapsed_ms,
                    total_bytes,
                    format!("读取响应体超时 ({elapsed_ms} ms)"),
                    false,
                    None,
                ),
                None,
            );
        }

        let remaining_ms = (u64::from(timeout) - elapsed_ms).min(u64::from(STREAM_READ_SLICE_MS)) as u32;
        match stream.read(STREAM_CHUNK_BYTES, remaining_ms.max(100)) {
            Ok(chunk) => {
                if !chunk.bytes.is_empty() {
                    total_bytes = total_bytes.saturating_add(chunk.bytes.len());
                    if raw_bytes.len() < MAX_EXPORT_CACHE_BYTES {
                        let keep = (MAX_EXPORT_CACHE_BYTES - raw_bytes.len()).min(chunk.bytes.len());
                        raw_bytes.extend_from_slice(&chunk.bytes[..keep]);
                    }
                    let mb = total_bytes as f64 / (1024.0 * 1024.0);
                    task.report(0, None, Some(&format!("已接收 {mb:.2} MiB")));
                }
                if chunk.done {
                    break;
                }
                if total_bytes >= MAX_DRAIN_BYTES {
                    hit_drain_cap = true;
                    stream.close();
                    break;
                }
            }
            Err(err) => {
                stream.close();
                let elapsed_ms = start.elapsed().as_millis() as u64;
                let (msg, needs_settings, denied_host) = format_fetch_error(&err, &url);
                return (error_response(req.seq, elapsed_ms, total_bytes, msg, needs_settings, denied_host), None);
            }
        }
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let preview_len = raw_bytes.len().min(MAX_PREVIEW_BYTES);
    let truncated = total_bytes > preview_len || hit_drain_cap;
    let export_capped = total_bytes > raw_bytes.len() || hit_drain_cap;
    let export_filename = suggest_export_filename(&url, &headers);
    let body = format_preview_body(&raw_bytes[..preview_len], total_bytes, hit_drain_cap);
    let can_export = !raw_bytes.is_empty();

    let cached_export = if can_export {
        Some(CachedResponseExport {
            seq: req.seq,
            filename: export_filename.clone(),
            bytes: raw_bytes,
            complete: !export_capped,
        })
    } else {
        None
    };

    let resp = ProxyResponse {
        op: "httpResponse",
        seq: req.seq,
        ok: status < 400,
        status,
        headers,
        body,
        elapsed_ms,
        size_bytes: total_bytes,
        truncated,
        can_export,
        export_capped,
        export_filename,
        denied_https_host: None,
        error: None,
        needs_settings_hint: false,
    };
    (resp, cached_export)
}

pub(crate) fn suggest_export_filename(url: &str, headers: &[(String, String)]) -> String {
    let ct = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();

    let ext = if ct.contains("json") {
        "json"
    } else if ct.contains("xml") {
        "xml"
    } else if ct.contains("html") {
        "html"
    } else if ct.contains("csv") {
        "csv"
    } else if ct.contains("spreadsheetml") || ct.contains("ms-excel") {
        "xlsx"
    } else if ct.contains("pdf") {
        "pdf"
    } else if ct.contains("zip") {
        "zip"
    } else if ct.contains("octet-stream") {
        "bin"
    } else {
        "txt"
    };

    let without_query = url.split('?').next().unwrap_or(url);
    let path_part = without_query
        .split_once("://")
        .map(|(_, rest)| rest.split_once('/').map(|(_, p)| p).unwrap_or(""))
        .unwrap_or(without_query);

    let segments: Vec<&str> = path_part
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let tail = if segments.len() >= 2 {
        format!("{}-{}", segments[segments.len() - 2], segments[segments.len() - 1])
    } else if let Some(last) = segments.last() {
        (*last).to_owned()
    } else {
        "response".to_owned()
    };

    let sanitized: String = tail
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(64)
        .collect();
    let stem = sanitized.trim_matches('_');
    let stem = if stem.is_empty() { "response" } else { stem };
    format!("{stem}-response.{ext}")
}

pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn format_preview_body(preview: &[u8], total_bytes: usize, hit_drain_cap: bool) -> String {
    let truncated = total_bytes > preview.len() || hit_drain_cap;
    let clean_slice = if truncated {
        trim_incomplete_utf8_tail(preview)
    } else {
        preview
    };
    let mut text = String::from_utf8_lossy(clean_slice).into_owned();
    if truncated {
        let preview_mb = clean_slice.len() as f64 / (1024.0 * 1024.0);
        let total_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let total_label = if hit_drain_cap {
            format!(">= {total_mb:.2} MiB")
        } else {
            format!("{total_mb:.2} MiB")
        };
        text.push_str(&format!(
            "\n\n/* [RestfulBox] 响应体过大（总计 {total_label}），为避免面板卡顿已仅展示前 {preview_mb:.2} MiB。可点击上方「导出完整响应」保存到本地查看。 */"
        ));
    }
    text
}

/// Drops trailing bytes of an incomplete multi-byte UTF-8 sequence when a raw
/// byte slice was cut at a fixed byte boundary.
fn trim_incomplete_utf8_tail(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() {
        return bytes;
    }
    let min_start = bytes.len().saturating_sub(4);
    let mut i = bytes.len() - 1;
    while i > min_start && (bytes[i] & 0xC0) == 0x80 {
        i -= 1;
    }
    match std::str::from_utf8(&bytes[i..]) {
        Ok(_) => bytes,
        Err(err) if err.error_len().is_none() => &bytes[..i],
        Err(_) => bytes,
    }
}

pub(crate) fn extract_https_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = if let Some(rest) = trimmed.strip_prefix("https://") {
        rest
    } else if trimmed.starts_with("http://") {
        return None;
    } else {
        trimmed
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|s| format!("{s}]"))?
    } else {
        host_port.split(':').next().unwrap_or("").to_owned()
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host == "127.0.0.1" || host.contains(char::is_whitespace) {
        None
    } else {
        Some(host)
    }
}

pub(crate) fn format_fetch_error(err: &Error, url: &str) -> (String, bool, Option<String>) {
    match err {
        Error::Denied(cap) => {
            if cap.contains("net.http:") && url.starts_with("http://") {
                (
                    format!(
                        "OpenIDEA 沙箱限制了非本机的明文 HTTP 请求 ({cap})。\n请点击下方「打开设置授权域名」将目标地址填入插件设置的「自定义服务域名/地址」并保存确认，或改用 https://。"
                    ),
                    true,
                    None,
                )
            } else if let Some(host) = cap.strip_prefix("net:").filter(|h| !h.is_empty() && *h != "ask") {
                let host_owned = host.to_owned();
                (
                    format!(
                        "网络权限未授予 ({cap})。\nOpenIDEA 安全策略禁止在 WebView 面板内直接弹出域名授权窗。\n请按 Ctrl+Shift+P（或随处搜索）运行命令「RestfulBox: 授权远程 HTTPS 域名」，选择 {host_owned} 并在弹窗中点击「始终允许」后重试。"
                    ),
                    false,
                    Some(host_owned),
                )
            } else {
                (
                    format!("网络权限未授予 ({cap})，请在「设置 › 插件 › RestfulBox」中启用网络权限。"),
                    true,
                    None,
                )
            }
        }
        Error::Cancelled => ("请求已取消".into(), false, None),
        other => (format!("请求失败: {other}"), false, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_truncation_preserves_utf8_boundary_and_adds_notice() {
        let mut raw = "你好世界hello".as_bytes().to_vec();
        let cut = "你好世".as_bytes().len() + 2;
        raw.truncate(cut);
        let out = format_preview_body(&raw, 20 * 1024 * 1024, false);
        assert!(out.starts_with("你好世\n\n/* [RestfulBox]"));
        assert!(!out.contains('\u{FFFD}'));
        assert!(out.contains("20.00 MiB"));
    }

    #[test]
    fn base64_and_filename_helpers_work() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        let headers = vec![("Content-Type".into(), "application/json;charset=UTF-8".into())];
        assert_eq!(
            suggest_export_filename("http://localhost:8081/scm-service-web/v1/agreementCost/list?a=1", &headers),
            "agreementCost-list-response.json"
        );
        assert_eq!(
            extract_https_host("https://API.Example.com:8443/v1/test"),
            Some("api.example.com".into())
        );
        assert_eq!(extract_https_host("api.example.com"), Some("api.example.com".into()));
        assert_eq!(extract_https_host("http://localhost:8080"), None);
    }
}
