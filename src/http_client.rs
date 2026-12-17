use openidea_plugin::{Error, HttpRequest, host};
use serde::{Deserialize, Serialize};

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
    let _task = host::begin_task(&task_title, true);

    let start = std::time::Instant::now();
    match host::fetch(&http_req) {
        Ok(resp) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let size_bytes = resp.body.len();
            let text = resp.text();
            ProxyResponse {
                op: "httpResponse",
                seq: req.seq,
                ok: resp.status < 400,
                status: resp.status,
                headers: resp.headers,
                body: text,
                elapsed_ms,
                size_bytes,
                error: None,
                needs_settings_hint: false,
            }
        }
        Err(err) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let (msg, needs_settings) = format_fetch_error(&err, &url);
            ProxyResponse {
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
            }
        }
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
