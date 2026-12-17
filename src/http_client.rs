use openidea_plugin::{Error, HttpRequest, host};
use serde::{Deserialize, Serialize};

/// Maximum response body bytes kept for WebView preview.
/// OpenIDEA limits `post_view_message` to 8 MiB, and JSON escaping can expand
/// strings (e.g. quotes/newlines/unicode), so 2 MiB stays safely under the cap
/// while keeping DOM rendering responsive.
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for draining oversized responses to compute total size before closing.
const MAX_DRAIN_BYTES: usize = 128 * 1024 * 1024;
/// Per-read chunk size (host caps each read at 1 MiB).
const STREAM_CHUNK_BYTES: u32 = 512 * 1024;
/// Per-read poll window so cancellation and progress updates stay responsive.
const STREAM_READ_SLICE_MS: u32 = 5_000;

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
    pub error: Option<String>,
    pub needs_settings_hint: bool,
}

pub fn execute_request(req: ProxyRequest, default_timeout_ms: u32) -> ProxyResponse {
    let url = req.url.trim().to_owned();
    if url.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return ProxyResponse {
            op: "httpResponse",
            seq: req.seq,
            ok: false,
            status: 0,
            headers: vec![],
            body: String::new(),
            elapsed_ms: 0,
            size_bytes: 0,
            error: Some("请输入以 http:// 或 https:// 开头的完整 URL".into()),
            needs_settings_hint: false,
        };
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
            let (msg, needs_settings) = format_fetch_error(&err, &url);
            return ProxyResponse {
                op: "httpResponse",
                seq: req.seq,
                ok: false,
                status: 0,
                headers: vec![],
                body: String::new(),
                elapsed_ms,
                size_bytes: 0,
                error: Some(msg),
                needs_settings_hint: needs_settings,
            };
        }
    };

    let status = stream.status();
    let headers = stream.headers();
    let mut preview: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut hit_drain_cap = false;

    loop {
        if task.is_cancelled() {
            stream.close();
            let elapsed_ms = start.elapsed().as_millis() as u64;
            return ProxyResponse {
                op: "httpResponse",
                seq: req.seq,
                ok: false,
                status: 0,
                headers: vec![],
                body: String::new(),
                elapsed_ms,
                size_bytes: total_bytes,
                error: Some("请求已取消".into()),
                needs_settings_hint: false,
            };
        }

        let elapsed_ms = start.elapsed().as_millis() as u64;
        if elapsed_ms >= u64::from(timeout) {
            stream.close();
            return ProxyResponse {
                op: "httpResponse",
                seq: req.seq,
                ok: false,
                status: 0,
                headers: vec![],
                body: String::new(),
                elapsed_ms,
                size_bytes: total_bytes,
                error: Some(format!("读取响应体超时 ({elapsed_ms} ms)")),
                needs_settings_hint: false,
            };
        }

        let remaining_ms = (u64::from(timeout) - elapsed_ms).min(u64::from(STREAM_READ_SLICE_MS)) as u32;
        match stream.read(STREAM_CHUNK_BYTES, remaining_ms.max(100)) {
            Ok(chunk) => {
                if !chunk.bytes.is_empty() {
                    total_bytes = total_bytes.saturating_add(chunk.bytes.len());
                    if preview.len() < MAX_PREVIEW_BYTES {
                        let keep = (MAX_PREVIEW_BYTES - preview.len()).min(chunk.bytes.len());
                        preview.extend_from_slice(&chunk.bytes[..keep]);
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
                let (msg, needs_settings) = format_fetch_error(&err, &url);
                return ProxyResponse {
                    op: "httpResponse",
                    seq: req.seq,
                    ok: false,
                    status: 0,
                    headers: vec![],
                    body: String::new(),
                    elapsed_ms,
                    size_bytes: total_bytes,
                    error: Some(msg),
                    needs_settings_hint: needs_settings,
                };
            }
        }
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let body = format_preview_body(&preview, total_bytes, hit_drain_cap);

    ProxyResponse {
        op: "httpResponse",
        seq: req.seq,
        ok: status < 400,
        status,
        headers,
        body,
        elapsed_ms,
        size_bytes: total_bytes,
        error: None,
        needs_settings_hint: false,
    }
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
            "\n\n/* [RestfulBox] 响应体过大（总计 {total_label}），为避免面板卡顿已仅展示前 {preview_mb:.2} MiB。建议为列表接口传入分页参数（如 pageNum/pageSize）。 */"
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

pub(crate) fn format_fetch_error(err: &Error, url: &str) -> (String, bool) {
    match err {
        Error::Denied(cap) => {
            if cap.contains("net.http:") && url.starts_with("http://") {
                (
                    format!(
                        "OpenIDEA 沙箱限制了非本机的明文 HTTP 请求 ({cap})。\n请点击下方「在设置中授权域名」将目标地址填入插件设置的「自定义服务域名/地址」并保存确认，或改用 https://。"
                    ),
                    true,
                )
            } else {
                (
                    format!("网络权限未授予 ({cap})，请在「设置 › 插件 › RestfulBox」中启用网络权限。"),
                    true,
                )
            }
        }
        Error::Cancelled => ("请求已取消".into(), false),
        other => (format!("请求失败: {other}"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_truncation_preserves_utf8_boundary_and_adds_notice() {
        let mut raw = "你好世界hello".as_bytes().to_vec();
        // Cut in the middle of the last Chinese char '界' (3 bytes: e7 95 8c)
        let cut = "你好世".as_bytes().len() + 2;
        raw.truncate(cut);
        let out = format_preview_body(&raw, 20 * 1024 * 1024, false);
        assert!(out.starts_with("你好世\n\n/* [RestfulBox]"));
        assert!(!out.contains('\u{FFFD}'));
        assert!(out.contains("20.00 MiB"));
    }
}
