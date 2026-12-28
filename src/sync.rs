use crate::export::{BodyFormat, EnvItem, select_endpoints, try_build_openapi_value};
use crate::http_client::format_fetch_error;
use crate::model::{ApiEndpoint, KeyValueItem};
use openidea_plugin::{HttpRequest, host};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SyncPlatform {
    Apifox,
    Yapi,
    Custom,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest {
    pub platform: SyncPlatform,
    pub server_url: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_auto_merge")]
    pub endpoint_overwrite_behavior: String,
    #[serde(default = "default_overwrite")]
    pub schema_overwrite_behavior: String,
    #[serde(default)]
    pub folder_name: String,
    #[serde(default = "default_mergin")]
    pub yapi_merge: String,
    #[serde(default = "default_true")]
    pub filter_non_http: bool,
    #[serde(default)]
    pub append_base_url: bool,
    #[serde(default)]
    pub prefix_only: bool,
    #[serde(default)]
    pub base_url_override: Option<String>,
    #[serde(default)]
    pub body_format: BodyFormat,
    #[serde(default)]
    pub include_envs: bool,
    #[serde(default)]
    pub include_global_headers: bool,
    #[serde(default)]
    pub environments: Vec<EnvItem>,
    #[serde(default)]
    pub global_headers: Vec<KeyValueItem>,
    #[serde(default)]
    pub endpoint_ids: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponse {
    pub op: &'static str,
    pub ok: bool,
    pub platform: SyncPlatform,
    pub status: u16,
    pub synced_count: usize,
    pub message: String,
    pub detail: String,
    pub needs_settings_hint: bool,
}

fn default_true() -> bool {
    true
}
fn default_auto_merge() -> String {
    "AUTO_MERGE".into()
}
fn default_overwrite() -> String {
    "OVERWRITE_EXISTING".into()
}
fn default_mergin() -> String {
    "mergin".into()
}

pub fn build_sync_http_request(
    endpoints: &[ApiEndpoint],
    project_name: &str,
    req: &SyncRequest,
    timeout_ms: u32,
) -> Result<(HttpRequest, usize), String> {
    let selected = select_endpoints(endpoints, req.endpoint_ids.as_deref(), req.filter_non_http);
    if selected.is_empty() {
        return Err("当前范围内没有可同步的 HTTP 接口。".into());
    }
    let count = selected.len();

    let server = req.server_url.trim().trim_end_matches('/');
    if !server.starts_with("http://") && !server.starts_with("https://") {
        return Err("请填写以 http:// 或 https:// 开头的服务端地址。".into());
    }

    let project = if project_name.trim().is_empty() {
        "RestfulBox"
    } else {
        project_name.trim()
    };

    let openapi = try_build_openapi_value(
        &selected,
        project,
        req.append_base_url,
        req.prefix_only,
        req.base_url_override.as_deref(),
        req.body_format,
        &req.environments,
        &req.global_headers,
        req.include_envs,
        req.include_global_headers,
        true,
        Some(req.folder_name.as_str()),
    )?;
    let openapi_str = serde_json::to_string(&openapi).map_err(|e| format!("OpenAPI 序列化失败: {e}"))?;

    let timeout = timeout_ms.clamp(3000, 120_000);
    match req.platform {
        SyncPlatform::Apifox => {
            let pid = req.project_id.trim();
            let token = req.token.trim();
            if pid.is_empty() {
                return Err("请填写 Apifox 项目 ID (Project ID)。".into());
            }
            if token.is_empty() {
                return Err("请填写 Apifox API 访问令牌 (Access Token)。".into());
            }
            let url = format!("{server}/v1/projects/{pid}/import-openapi?locale=zh-CN");
            let payload = json!({
                "input": openapi_str,
                "options": {
                    "endpointOverwriteBehavior": if req.endpoint_overwrite_behavior.is_empty() { "AUTO_MERGE" } else { &req.endpoint_overwrite_behavior },
                    "schemaOverwriteBehavior": if req.schema_overwrite_behavior.is_empty() { "OVERWRITE_EXISTING" } else { &req.schema_overwrite_behavior },
                    "updateFolderOfChangedEndpoint": true
                }
            });
            let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
            Ok((
                HttpRequest {
                    method: "POST".into(),
                    url,
                    headers: vec![
                        ("Authorization".into(), format!("Bearer {token}")),
                        ("X-Apifox-Api-Version".into(), "2024-03-28".into()),
                        ("Content-Type".into(), "application/json".into()),
                    ],
                    body: Some(body),
                    timeout_ms: Some(timeout),
                },
                count,
            ))
        }
        SyncPlatform::Yapi => {
            let token = req.token.trim();
            if token.is_empty() {
                return Err("请填写 YApi 项目 Token。".into());
            }
            let url = format!("{server}/api/open/import_data");
            let merge = match req.yapi_merge.trim() {
                "normal" | "good" | "mergin" => req.yapi_merge.trim(),
                _ => "mergin",
            };
            let payload = json!({
                "type": "swagger",
                "token": token,
                "merge": merge,
                "json": openapi_str
            });
            let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
            Ok((
                HttpRequest {
                    method: "POST".into(),
                    url,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: Some(body),
                    timeout_ms: Some(timeout),
                },
                count,
            ))
        }
        SyncPlatform::Custom => {
            let mut headers = vec![("Content-Type".into(), "application/json".into())];
            let token = req.token.trim();
            if !token.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {token}")));
            }
            Ok((
                HttpRequest {
                    method: "POST".into(),
                    url: server.to_owned(),
                    headers,
                    body: Some(openapi_str.into_bytes()),
                    timeout_ms: Some(timeout),
                },
                count,
            ))
        }
    }
}

pub fn execute_sync(
    endpoints: &[ApiEndpoint],
    project_name: &str,
    req: &SyncRequest,
    timeout_ms: u32,
) -> SyncResponse {
    let (http_req, synced_count) = match build_sync_http_request(endpoints, project_name, req, timeout_ms) {
        Ok(pair) => pair,
        Err(msg) => {
            return SyncResponse {
                op: "syncResult",
                ok: false,
                platform: req.platform,
                status: 0,
                synced_count: 0,
                message: msg,
                detail: String::new(),
                needs_settings_hint: false,
            };
        }
    };

    let target_url = http_req.url.clone();
    match host::fetch(&http_req) {
        Ok(resp) => {
            let status = resp.status;
            let text = resp.text();
            parse_sync_http_response(req.platform, status, synced_count, &text)
        }
        Err(err) => {
            let (msg, needs_settings, _) = format_fetch_error(&err, &target_url);
            SyncResponse {
                op: "syncResult",
                ok: false,
                platform: req.platform,
                status: 0,
                synced_count,
                message: msg,
                detail: String::new(),
                needs_settings_hint: needs_settings,
            }
        }
    }
}

pub fn parse_sync_http_response(
    platform: SyncPlatform,
    status: u16,
    synced_count: usize,
    text: &str,
) -> SyncResponse {
    let parsed = serde_json::from_str::<Value>(text).ok();
    match platform {
        SyncPlatform::Apifox => {
            if status < 400 {
                if let Some(counters) = parsed
                    .as_ref()
                    .and_then(|v| v.get("data"))
                    .and_then(|d| d.get("counters"))
                {
                    let created = counters.get("endpointCreated").and_then(Value::as_u64).unwrap_or(0);
                    let updated = counters.get("endpointUpdated").and_then(Value::as_u64).unwrap_or(0);
                    let ignored = counters.get("endpointIgnored").and_then(Value::as_u64).unwrap_or(0);
                    let failed = counters.get("endpointFailed").and_then(Value::as_u64).unwrap_or(0);
                    return SyncResponse {
                        op: "syncResult",
                        ok: failed == 0,
                        platform,
                        status,
                        synced_count,
                        message: format!(
                            "Apifox 同步完成（提交 {synced_count} 个）：新增 {created}，更新 {updated}，忽略 {ignored}，失败 {failed}"
                        ),
                        detail: text.to_owned(),
                        needs_settings_hint: false,
                    };
                }
                SyncResponse {
                    op: "syncResult",
                    ok: true,
                    platform,
                    status,
                    synced_count,
                    message: format!("Apifox 同步成功（提交 {synced_count} 个接口，HTTP {status}）"),
                    detail: text.to_owned(),
                    needs_settings_hint: false,
                }
            } else {
                let err_msg = parsed
                    .as_ref()
                    .and_then(|v| v.get("errorMessage").or_else(|| v.get("message")).and_then(Value::as_str))
                    .unwrap_or("Apifox 返回错误");
                SyncResponse {
                    op: "syncResult",
                    ok: false,
                    platform,
                    status,
                    synced_count,
                    message: format!("Apifox 同步失败 (HTTP {status}): {err_msg}"),
                    detail: text.to_owned(),
                    needs_settings_hint: false,
                }
            }
        }
        SyncPlatform::Yapi => {
            let errcode = parsed
                .as_ref()
                .and_then(|v| v.get("errcode"))
                .and_then(Value::as_i64)
                .unwrap_or(if status < 400 { 0 } else { -1 });
            let errmsg = parsed
                .as_ref()
                .and_then(|v| v.get("errmsg").and_then(Value::as_str))
                .unwrap_or("");
            let ok = status < 400 && errcode == 0;
            SyncResponse {
                op: "syncResult",
                ok,
                platform,
                status,
                synced_count,
                message: if ok {
                    format!("YApi 同步成功（提交 {synced_count} 个接口）{errmsg}")
                } else {
                    format!("YApi 同步失败 (HTTP {status}, errcode={errcode}): {errmsg}")
                },
                detail: text.to_owned(),
                needs_settings_hint: false,
            }
        }
        SyncPlatform::Custom => {
            let ok = status < 400;
            SyncResponse {
                op: "syncResult",
                ok,
                platform,
                status,
                synced_count,
                message: if ok {
                    format!("自定义服务同步成功（提交 {synced_count} 个接口，HTTP {status}）")
                } else {
                    format!("自定义服务同步失败 (HTTP {status})")
                },
                detail: text.to_owned(),
                needs_settings_hint: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep() -> ApiEndpoint {
        ApiEndpoint {
            id: "mod::C::m".into(),
            module: "m".into(),
            controller: "UserController".into(),
            controller_summary: "用户接口".into(),
            method_name: "list".into(),
            http_method: "GET".into(),
            path: "/users".into(),
            summary: "用户列表".into(),
            file_path: "/tmp/U.java".into(),
            rel_path: "U.java".into(),
            line: 1,
            column: 1,
            framework: "Spring MVC".into(),
            base_url: "http://localhost:8080".into(),
            path_params: vec![],
            query_params: vec![],
            headers: vec![],
            body_json: None,
            content_type: None,
        }
    }

    #[test]
    fn test_build_apifox_sync_request() {
        let req = SyncRequest {
            platform: SyncPlatform::Apifox,
            server_url: "https://api.apifox.com".into(),
            project_id: "123456".into(),
            token: "APS-secret".into(),
            endpoint_overwrite_behavior: "AUTO_MERGE".into(),
            schema_overwrite_behavior: "OVERWRITE_EXISTING".into(),
            folder_name: "".into(),
            yapi_merge: "mergin".into(),
            filter_non_http: true,
            append_base_url: false,
            prefix_only: false,
            base_url_override: None,
            body_format: BodyFormat::Json,
            include_envs: false,
            include_global_headers: false,
            environments: vec![],
            global_headers: vec![],
            endpoint_ids: None,
        };
        let (http_req, count) = build_sync_http_request(&[ep()], "demo", &req, 30000).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            http_req.url,
            "https://api.apifox.com/v1/projects/123456/import-openapi?locale=zh-CN"
        );
        assert!(http_req.headers.iter().any(|(k, v)| k == "Authorization" && v == "Bearer APS-secret"));
    }

    #[test]
    fn test_parse_apifox_counters() {
        let resp = parse_sync_http_response(
            SyncPlatform::Apifox,
            200,
            3,
            r#"{"success":true,"data":{"counters":{"endpointCreated":1,"endpointUpdated":2,"endpointIgnored":0,"endpointFailed":0}}}"#,
        );
        assert!(resp.ok);
        assert!(resp.message.contains("新增 1，更新 2"));
    }
}
