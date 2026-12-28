mod export;
mod http_client;
mod model;
mod scanner;
mod search;
mod sync;

use export::{ExportOptions, export_endpoints};
use http_client::{CachedResponseExport, EXPORT_CHUNK_BYTES, ProxyRequest};
use model::{ApiEndpoint, ProjectScanResult};
use sync::{SyncRequest, execute_sync};
use openidea_plugin::language_features::{Document as ProviderDoc, GutterAction, LanguageFeatures};
use openidea_plugin::search::{SearchPage, SearchProvider};
use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Error, Event, EventKind, HttpRequest, Invocation, NotificationLevel, PickItem, Plugin, Project,
    SubscriptionOptions, host, register_plugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const VIEW_ID: &str = "restfulbox";
const SEARCH_CATEGORY_APIS: &str = "apis";
const MAX_SCAN_FILES: u32 = 20000;
const SCAN_BATCH_MAX_FILES: usize = 200;
const SCAN_BATCH_MAX_BYTES: usize = 1_500_000;
const SYNC_SCAN_MAX_FILES: usize = 350;
const MAX_INCREMENTAL_FILES: usize = 20;

struct ActiveScan {
    scanner: scanner::IncrementalScan,
    started: std::time::Instant,
}

#[derive(Default)]
pub struct RestfulBox {
    scans: HashMap<String, ProjectScanResult>,
    last_generations: HashMap<String, u64>,
    active_scans: HashMap<String, ActiveScan>,
    pending_select_id: Option<String>,
    last_response_export: Option<CachedResponseExport>,
    last_denied_https_host: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitPayload {
    op: &'static str,
    project_root: String,
    project_name: String,
    default_base_url: String,
    custom_host: String,
    scan: ProjectScanResult,
    saved_state: Option<Value>,
    pending_select_id: Option<String>,
}

impl RestfulBox {
    fn active_project(&self, ctx: &Invocation) -> Option<Project> {
        ctx.project()
            .or_else(host::invoking_project)
            .or_else(|| host::projects().ok().and_then(|mut v| v.pop()))
    }

    fn default_base_url() -> String {
        host::setting_string("baseUrl")
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "http://localhost:8080".into())
    }

    fn custom_host() -> String {
        host::setting_string("customHost")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }

    fn exclude_tests() -> bool {
        host::setting_bool("excludeTests").unwrap_or(true)
    }

    fn request_timeout_ms() -> u32 {
        host::setting_number("requestTimeoutMs")
            .map(|n| n.clamp(1000.0, 120_000.0) as u32)
            .unwrap_or(60_000)
    }

    fn project_name_of(root: &str) -> String {
        root.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("project")
            .to_owned()
    }

    fn build_incremental_scan(project: &Project, root: &str, generation: u64) -> scanner::IncrementalScan {
        let project_name = Self::project_name_of(root);
        let exclude_tests = Self::exclude_tests();

        let mut cfg_paths = Vec::new();
        for glob in [
            "**/pom.xml",
            "**/build.gradle",
            "**/build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
            "**/application*.yml",
            "**/application*.yaml",
            "**/application*.properties",
            "**/bootstrap*.yml",
            "**/bootstrap*.properties",
        ] {
            if let Ok(found) = project.find_files(glob, MAX_SCAN_FILES) {
                cfg_paths.extend(found);
            }
        }
        cfg_paths.sort();
        cfg_paths.dedup();
        cfg_paths.retain(|p| !scanner::config::is_ignored_path(p, root, true));

        let mut config_files = Vec::with_capacity(cfg_paths.len());
        for p in cfg_paths {
            if let Ok(text) = project.read_file(&p) {
                config_files.push((p, text));
            }
        }

        let mut source_paths = Vec::new();
        for glob in ["**/*.java", "**/*.kt"] {
            if let Ok(found) = project.find_files(glob, MAX_SCAN_FILES) {
                source_paths.extend(found);
            }
        }
        source_paths.sort();
        source_paths.dedup();
        source_paths.retain(|p| {
            scanner::config::is_source_file(p) && !scanner::config::is_ignored_path(p, root, exclude_tests)
        });

        scanner::IncrementalScan::new(
            root,
            &project_name,
            &Self::default_base_url(),
            generation,
            &config_files,
            source_paths,
        )
    }

    fn try_cached_scan(&mut self, root: &str, generation: u64, force: bool) -> Option<ProjectScanResult> {
        if force {
            return None;
        }
        if let Some(cached) = self.scans.get(root)
            && self.last_generations.get(root).copied() == Some(generation)
        {
            return Some(cached.clone());
        }
        if !self.scans.contains_key(root)
            && let Some((cached_gen, cached)) = Self::load_scan_cache(root)
            && cached_gen == generation
        {
            self.scans.insert(root.to_owned(), cached.clone());
            self.last_generations.insert(root.to_owned(), generation);
            return Some(cached);
        }
        None
    }

    fn commit_scan_result(&mut self, root: &str, generation: u64, result: ProjectScanResult) -> ProjectScanResult {
        Self::save_scan_cache(root, generation, &result);
        self.scans.insert(root.to_owned(), result.clone());
        self.last_generations.insert(root.to_owned(), generation);
        result
    }

    fn get_or_scan(&mut self, project: &Project, force: bool) -> Result<ProjectScanResult, Error> {
        let root = project.root()?;
        let generation = project.generation().unwrap_or(0);
        if let Some(cached) = self.try_cached_scan(&root, generation, force) {
            return Ok(cached);
        }
        // When a non-forced caller (e.g. search / export) asks while we already have an
        // in-memory scan for a huge repo, reuse it instead of blowing the fuel budget.
        if !force && let Some(stale) = self.scans.get(&root) {
            return Ok(stale.clone());
        }

        let start = std::time::Instant::now();
        let mut session = Self::build_incremental_scan(project, &root, generation);
        if session.source_paths.len() <= SYNC_SCAN_MAX_FILES {
            session.scan_batch(
                |p| project.read_file(p).ok(),
                usize::MAX,
                usize::MAX,
            );
            let result = session.finish(start.elapsed().as_millis() as u64);
            return Ok(self.commit_scan_result(&root, generation, result));
        }

        // Large project fallback for synchronous callers (search / command):
        // scan only the first fuel-safe batch (prioritized by Controller/Client/Api names)
        // without caching the partial result so the WebView can still complete a full scan.
        session.scan_batch(
            |p| project.read_file(p).ok(),
            SCAN_BATCH_MAX_FILES,
            SCAN_BATCH_MAX_BYTES,
        );
        let result = session.finish(start.elapsed().as_millis() as u64);
        Ok(result)
    }

    fn start_or_step_view_scan(&mut self, project: &Project, force: bool) -> Result<(), Error> {
        let root = project.root()?;
        let generation = project.generation().unwrap_or(0);
        if let Some(cached) = self.try_cached_scan(&root, generation, force) {
            self.active_scans.remove(&root);
            return self.post_init_with_scan(cached);
        }
        if force {
            self.active_scans.remove(&root);
        }
        if !self.active_scans.contains_key(&root) {
            let session = Self::build_incremental_scan(project, &root, generation);
            self.active_scans.insert(
                root.clone(),
                ActiveScan {
                    scanner: session,
                    started: std::time::Instant::now(),
                },
            );
        }
        self.step_active_scan(project)
    }

    fn step_active_scan(&mut self, project: &Project) -> Result<(), Error> {
        let root = project.root()?;
        let Some(active) = self.active_scans.get_mut(&root) else {
            return self.start_or_step_view_scan(project, false);
        };
        let (scanned, total, endpoints_found, done) = active.scanner.scan_batch(
            |p| project.read_file(p).ok(),
            SCAN_BATCH_MAX_FILES,
            SCAN_BATCH_MAX_BYTES,
        );
        let project_name = active.scanner.project_name.clone();
        if done {
            let finished = self.active_scans.remove(&root).unwrap();
            let scan_gen = finished.scanner.generation;
            let result = finished.scanner.finish(finished.started.elapsed().as_millis() as u64);
            let committed = self.commit_scan_result(&root, scan_gen, result);
            return self.post_init_with_scan(committed);
        }
        let progress = json!({
            "op": "scanProgress",
            "projectRoot": root,
            "projectName": project_name,
            "scanned": scanned,
            "total": total,
            "endpointsFound": endpoints_found,
        });
        if let Ok(msg) = serde_json::to_string(&progress) {
            let _ = host::post_view_message(VIEW_ID, &msg);
        }
        Ok(())
    }

    fn scan_cache_key(root: &str) -> String {
        format!("restfulbox:scan:v5:{root}")
    }

    fn load_scan_cache(root: &str) -> Option<(u64, ProjectScanResult)> {
        let raw = host::storage::get(&Self::scan_cache_key(root)).ok().flatten()?;
        serde_json::from_str(&raw).ok()
    }

    fn save_scan_cache(root: &str, generation: u64, scan: &ProjectScanResult) {
        if let Ok(raw) = serde_json::to_string(&(generation, scan)) {
            let _ = host::storage::set(&Self::scan_cache_key(root), &raw);
        }
    }

    fn storage_key(root: &str) -> String {
        format!("restfulbox:ui:{root}")
    }

    fn load_saved_state(root: &str) -> Option<Value> {
        let raw = host::storage::get(&Self::storage_key(root)).ok().flatten()?;
        serde_json::from_str(&raw).ok()
    }

    fn save_ui_state(root: &str, state: &Value) {
        if let Ok(raw) = serde_json::to_string(state) {
            let _ = host::storage::set(&Self::storage_key(root), &raw);
        }
    }

    fn post_init_with_scan(&self, scan: ProjectScanResult) -> Result<(), Error> {
        let saved_state = Self::load_saved_state(&scan.project_root);
        let payload = InitPayload {
            op: "init",
            project_root: scan.project_root.clone(),
            project_name: scan.project_name.clone(),
            default_base_url: scan.default_base_url.clone(),
            custom_host: Self::custom_host(),
            scan,
            saved_state,
            pending_select_id: self.pending_select_id.clone(),
        };
        let json = serde_json::to_string(&payload).map_err(|e| Error::Failed(e.to_string()))?;
        let _ = host::post_view_message(VIEW_ID, &json);
        Ok(())
    }

    fn post_init(&mut self, project: &Project, force: bool) -> Result<(), Error> {
        self.start_or_step_view_scan(project, force)
    }

    fn is_config_or_build_file(path: &str) -> bool {
        let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
        fname == "pom.xml"
            || fname == "build.gradle"
            || fname == "build.gradle.kts"
            || fname == "settings.gradle"
            || fname == "settings.gradle.kts"
            || ((fname.starts_with("application") || fname.starts_with("bootstrap"))
                && (fname.ends_with(".yml")
                    || fname.ends_with(".yaml")
                    || fname.ends_with(".properties")))
    }

    fn apply_incremental_file_updates(
        &mut self,
        project: &Project,
        root: &str,
        changed_paths: &[String],
        removed_paths: &[String],
    ) -> bool {
        let Some(existing) = self.scans.get_mut(root) else {
            return false;
        };
        let exclude_tests = Self::exclude_tests();
        let default_base_url = existing.default_base_url.clone();
        let project_name = existing.project_name.clone();
        let mut touched_any = false;

        for rp in removed_paths {
            let before = existing.endpoints.len();
            existing.endpoints.retain(|ep| !Self::same_file(ep, rp));
            if existing.endpoints.len() != before {
                touched_any = true;
            }
        }

        for cp in changed_paths {
            if !scanner::config::is_source_file(cp) || scanner::config::is_ignored_path(cp, root, exclude_tests) {
                continue;
            }
            let prev_module_and_url = existing
                .endpoints
                .iter()
                .find(|ep| Self::same_file(ep, cp))
                .map(|ep| (ep.module.clone(), ep.base_url.clone()));
            let before = existing.endpoints.len();
            existing.endpoints.retain(|ep| !Self::same_file(ep, cp));
            if existing.endpoints.len() != before {
                touched_any = true;
            }

            if let Ok(text) = project.read_file(cp) {
                let (mod_override, base_url) = prev_module_and_url.unwrap_or_else(|| {
                    (String::new(), default_base_url.clone())
                });
                let mut parsed = scanner::scan_single_file_endpoints(
                    cp,
                    root,
                    &project_name,
                    &base_url,
                    &text,
                    |stem| {
                        let mut found_texts = Vec::new();
                        for ext in ["java", "kt"] {
                            let pat = format!("**/{stem}.{ext}");
                            if let Ok(paths) = project.find_files(&pat, 4) {
                                for p in paths {
                                    if !scanner::config::is_ignored_path(&p, root, exclude_tests)
                                        && let Ok(src) = project.read_file(&p)
                                    {
                                        found_texts.push(src);
                                    }
                                }
                            }
                        }
                        found_texts
                    },
                );
                if !mod_override.is_empty() {
                    for ep in &mut parsed {
                        ep.module = mod_override.clone();
                        ep.id = format!(
                            "{}:{}:{}:{}:{}:{}",
                            ep.module, ep.controller, ep.method_name, ep.http_method, ep.path, ep.line
                        );
                    }
                }
                if !parsed.is_empty() {
                    touched_any = true;
                    existing.endpoints.append(&mut parsed);
                }
            }
        }

        if touched_any {
            existing.endpoints.sort_by(|a, b| {
                a.module
                    .cmp(&b.module)
                    .then_with(|| a.controller.cmp(&b.controller))
                    .then_with(|| a.line.cmp(&b.line))
                    .then_with(|| a.path.cmp(&b.path))
            });
            let generation = project.generation().unwrap_or(0);
            let snapshot = existing.clone();
            Self::save_scan_cache(root, generation, &snapshot);
            self.last_generations.insert(root.to_owned(), generation);
            let _ = self.post_init_with_scan(snapshot);
        }
        true
    }

    fn same_file(ep: &ApiEndpoint, path: &str) -> bool {
        let norm_ep = ep.file_path.replace('\\', "/");
        let norm_rel = ep.rel_path.replace('\\', "/");
        let norm_in = path.replace('\\', "/");
        norm_ep == norm_in
            || norm_rel == norm_in
            || norm_ep.ends_with(&format!("/{norm_in}"))
            || norm_in.ends_with(&format!("/{norm_rel}"))
    }

    fn find_endpoint_at_caret(endpoints: &[ApiEndpoint], editor_path: &str, caret_line: u32) -> Option<ApiEndpoint> {
        let mut best: Option<&ApiEndpoint> = None;
        for ep in endpoints {
            if Self::same_file(ep, editor_path) && ep.line <= caret_line + 1 {
                if best.is_none_or(|b| ep.line >= b.line) {
                    best = Some(ep);
                }
            }
        }
        best.cloned()
            .or_else(|| endpoints.iter().find(|e| Self::same_file(e, editor_path)).cloned())
    }

    fn find_endpoint_from_gutter_arg(endpoints: &[ApiEndpoint], arg: &str) -> Option<ApiEndpoint> {
        let v: Value = serde_json::from_str(arg).ok()?;
        let path = v.get("path").and_then(Value::as_str)?;
        let line = v.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
        let http_method = v.get("httpMethod").and_then(Value::as_str);
        let ep_path = v.get("endpointPath").and_then(Value::as_str);

        if let Some(exact) = endpoints.iter().find(|e| Self::same_file(e, path) && e.line == line) {
            return Some(exact.clone());
        }
        if let (Some(hm), Some(ep_p)) = (http_method, ep_path)
            && let Some(by_route) = endpoints
                .iter()
                .find(|e| Self::same_file(e, path) && e.http_method == hm && e.path == ep_p)
        {
            return Some(by_route.clone());
        }
        Self::find_endpoint_at_caret(endpoints, path, line)
    }

    fn collect_https_host_candidates(&self, ctx: &Invocation) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut push_unique = |host: String, desc: String| {
            if !out.iter().any(|(h, _)| h == &host) {
                out.push((host, desc));
            }
        };

        if let Some(denied) = &self.last_denied_https_host {
            push_unique(denied.clone(), "刚才被拦截的域名".into());
        }

        if let Some(proj) = self.active_project(ctx)
            && let Ok(root) = proj.root()
            && let Some(saved) = Self::load_saved_state(&root)
            && let Some(envs) = saved.get("environments").and_then(Value::as_array)
        {
            for env in envs {
                let env_name = env.get("name").and_then(Value::as_str).unwrap_or("环境");
                if let Some(base_url) = env.get("baseUrl").and_then(Value::as_str)
                    && let Some(host) = http_client::extract_https_host(base_url)
                {
                    push_unique(host, format!("来自环境：{env_name}"));
                }
                if let Some(mod_urls) = env.get("moduleBaseUrls").and_then(Value::as_object) {
                    for (mod_name, url_val) in mod_urls {
                        if let Some(url_str) = url_val.as_str()
                            && let Some(host) = http_client::extract_https_host(url_str)
                        {
                            push_unique(host, format!("来自环境：{env_name} ({mod_name})"));
                        }
                    }
                }
            }
        }

        out
    }

    fn run_authorize_host(&mut self, ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let chosen_host = if let Some(raw) = arg.and_then(http_client::extract_https_host) {
            raw
        } else {
            let candidates = self.collect_https_host_candidates(ctx);
            let selected = if candidates.is_empty() {
                Some("__custom__".to_owned())
            } else {
                let mut items: Vec<PickItem> = candidates
                    .into_iter()
                    .map(|(h, desc)| PickItem::new(&h, &h).description(&desc))
                    .collect();
                items.push(
                    PickItem::new("__custom__", "手动输入其他 HTTPS 域名...")
                        .description("例如 api.example.com 或 https://api.example.com"),
                );
                host::pick("选择要授权的 HTTPS 域名（将触发 OpenIDEA 官方权限弹窗）", &items)?
            };

            let Some(choice) = selected else {
                return Ok(None);
            };
            if choice == "__custom__" {
                let Some(raw) = host::input("输入要授权的 HTTPS 域名或 URL", None)? else {
                    return Ok(None);
                };
                http_client::extract_https_host(&raw)
                    .ok_or_else(|| Error::Invalid("请输入有效的非本机 HTTPS 域名（如 api.example.com）".into()))?
            } else {
                choice
            }
        };

        let probe_url = format!("https://{chosen_host}/");
        let _task = host::begin_task(&format!("RestfulBox: 授权 {chosen_host}"), true);
        let probe = HttpRequest {
            method: "HEAD".into(),
            url: probe_url,
            headers: vec![],
            body: None,
            timeout_ms: Some(10_000),
        };
        match host::fetch(&probe) {
            Ok(_) => {
                if self.last_denied_https_host.as_deref() == Some(chosen_host.as_str()) {
                    self.last_denied_https_host = None;
                }
                let msg = format!("域名 {chosen_host} 已授权，现在可在 RestfulBox 面板中直接发请求。");
                host::notify(NotificationLevel::Info, "RestfulBox", &msg);
                Ok(Some(msg))
            }
            Err(Error::Denied(cap)) => {
                let msg = format!(
                    "未能授权 {chosen_host} ({cap})：请确认插件权限已勾选 net:ask，并在弹窗中点击「始终允许」。"
                );
                host::notify(NotificationLevel::Warning, "RestfulBox", &msg);
                Ok(Some(msg))
            }
            Err(Error::Cancelled) => Ok(None),
            Err(err) => {
                if self.last_denied_https_host.as_deref() == Some(chosen_host.as_str()) {
                    self.last_denied_https_host = None;
                }
                let msg = format!(
                    "已触发 {chosen_host} 授权流程（探测返回：{err}）。若已在弹窗中允许，现在可直接发请求。"
                );
                host::notify(NotificationLevel::Info, "RestfulBox", &msg);
                Ok(Some(msg))
            }
        }
    }
}

impl Plugin for RestfulBox {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        let opts = SubscriptionOptions::new([
            "**/*.java",
            "**/*.kt",
            "**/pom.xml",
            "**/application*.yml",
            "**/application*.yaml",
            "**/application*.properties",
        ])
        .with_debounce_ms(800);
        let _ = host::subscribe_paths_with_options(EventKind::FilesChanged.name(), &opts);
        let _ = host::subscribe(EventKind::FileSaved);
        let _ = host::subscribe(EventKind::SettingsChanged);
        let _ = host::subscribe(EventKind::ProjectClosed);
        Ok(())
    }

    fn run_command(&mut self, id: &str, ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "open-panel" => {
                host::reveal_view(VIEW_ID)?;
                if let Some(proj) = self.active_project(ctx) {
                    let _ = self.post_init(&proj, false);
                }
                Ok(None)
            }
            "refresh" => {
                let proj = self.active_project(ctx).ok_or_else(|| Error::NotFound("当前没有打开的项目".into()))?;
                let _ = host::reveal_view(VIEW_ID);
                self.start_or_step_view_scan(&proj, true)?;
                if let Ok(root) = proj.root()
                    && let Some(scan) = self.scans.get(&root)
                    && !self.active_scans.contains_key(&root)
                {
                    return Ok(Some(format!("RestfulBox 已刷新：共发现 {} 个接口", scan.endpoints.len())));
                }
                Ok(Some("RestfulBox 正在分批扫描接口…".into()))
            }
            "open-current-method" => {
                let proj = self.active_project(ctx).ok_or_else(|| Error::NotFound("当前没有打开的项目".into()))?;
                let root = proj.root()?;
                let generation = proj.generation().unwrap_or(0);
                let cached = self.try_cached_scan(&root, generation, false).or_else(|| self.scans.get(&root).cloned());
                let mut ep = cached.as_ref().and_then(|scan| {
                    arg.and_then(|raw| Self::find_endpoint_from_gutter_arg(&scan.endpoints, raw)).or_else(|| {
                        ctx.editor().and_then(|editor| {
                            let line = editor.selections().ok()?.first().map_or(0, |r| r.start.line);
                            Self::find_endpoint_at_caret(&scan.endpoints, &editor.path(), line)
                        })
                    })
                });

                // If not yet in full cache (e.g. large repo cold start or newly edited method),
                // parse ONLY the current file rather than triggering a full project rescan.
                if ep.is_none()
                    && let Some(editor) = ctx.editor()
                {
                    let ed_path = editor.path();
                    if let Ok(text) = proj.read_file(&ed_path) {
                        let line = editor.selections().ok().and_then(|s| s.first().map(|r| r.start.line)).unwrap_or(0);
                        let local_eps = scanner::parse_document_endpoints(&ed_path, &text);
                        ep = arg
                            .and_then(|raw| Self::find_endpoint_from_gutter_arg(&local_eps, raw))
                            .or_else(|| Self::find_endpoint_at_caret(&local_eps, &ed_path, line));
                    }
                }
                if ep.is_none() && cached.is_none() {
                    let scan = self.get_or_scan(&proj, false)?;
                    ep = arg.and_then(|raw| Self::find_endpoint_from_gutter_arg(&scan.endpoints, raw));
                    if ep.is_none()
                        && let Some(editor) = ctx.editor()
                    {
                        let line = editor.selections()?.first().map_or(0, |r| r.start.line);
                        ep = Self::find_endpoint_at_caret(&scan.endpoints, &editor.path(), line);
                    }
                }
                let ep = ep.ok_or_else(|| Error::NotFound("当前光标位置未识别到接口方法".into()))?;

                self.pending_select_id = Some(ep.id.clone());
                host::reveal_view(VIEW_ID)?;
                let msg = json!({
                    "op": "selectEndpoint",
                    "endpointId": ep.id,
                    "filePath": ep.file_path,
                    "line": ep.line,
                    "httpMethod": ep.http_method,
                    "path": ep.path,
                })
                .to_string();
                let _ = host::post_view_message(VIEW_ID, &msg);
                Ok(None)
            }
            "copy-url" => {
                let editor = ctx.editor().ok_or_else(|| Error::Invalid("当前没有打开的编辑器".into()))?;
                let proj = self.active_project(ctx).ok_or_else(|| Error::NotFound("当前没有打开的项目".into()))?;
                let line = editor.selections()?.first().map_or(0, |r| r.start.line);
                let ep = self
                    .get_or_scan(&proj, false)
                    .ok()
                    .and_then(|scan| Self::find_endpoint_at_caret(&scan.endpoints, &editor.path(), line))
                    .or_else(|| {
                        let ed_path = editor.path();
                        let text = proj.read_file(&ed_path).ok()?;
                        let local_eps = scanner::parse_document_endpoints(&ed_path, &text);
                        Self::find_endpoint_at_caret(&local_eps, &ed_path, line)
                    })
                    .ok_or_else(|| Error::NotFound("当前光标位置未识别到接口方法".into()))?;
                let url = format!("{}{}", ep.base_url.trim_end_matches('/'), ep.path);
                host::copy_to_clipboard(&url)?;
                host::notify(NotificationLevel::Info, "RestfulBox", &format!("已复制 URL: {url}"));
                Ok(None)
            }
            "authorize-host" => self.run_authorize_host(ctx, arg),
            _ => Err(Error::NotFound(format!("unknown command: {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let mut need_full_rescan = false;
        let mut changed_paths: Vec<String> = Vec::new();
        let mut removed_paths: Vec<String> = Vec::new();

        for ev in events {
            match ev {
                Event::FilesChanged(batch) => {
                    for p in &batch.created {
                        if Self::is_config_or_build_file(p) {
                            need_full_rescan = true;
                        } else {
                            changed_paths.push(p.clone());
                        }
                    }
                    for p in &batch.modified {
                        if Self::is_config_or_build_file(p) {
                            need_full_rescan = true;
                        } else {
                            changed_paths.push(p.clone());
                        }
                    }
                    for p in &batch.removed {
                        if Self::is_config_or_build_file(p) {
                            need_full_rescan = true;
                        } else {
                            removed_paths.push(p.clone());
                        }
                    }
                }
                Event::FileSaved(path) => {
                    if Self::is_config_or_build_file(path) {
                        need_full_rescan = true;
                    } else {
                        changed_paths.push(path.clone());
                    }
                }
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    need_full_rescan = true;
                }
                Event::ProjectClosed(root) => {
                    self.scans.remove(root);
                    self.last_generations.remove(root);
                    self.active_scans.remove(root);
                }
                _ => {}
            }
        }

        let Some(proj) = self.active_project(ctx) else {
            return;
        };
        let Ok(root) = proj.root() else {
            return;
        };
        if self.active_scans.contains_key(&root) {
            // A batched scan is already running; don't compete with it inside handle_events.
            return;
        }

        changed_paths.sort();
        changed_paths.dedup();
        removed_paths.sort();
        removed_paths.dedup();

        let total_delta = changed_paths.len() + removed_paths.len();
        if !need_full_rescan
            && total_delta > 0
            && total_delta <= MAX_INCREMENTAL_FILES
            && self.apply_incremental_file_updates(&proj, &root, &changed_paths, &removed_paths)
        {
            return;
        }

        if need_full_rescan || total_delta > MAX_INCREMENTAL_FILES {
            self.last_generations.remove(&root);
            self.active_scans.remove(&root);
            // Ask the WebView to drive a safe batched rescan instead of running a huge scan
            // synchronously inside handle_events (which would trip the 5B fuel limit).
            let _ = host::post_view_message(VIEW_ID, r#"{"op":"rescanNeeded"}"#);
        }
    }
}

impl Views for RestfulBox {
    fn render(&mut self, view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        if view != VIEW_ID {
            return Err(Error::NotFound(view.into()));
        }
        Ok(View::message("RestfulBox"))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != VIEW_ID {
            return Err(Error::NotFound(view.into()));
        }
        let ViewEvent::Message(raw) = event else {
            return Ok(());
        };
        let v: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        let op = v.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "ready" => {
                if let Some(proj) = self.active_project(ctx) {
                    self.start_or_step_view_scan(&proj, false)?;
                    if let Ok(root) = proj.root() && !self.active_scans.contains_key(&root) {
                        self.pending_select_id = None;
                    }
                }
            }
            "refresh" => {
                if let Some(proj) = self.active_project(ctx) {
                    self.start_or_step_view_scan(&proj, true)?;
                }
            }
            "scanNext" => {
                if let Some(proj) = self.active_project(ctx) {
                    self.step_active_scan(&proj)?;
                    if let Ok(root) = proj.root() && !self.active_scans.contains_key(&root) {
                        self.pending_select_id = None;
                    }
                }
            }
            "openLocation" => {
                if let Some(path) = v.get("path").and_then(Value::as_str) {
                    let line = v.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let col = v.get("column").and_then(Value::as_u64).unwrap_or(0) as u32;
                    host::open_location(path, line, col)?;
                }
            }
            "sendRequest" => {
                if let Ok(req) = serde_json::from_value::<ProxyRequest>(v) {
                    let (mut resp, cached_export) =
                        http_client::execute_request(req, Self::request_timeout_ms());
                    if let Some(denied_host) = &resp.denied_https_host {
                        self.last_denied_https_host = Some(denied_host.clone());
                    }
                    self.last_response_export = cached_export;
                    if let Ok(msg) = serde_json::to_string(&resp)
                        && host::post_view_message(VIEW_ID, &msg).is_err()
                    {
                        // Fallback if JSON-escaped body exceeded OpenIDEA's 8 MiB view message cap.
                        let mut limit = resp.body.len().min(512 * 1024);
                        while limit > 0 && !resp.body.is_char_boundary(limit) {
                            limit -= 1;
                        }
                        resp.body.truncate(limit);
                        resp.truncated = true;
                        resp.body.push_str(
                            "\n\n/* [RestfulBox] 响应消息转义后超过面板传输上限，已自动裁剪展示前 512 KiB。可点击上方「导出完整响应」保存到本地。 */",
                        );
                        if let Ok(smaller) = serde_json::to_string(&resp) {
                            let _ = host::post_view_message(VIEW_ID, &smaller);
                        }
                    }
                }
            }
            "exportResponseChunk" => {
                let seq = v.get("seq").and_then(Value::as_u64).unwrap_or(0);
                let offset = v.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let payload = match &self.last_response_export {
                    Some(cached) if seq == 0 || cached.seq == seq => {
                        let total = cached.bytes.len();
                        let start = offset.min(total);
                        let end = (start + EXPORT_CHUNK_BYTES).min(total);
                        let chunk_b64 = http_client::encode_base64(&cached.bytes[start..end]);
                        json!({
                            "op": "responseExportChunk",
                            "ok": true,
                            "seq": cached.seq,
                            "offset": start,
                            "nextOffset": end,
                            "totalBytes": total,
                            "done": end >= total,
                            "complete": cached.complete,
                            "filename": cached.filename,
                            "chunkBase64": chunk_b64,
                        })
                    }
                    _ => json!({
                        "op": "responseExportChunk",
                        "ok": false,
                        "seq": seq,
                        "error": "当前响应缓存已失效或已被新请求覆盖，请重新发送后再导出。",
                    }),
                };
                if let Ok(msg) = serde_json::to_string(&payload) {
                    let _ = host::post_view_message(VIEW_ID, &msg);
                }
            }
            "saveState" => {
                if let (Some(root), Some(state)) = (
                    v.get("projectRoot").and_then(Value::as_str),
                    v.get("state"),
                ) {
                    Self::save_ui_state(root, state);
                }
            }
            "openSettings" => {
                let _ = host::open_settings(None);
            }
            "openPermissions" => {
                let _ = host::open_permissions();
            }
            "clearPendingSelect" => {
                self.pending_select_id = None;
            }
            "exportApis" => {
                if let Some(proj) = self.active_project(ctx)
                    && let Ok(scan) = self.get_or_scan(&proj, false)
                    && let Some(opts_val) = v.get("options")
                    && let Ok(opts) = serde_json::from_value::<ExportOptions>(opts_val.clone())
                {
                    let copy_only = v.get("copyOnly").and_then(Value::as_bool).unwrap_or(false);
                    let payload = match export_endpoints(&scan.endpoints, &opts) {
                        Ok(out) => json!({
                            "op": "exportResult",
                            "ok": true,
                            "copyOnly": copy_only,
                            "filename": out.filename,
                            "content": out.content,
                            "exportedCount": out.exported_count,
                        }),
                        Err(err) => json!({
                            "op": "exportResult",
                            "ok": false,
                            "copyOnly": copy_only,
                            "exportedCount": 0,
                            "error": err,
                        }),
                    };
                    if let Ok(msg) = serde_json::to_string(&payload) {
                        let _ = host::post_view_message(VIEW_ID, &msg);
                    }
                }
            }
            "syncApis" => {
                if let Some(proj) = self.active_project(ctx)
                    && let Ok(scan) = self.get_or_scan(&proj, false)
                    && let Some(req_val) = v.get("config")
                    && let Ok(req) = serde_json::from_value::<SyncRequest>(req_val.clone())
                {
                    let project_name = v
                        .get("projectName")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&scan.project_name);
                    let _task = host::begin_task("RestfulBox: 同步接口文档", true);
                    let resp = execute_sync(
                        &scan.endpoints,
                        project_name,
                        &req,
                        Self::request_timeout_ms(),
                    );
                    if let Ok(msg) = serde_json::to_string(&resp) {
                        let _ = host::post_view_message(VIEW_ID, &msg);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl SearchProvider for RestfulBox {
    fn search(&mut self, category: &str, query: &str, limit: u32, ctx: &Invocation) -> Result<SearchPage, Error> {
        if category != SEARCH_CATEGORY_APIS {
            return Ok(SearchPage::default());
        }
        let Some(proj) = self.active_project(ctx) else {
            return Ok(SearchPage::default());
        };
        let scan = self.get_or_scan(&proj, false)?;
        Ok(search::search_endpoints(&scan.endpoints, query, limit as usize))
    }
}

impl LanguageFeatures for RestfulBox {
    fn gutter_actions(&mut self, doc: &ProviderDoc) -> Vec<GutterAction> {
        let eps = scanner::parse_document_endpoints(&doc.path, &doc.text);
        let mut seen_lines = Vec::new();
        eps.into_iter()
            .filter(|ep| {
                if seen_lines.contains(&ep.line) {
                    false
                } else {
                    seen_lines.push(ep.line);
                    true
                }
            })
            .map(|ep| {
                let tooltip = if ep.summary.is_empty() {
                    format!("单击跳转到 RestfulBox 接口树: [{}] {}", ep.http_method, ep.path)
                } else {
                    format!(
                        "单击跳转到 RestfulBox 接口树: [{}] {} ({})",
                        ep.http_method, ep.path, ep.summary
                    )
                };
                let arg = json!({
                    "path": doc.path,
                    "line": ep.line,
                    "httpMethod": ep.http_method,
                    "endpointPath": ep.path,
                })
                .to_string();
                GutterAction {
                    line: ep.line,
                    icon: Some("icons/gutter-send.svg".into()),
                    tooltip,
                    command: "open-current-method".into(),
                    argument: Some(arg),
                }
            })
            .collect()
    }
}

register_plugin!(RestfulBox, views, search, language_features);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn search_works_with_mock_host() {
        let host = MockHost::install();
        host.set_project_root(Some("/proj"));
        host.add_file(
            "/proj/pom.xml",
            "<project><artifactId>ruoyi-modules-openapi</artifactId></project>",
        );
        host.add_file(
            "/proj/src/main/java/com/demo/TokenController.java",
            r#"
package com.demo;
@RestController
@RequestMapping("/external/heatstation/users")
public class TokenController {
    /**
     * 接收取 Token 请求，转给目标系统
     */
    @PostMapping("/getTargetSystemToken")
    public String getTargetSystemToken(@RequestBody TokenDto dto) { return "ok"; }
}
"#,
        );
        host.add_file(
            "/proj/src/main/java/com/demo/TokenDto.java",
            "package com.demo;\npublic class TokenDto { private String appId; }\n",
        );

        let mut plugin = RestfulBox::default();
        let page = plugin
            .search(SEARCH_CATEGORY_APIS, "getTargetSystemToken", 20, &host.invocation())
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(page.items[0].title.contains("接收取 Token 请求，转给目标系统"));
        assert!(page.items[0].title.contains("/external/heatstation/users/getTargetSystemToken"));
        assert!(page.items[0].description.as_deref().unwrap().contains("ruoyi-modules-openapi"));
    }

    #[test]
    fn gutter_actions_jump_to_matching_endpoint() {
        let host = MockHost::install();
        host.set_project_root(Some("/proj"));
        host.add_file("/proj/pom.xml", "<project><artifactId>ruoyi-csm</artifactId></project>");
        let ctrl_src = r#"package com.ruoyi.csm.controller;
@RestController
@RequestMapping("/system/callBlacklistSet")
public class CallBlacklistSetController {
    @Operation(summary = "分页查询列表")
    @GetMapping("/page")
    public String page() { return "ok"; }

    @Operation(summary = "详情")
    @GetMapping("/{id}")
    public String detail() { return "ok"; }
}
"#;
        host.add_file("/proj/src/main/java/com/ruoyi/csm/controller/CallBlacklistSetController.java", ctrl_src);

        let mut plugin = RestfulBox::default();
        let doc = ProviderDoc {
            path: "/proj/src/main/java/com/ruoyi/csm/controller/CallBlacklistSetController.java".into(),
            language: "java".into(),
            version: 1,
            text: ctrl_src.into(),
        };
        let actions = plugin.gutter_actions(&doc);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].command, "open-current-method");
        assert!(actions[0].tooltip.contains("/system/callBlacklistSet/page"));
        assert_eq!(actions[0].icon.as_deref(), Some("icons/gutter-send.svg"));

        plugin
            .run_command("open-current-method", &host.invocation(), actions[1].argument.as_deref())
            .unwrap();
        assert!(
            plugin
                .pending_select_id
                .as_deref()
                .is_some_and(|id| id.contains("/system/callBlacklistSet/{id}")),
            "unexpected pending_select_id: {:?}",
            plugin.pending_select_id
        );
    }

    fn resolve_openapi_operation_url(doc: &Value, path_key: &str, method: &str) -> String {
        let op = &doc["paths"][path_key][method];
        let server_url = op["servers"][0]["url"]
            .as_str()
            .or_else(|| doc["servers"][0]["url"].as_str())
            .unwrap_or("");
        format!("{}{}", server_url.trim_end_matches('/'), path_key)
    }

    #[test]
    fn public_export_and_sync_reject_two_module_same_route_collisions() {
        let host = MockHost::install();
        let fetched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fetched_flag = fetched.clone();
        host.on_fetch(move |_| {
            fetched_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(openidea_plugin::HttpResponse {
                status: 200,
                headers: vec![],
                body: b"{}".to_vec(),
            })
        });

        host.set_project_root(Some("/multi"));
        host.add_file(
            "/multi/pom.xml",
            "<project><modules><module>service-a</module><module>service-b</module></modules></project>",
        );
        host.add_file("/multi/service-a/pom.xml", "<project><artifactId>service-a</artifactId></project>");
        host.add_file("/multi/service-b/pom.xml", "<project><artifactId>service-b</artifactId></project>");
        host.add_file(
            "/multi/service-a/src/main/java/com/a/AController.java",
            "package com.a;\n@RestController\npublic class AController {\n    @GetMapping(\"/ping\")\n    public String pingA() { return \"a\"; }\n}\n",
        );
        host.add_file(
            "/multi/service-b/src/main/java/com/b/BController.java",
            "package com.b;\n@RestController\npublic class BController {\n    @GetMapping(\"/ping\")\n    public String pingB() { return \"b\"; }\n}\n",
        );

        let mut plugin = RestfulBox::default();
        let export_evt = json!({
            "op": "exportApis",
            "copyOnly": false,
            "options": {
                "target": "openapi",
                "projectName": "multi-demo",
                "filterNonHttp": true,
                "appendBaseUrl": false,
                "prefixOnly": false
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(export_evt.to_string()), &host.invocation())
            .unwrap();

        let msgs = host.view_messages();
        let last_export: Value = serde_json::from_str(&msgs.last().unwrap().1).unwrap();
        assert_eq!(last_export["op"], "exportResult");
        assert_eq!(last_export["ok"], false);
        assert_eq!(last_export["exportedCount"], 0);
        let err = last_export["error"].as_str().unwrap();
        assert!(err.contains("/ping"), "expected path in error: {err}");
        assert!(err.contains("AController#pingA") && err.contains("BController#pingB"), "expected both controllers in error: {err}");

        let sync_evt = json!({
            "op": "syncApis",
            "projectName": "multi-demo",
            "config": {
                "platform": "apifox",
                "serverUrl": "https://api.apifox.com",
                "projectId": "123",
                "token": "secret",
                "appendBaseUrl": false,
                "prefixOnly": false
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(sync_evt.to_string()), &host.invocation())
            .unwrap();

        assert!(!fetched.load(std::sync::atomic::Ordering::SeqCst), "sync must fail before sending HTTP request");
        let msgs = host.view_messages();
        let last_sync: Value = serde_json::from_str(&msgs.last().unwrap().1).unwrap();
        assert_eq!(last_sync["op"], "syncResult");
        assert_eq!(last_sync["ok"], false);
        assert_eq!(last_sync["syncedCount"], 0);
        assert!(last_sync["message"].as_str().unwrap().contains("/ping"));
    }

    #[test]
    fn public_export_preserves_distinct_service_prefixes_and_per_op_servers() {
        let host = MockHost::install();
        host.set_project_root(Some("/multi2"));
        host.add_file(
            "/multi2/pom.xml",
            "<project><modules><module>service-a</module><module>service-b</module></modules></project>",
        );
        host.add_file("/multi2/service-a/pom.xml", "<project><artifactId>service-a</artifactId></project>");
        host.add_file(
            "/multi2/service-a/src/main/resources/application.yml",
            "server:\n  port: 8081\n  servlet:\n    context-path: /service-a\n",
        );
        host.add_file(
            "/multi2/service-a/src/main/java/com/a/AController.java",
            "package com.a;\n@RestController\npublic class AController {\n    @GetMapping(\"/ping\")\n    public String pingA() { return \"a\"; }\n}\n",
        );
        host.add_file("/multi2/service-b/pom.xml", "<project><artifactId>service-b</artifactId></project>");
        host.add_file(
            "/multi2/service-b/src/main/resources/application.yml",
            "server:\n  port: 8082\n  servlet:\n    context-path: /service-b\n",
        );
        host.add_file(
            "/multi2/service-b/src/main/java/com/b/BController.java",
            "package com.b;\n@RestController\npublic class BController {\n    @GetMapping(\"/ping\")\n    public String pingB() { return \"b\"; }\n}\n",
        );

        let mut plugin = RestfulBox::default();
        let export_evt = json!({
            "op": "exportApis",
            "copyOnly": false,
            "options": {
                "target": "openapi",
                "projectName": "multi-prefix",
                "filterNonHttp": true,
                "appendBaseUrl": true,
                "prefixOnly": true
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(export_evt.to_string()), &host.invocation())
            .unwrap();

        let msgs = host.view_messages();
        let res: Value = serde_json::from_str(&msgs.last().unwrap().1).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["exportedCount"], 2);

        let doc: Value = serde_json::from_str(res["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            resolve_openapi_operation_url(&doc, "/service-a/ping", "get"),
            "http://localhost:8081/service-a/ping"
        );
        assert_eq!(
            resolve_openapi_operation_url(&doc, "/service-b/ping", "get"),
            "http://localhost:8082/service-b/ping"
        );
    }

    #[test]
    fn public_export_applies_context_prefix_once_under_prefix_only() {
        let host = MockHost::install();
        host.set_project_root(Some("/svc"));
        host.add_file("/svc/pom.xml", "<project><artifactId>svc</artifactId></project>");
        host.add_file(
            "/svc/src/main/resources/application.yml",
            "server:\n  port: 8081\n  servlet:\n    context-path: /api\n",
        );
        host.add_file(
            "/svc/src/main/java/com/demo/PingController.java",
            "package com.demo;\n@RestController\npublic class PingController {\n    @GetMapping(\"/ping\")\n    public String ping() { return \"ok\"; }\n}\n",
        );

        let mut plugin = RestfulBox::default();
        let evt_prefix = json!({
            "op": "exportApis",
            "copyOnly": false,
            "options": {
                "target": "openapi",
                "projectName": "svc",
                "filterNonHttp": true,
                "appendBaseUrl": true,
                "prefixOnly": true
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(evt_prefix.to_string()), &host.invocation())
            .unwrap();

        let msgs = host.view_messages();
        let res: Value = serde_json::from_str(&msgs.last().unwrap().1).unwrap();
        assert_eq!(res["ok"], true);
        let doc: Value = serde_json::from_str(res["content"].as_str().unwrap()).unwrap();
        assert_eq!(doc["openapi"], "3.0.3");
        assert_eq!(doc["servers"][0]["url"], "http://localhost:8081");
        assert!(doc["paths"]["/api/ping"]["get"].is_object());
        assert!(doc["paths"].get("/ping").is_none());
        assert_eq!(
            resolve_openapi_operation_url(&doc, "/api/ping", "get"),
            "http://localhost:8081/api/ping"
        );

        let evt_no_prefix = json!({
            "op": "exportApis",
            "copyOnly": false,
            "options": {
                "target": "openapi",
                "projectName": "svc",
                "filterNonHttp": true,
                "appendBaseUrl": false,
                "prefixOnly": false
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(evt_no_prefix.to_string()), &host.invocation())
            .unwrap();
        let msgs2 = host.view_messages();
        let res2: Value = serde_json::from_str(&msgs2.last().unwrap().1).unwrap();
        let doc2: Value = serde_json::from_str(res2["content"].as_str().unwrap()).unwrap();
        assert_eq!(doc2["servers"][0]["url"], "http://localhost:8081/api");
        assert!(doc2["paths"]["/ping"]["get"].is_object());
        assert_eq!(
            resolve_openapi_operation_url(&doc2, "/ping", "get"),
            "http://localhost:8081/api/ping"
        );

        let evt_env_prefix = json!({
            "op": "exportApis",
            "copyOnly": false,
            "options": {
                "target": "openapi",
                "projectName": "svc",
                "filterNonHttp": true,
                "appendBaseUrl": true,
                "prefixOnly": true,
                "includeEnvs": true,
                "environments": [
                    { "id": "dev", "name": "Dev", "baseUrl": "https://dev.example.com/api" }
                ]
            }
        });
        plugin
            .handle(VIEW_ID, ViewEvent::Message(evt_env_prefix.to_string()), &host.invocation())
            .unwrap();
        let msgs3 = host.view_messages();
        let res3: Value = serde_json::from_str(&msgs3.last().unwrap().1).unwrap();
        let doc3: Value = serde_json::from_str(res3["content"].as_str().unwrap()).unwrap();
        assert_eq!(doc3["servers"][0]["url"], "https://dev.example.com");
        assert_eq!(
            resolve_openapi_operation_url(&doc3, "/api/ping", "get"),
            "https://dev.example.com/api/ping"
        );
    }

    #[test]
    fn batched_scan_handles_large_repo_and_lazy_dtos() {
        let host = MockHost::install();
        host.set_project_root(Some("/big"));
        host.add_file("/big/pom.xml", "<project><artifactId>big-svc</artifactId></project>");
        host.add_file(
            "/big/src/main/profiles/dev/application.yml",
            "server:\n  port: 9090\n  servlet:\n    context-path: /dev-ctx/\n",
        );
        host.add_file(
            "/big/src/main/profiles/local/application.yml",
            "server:\n  port: 8081\n  servlet:\n    context-path: /scm-service-web/\n",
        );
        host.add_file(
            "/big/src/main/java/com/demo/dto/OrderReq.java",
            "package com.demo.dto;\npublic class OrderReq {\n    private String orderNo;\n    private Integer qty;\n}\n",
        );
        host.add_file(
            "/big/src/main/java/com/demo/controller/OrderController.java",
            "package com.demo.controller;\nimport com.demo.dto.OrderReq;\n@RestController\n@RequestMapping(\"/v1/order\")\npublic class OrderController {\n    @PostMapping(\"/create\")\n    public String create(@RequestBody OrderReq req) { return \"ok\"; }\n}\n",
        );
        for i in 0..420 {
            host.add_file(
                &format!("/big/src/main/java/com/demo/service/NoiseService{i}.java"),
                &format!("package com.demo.service;\npublic class NoiseService{i} {{ private String x; }}\n"),
            );
        }

        let mut plugin = RestfulBox::default();
        plugin
            .handle(VIEW_ID, ViewEvent::Message(r#"{"op":"ready"}"#.into()), &host.invocation())
            .unwrap();

        let mut saw_progress = false;
        let mut init_msg: Option<Value> = None;
        for _ in 0..10 {
            let last_raw = host.view_messages().last().unwrap().1.clone();
            let last: Value = serde_json::from_str(&last_raw).unwrap();
            match last["op"].as_str() {
                Some("scanProgress") => {
                    saw_progress = true;
                    plugin
                        .handle(VIEW_ID, ViewEvent::Message(r#"{"op":"scanNext"}"#.into()), &host.invocation())
                        .unwrap();
                }
                Some("init") => {
                    init_msg = Some(last);
                    break;
                }
                other => panic!("unexpected op: {other:?}"),
            }
        }

        assert!(saw_progress, "expected multi-batch scanProgress for >200 files");
        let init = init_msg.expect("expected final init payload");
        assert_eq!(init["defaultBaseUrl"], "http://localhost:8081/scm-service-web");
        let eps = init["scan"]["endpoints"].as_array().unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0]["path"], "/v1/order/create");
        let body = eps[0]["bodyJson"].as_str().unwrap();
        assert!(body.contains("orderNo") && body.contains("qty"), "lazy DTO fields missing: {body}");
    }
}
