pub(crate) mod config;
pub(crate) mod dto;

use crate::model::{ApiEndpoint, KeyValueItem, ProjectScanResult};
use config::{
    ModuleInfo, discover_config_urls, discover_modules, fallback_module_name, find_best_url,
    has_web_bootstrap_marker, is_ignored_path, is_source_file, make_rel_path, match_module,
};
use dto::{
    DtoIndex, ImportContext, build_sample_json, collect_all_fields, collect_dtos,
    extract_import_context, is_simple_scalar, is_simple_scalar_or_query_dto,
    parse_param_type_and_name, sample_scalar_str,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Cheap substring pre-check: skips the vast majority of Service/DAO/Entity/Util files
/// that cannot possibly declare Spring MVC, OpenFeign, or JAX-RS endpoints.
pub(crate) fn has_endpoint_marker(content: &str) -> bool {
    content.contains("Mapping")
        || content.contains("@RestController")
        || content.contains("@Controller")
        || content.contains("@FeignClient")
        || content.contains("@Path")
        || content.contains("@GET")
        || content.contains("@POST")
        || content.contains("@PUT")
        || content.contains("@DELETE")
        || content.contains("@PATCH")
        || content.contains("@HEAD")
        || content.contains("@OPTIONS")
}

/// Stateful batched scanner used by the WASM host to stay far below OpenIDEA's
/// per-call 5B fuel budget even on multi-thousand-file enterprise monorepos.
pub(crate) struct IncrementalScan {
    pub project_root: String,
    pub project_name: String,
    pub generation: u64,
    pub modules: Vec<ModuleInfo>,
    pub root_base_url: String,
    pub source_paths: Vec<String>,
    pub cursor: usize,
    stem_to_paths: HashMap<String, Vec<String>>,
    loaded_dto_files: HashSet<String>,
    dto_index: DtoIndex,
    pub endpoints: Vec<ApiEndpoint>,
}

impl IncrementalScan {
    pub fn new(
        project_root: &str,
        project_name: &str,
        default_base_url: &str,
        generation: u64,
        config_files: &[(String, String)],
        mut source_paths: Vec<String>,
    ) -> Self {
        let mut modules = discover_modules(project_root, project_name, config_files);
        let config_urls = discover_config_urls(project_root, config_files);
        for m in &mut modules {
            if let Some(url) = find_best_url(&m.dir_prefix, &config_urls) {
                m.base_url = Some(url);
            }
            m.has_web_config = config_urls.iter().any(|(cfg_prefix, _)| cfg_prefix == &m.dir_prefix);
        }
        let root_base_url = find_best_url("", &config_urls).unwrap_or_else(|| default_base_url.to_owned());

        let mut stem_to_paths: HashMap<String, Vec<String>> = HashMap::with_capacity(source_paths.len());
        for p in &source_paths {
            let stem = file_stem_name(p);
            stem_to_paths.entry(stem).or_default().push(p.clone());
        }

        // Scan likely endpoint/bootstrap files first so progress shows endpoints immediately.
        source_paths.sort_by_key(|p| {
            let fname = p.rsplit(['/', '\\']).next().unwrap_or(p);
            if fname.contains("Controller")
                || fname.contains("Client")
                || fname.contains("Resource")
                || fname.contains("Endpoint")
                || fname.contains("Api")
                || fname.contains("Application")
            {
                0u8
            } else {
                1u8
            }
        });

        Self {
            project_root: project_root.to_owned(),
            project_name: project_name.to_owned(),
            generation,
            modules,
            root_base_url,
            source_paths,
            cursor: 0,
            stem_to_paths,
            loaded_dto_files: HashSet::new(),
            dto_index: DtoIndex::default(),
            endpoints: Vec::new(),
        }
    }

    pub fn is_done(&self) -> bool {
        self.cursor >= self.source_paths.len()
    }

    pub fn scan_batch<F>(&mut self, mut read_file: F, max_files: usize, max_bytes: usize) -> (usize, usize, usize, bool)
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut files_done = 0usize;
        let mut bytes_done = 0usize;

        while self.cursor < self.source_paths.len() {
            if files_done > 0 && (files_done >= max_files || bytes_done >= max_bytes) {
                break;
            }
            let abs_path = self.source_paths[self.cursor].clone();
            self.cursor += 1;
            files_done += 1;

            let Some(content) = read_file(&abs_path) else {
                continue;
            };
            bytes_done += content.len();

            let rel_path = make_rel_path(&abs_path, &self.project_root);
            if has_web_bootstrap_marker(&content) {
                if let Some(matched) = match_module(&rel_path, &self.modules, &self.project_name)
                    && let Some(m) = self
                        .modules
                        .iter_mut()
                        .find(|item| item.name == matched.name && item.dir_prefix == matched.dir_prefix)
                {
                    m.has_web_entry = true;
                }
            }

            if !has_endpoint_marker(&content) {
                continue;
            }

            let module_info = match_module(&rel_path, &self.modules, &self.project_name);
            let base_url = module_info
                .as_ref()
                .and_then(|m| m.base_url.clone())
                .unwrap_or_else(|| self.root_base_url.clone());
            let module_name = module_info
                .map(|m| m.name)
                .unwrap_or_else(|| fallback_module_name(&rel_path, &self.project_name));

            let stem_map = &self.stem_to_paths;
            let loaded_set = &mut self.loaded_dto_files;
            let mut read_by_stem = |stem: &str| -> Vec<String> {
                let mut texts = Vec::new();
                if let Some(candidates) = stem_map.get(stem) {
                    // Cap ambiguous same-name candidates to avoid fuel spikes.
                    for cand in candidates.iter().take(4) {
                        if loaded_set.insert(cand.clone())
                            && let Some(src) = read_file(cand)
                        {
                            bytes_done += src.len();
                            texts.push(src);
                        }
                    }
                }
                texts
            };

            let mut parsed = parse_source_endpoints_lazy(
                &abs_path,
                &rel_path,
                &module_name,
                &base_url,
                &content,
                &mut self.dto_index,
                &mut read_by_stem,
            );
            self.endpoints.append(&mut parsed);
        }

        (self.cursor, self.source_paths.len(), self.endpoints.len(), self.is_done())
    }

    pub fn finish(mut self, elapsed_ms: u64) -> ProjectScanResult {
        finalize_scan_result(
            &self.project_root,
            &self.project_name,
            self.root_base_url,
            &self.modules,
            &mut self.endpoints,
            elapsed_ms,
        )
    }
}

pub(crate) fn finalize_scan_result(
    project_root: &str,
    project_name: &str,
    root_base_url: String,
    modules: &[ModuleInfo],
    endpoints: &mut Vec<ApiEndpoint>,
    elapsed_ms: u64,
) -> ProjectScanResult {
    endpoints.sort_by(|a, b| {
        a.module
            .cmp(&b.module)
            .then_with(|| a.controller.cmp(&b.controller))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.path.cmp(&b.path))
    });

    let module_set: BTreeSet<String> = endpoints.iter().map(|e| e.module.clone()).collect();
    let mut http_ctrl_modules: BTreeSet<String> = BTreeSet::new();
    let mut detected_urls: BTreeMap<String, String> = BTreeMap::new();
    for ep in endpoints.iter() {
        if ep.framework != "OpenFeign" {
            http_ctrl_modules.insert(ep.module.clone());
        }
        detected_urls
            .entry(ep.module.clone())
            .or_insert_with(|| ep.base_url.clone());
    }

    let mut web_module_set: BTreeSet<String> = BTreeSet::new();
    for m in modules {
        let is_web = m.is_web_manifest
            || m.has_web_entry
            || (m.has_web_config && http_ctrl_modules.contains(&m.name));
        if is_web && (module_set.contains(&m.name) || m.has_web_entry || m.is_web_manifest) {
            web_module_set.insert(m.name.clone());
            if let Some(url) = &m.base_url {
                detected_urls.insert(m.name.clone(), url.clone());
            }
        }
    }
    if web_module_set.is_empty() {
        web_module_set.extend(http_ctrl_modules);
    }

    let module_base_urls: BTreeMap<String, String> = web_module_set
        .iter()
        .filter_map(|m| detected_urls.get(m).map(|u| (m.clone(), u.clone())))
        .collect();

    ProjectScanResult {
        project_root: project_root.to_owned(),
        project_name: project_name.to_owned(),
        default_base_url: root_base_url,
        endpoints: std::mem::take(endpoints),
        modules: module_set.into_iter().collect(),
        web_modules: web_module_set.into_iter().collect(),
        module_base_urls,
        elapsed_ms,
    }
}

pub(crate) fn scan_single_file_endpoints<F>(
    abs_path: &str,
    project_root: &str,
    project_name: &str,
    default_base_url: &str,
    content: &str,
    mut read_by_stem: F,
) -> Vec<ApiEndpoint>
where
    F: FnMut(&str) -> Vec<String>,
{
    if !is_source_file(abs_path) || !has_endpoint_marker(content) {
        return Vec::new();
    }
    let rel_path = make_rel_path(abs_path, project_root);
    let module_name = fallback_module_name(&rel_path, project_name);
    let mut dto_index = DtoIndex::default();
    parse_source_endpoints_lazy(
        abs_path,
        &rel_path,
        &module_name,
        default_base_url,
        content,
        &mut dto_index,
        &mut read_by_stem,
    )
}

pub fn scan_files(
    project_root: &str,
    project_name: &str,
    default_base_url: &str,
    exclude_tests: bool,
    files: &[(String, String)],
) -> ProjectScanResult {
    let mut modules = discover_modules(project_root, project_name, files);
    let config_urls = discover_config_urls(project_root, files);
    for m in &mut modules {
        if let Some(url) = find_best_url(&m.dir_prefix, &config_urls) {
            m.base_url = Some(url);
        }
        m.has_web_config = config_urls.iter().any(|(cfg_prefix, _)| cfg_prefix == &m.dir_prefix);
    }
    let root_base_url = find_best_url("", &config_urls).unwrap_or_else(|| default_base_url.to_owned());

    for (abs_path, content) in files {
        if !is_source_file(abs_path) || is_ignored_path(abs_path, project_root, exclude_tests) {
            continue;
        }
        if has_web_bootstrap_marker(content) {
            let rel_path = make_rel_path(abs_path, project_root);
            if let Some(matched) = match_module(&rel_path, &modules, project_name)
                && let Some(m) = modules
                    .iter_mut()
                    .find(|item| item.name == matched.name && item.dir_prefix == matched.dir_prefix)
            {
                m.has_web_entry = true;
            }
        }
    }

    let mut dto_index = DtoIndex::default();
    for (abs_path, content) in files {
        if !is_source_file(abs_path) || is_ignored_path(abs_path, project_root, exclude_tests) {
            continue;
        }
        collect_dtos(content, &mut dto_index);
    }

    let mut endpoints = Vec::new();
    for (abs_path, content) in files {
        if !is_source_file(abs_path)
            || is_ignored_path(abs_path, project_root, exclude_tests)
            || !has_endpoint_marker(content)
        {
            continue;
        }
        let rel_path = make_rel_path(abs_path, project_root);
        let module_info = match_module(&rel_path, &modules, project_name);
        let base_url = module_info
            .as_ref()
            .and_then(|m| m.base_url.clone())
            .unwrap_or_else(|| root_base_url.clone());
        let module_name = module_info
            .map(|m| m.name)
            .unwrap_or_else(|| fallback_module_name(&rel_path, project_name));

        let mut parsed = parse_source_endpoints(
            abs_path,
            &rel_path,
            &module_name,
            &base_url,
            content,
            &dto_index,
        );
        endpoints.append(&mut parsed);
    }

    finalize_scan_result(
        project_root,
        project_name,
        root_base_url,
        &modules,
        &mut endpoints,
        0,
    )
}

pub(super) fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_str = false;
    let mut in_char = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if escaped {
            escaped = false;
            idx += 1;
            continue;
        }
        if (in_str || in_char) && b == b'\\' {
            escaped = true;
            idx += 1;
            continue;
        }
        if !in_str && !in_char && b == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            break;
        }
        if !in_char && b == b'"' {
            in_str = !in_str;
        } else if !in_str && b == b'\'' {
            in_char = !in_char;
        } else if !in_str && !in_char {
            if b == b'{' {
                delta += 1;
            } else if b == b'}' {
                delta -= 1;
            }
        }
        idx += 1;
    }
    delta
}

#[derive(Clone, Debug, Default)]
struct AnnotationInfo {
    name: String,
    args: String,
}

pub fn parse_document_endpoints(path: &str, content: &str) -> Vec<ApiEndpoint> {
    if !is_source_file(path) {
        return Vec::new();
    }
    parse_source_endpoints(
        path,
        path,
        "",
        "http://localhost:8080",
        content,
        &DtoIndex::default(),
    )
}

fn parse_source_endpoints(
    abs_path: &str,
    rel_path: &str,
    module: &str,
    base_url: &str,
    content: &str,
    dto_index: &DtoIndex,
) -> Vec<ApiEndpoint> {
    // Legacy read-only path (used by scan_files & parse_document_endpoints).
    let lines: Vec<&str> = content.lines().collect();
    parse_source_endpoints_core(abs_path, rel_path, module, base_url, &lines, dto_index, None)
}

fn parse_source_endpoints_lazy<F>(
    abs_path: &str,
    rel_path: &str,
    module: &str,
    base_url: &str,
    content: &str,
    dto_index: &mut DtoIndex,
    read_by_stem: &mut F,
) -> Vec<ApiEndpoint>
where
    F: FnMut(&str) -> Vec<String>,
{
    let lines: Vec<&str> = content.lines().collect();
    parse_source_endpoints_lazy_core(abs_path, rel_path, module, base_url, &lines, dto_index, read_by_stem)
}

fn parse_source_endpoints_lazy_core<F>(
    abs_path: &str,
    rel_path: &str,
    module: &str,
    base_url: &str,
    lines: &[&str],
    dto_index: &mut DtoIndex,
    read_by_stem: &mut F,
) -> Vec<ApiEndpoint>
where
    F: FnMut(&str) -> Vec<String>,
{
    // First collect exact method signatures of endpoints in this file, load their referenced
    // DTOs on demand into `dto_index`, then delegate to the shared core parser.
    let ctrl_imports = extract_import_context(lines);
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with('@') {
            if let Some((ann_part, code_tail)) = split_inline_annotations_and_code(trimmed) {
                let ann_list = parse_annotations_from_buf(ann_part);
                if has_mapping_annotation(&ann_list) && !is_class_or_interface_decl(code_tail) {
                    let (sig, sig_end, _, _, _) = read_method_signature_with_first(lines, i, code_tail);
                    if let Some(p1) = sig.find('(') {
                        let end = skip_paren_group(sig.as_bytes(), p1);
                        if end > p1 + 1 && sig.as_bytes()[end - 1] == b')' {
                            for raw_param in split_top_level(&sig[p1 + 1..end - 1], ',') {
                                let param = raw_param.trim();
                                if param.is_empty() {
                                    continue;
                                }
                                let clean_decl = strip_param_annotations(param);
                                if let Some((ty, _)) = parse_param_type_and_name(&clean_decl)
                                    && (param.contains("@RequestBody")
                                        || (!is_simple_scalar(&ty) && is_simple_scalar_or_query_dto(&ty)))
                                {
                                    dto_index.ensure_type_loaded(&ty, &ctrl_imports, 0, read_by_stem);
                                }
                            }
                        }
                    }
                    i = sig_end + 1;
                    continue;
                }
                i += 1;
                continue;
            }
            let (ann_list, next_i) = read_annotations_from(lines, i);
            if has_mapping_annotation(&ann_list) && next_i < lines.len() {
                if is_class_or_interface_decl(lines[next_i].trim()) {
                    i = next_i + 1;
                    continue;
                }
                let (sig, sig_end, _, _, _) = read_method_signature(lines, next_i);
                if let Some(p1) = sig.find('(') {
                    let end = skip_paren_group(sig.as_bytes(), p1);
                    if end > p1 + 1 && sig.as_bytes()[end - 1] == b')' {
                        for raw_param in split_top_level(&sig[p1 + 1..end - 1], ',') {
                            let param = raw_param.trim();
                            if param.is_empty() {
                                continue;
                            }
                            let clean_decl = strip_param_annotations(param);
                            if let Some((ty, _)) = parse_param_type_and_name(&clean_decl)
                                && (param.contains("@RequestBody")
                                    || (!is_simple_scalar(&ty) && is_simple_scalar_or_query_dto(&ty)))
                            {
                                dto_index.ensure_type_loaded(&ty, &ctrl_imports, 0, read_by_stem);
                            }
                        }
                    }
                }
                i = sig_end + 1;
                continue;
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    parse_source_endpoints_core(abs_path, rel_path, module, base_url, lines, dto_index, None)
}

fn parse_source_endpoints_core(
    abs_path: &str,
    rel_path: &str,
    module: &str,
    base_url: &str,
    lines: &[&str],
    dto_index: &DtoIndex,
    _unused: Option<()>,
) -> Vec<ApiEndpoint> {
    let ctrl_imports = extract_import_context(&lines);
    let constants = extract_string_constants(&lines);

    let mut out = Vec::new();
    let mut pending_comments: Vec<String> = Vec::new();
    let mut pending_annotations: Vec<AnnotationInfo> = Vec::new();
    let mut in_block_comment = false;
    let mut block_comment_lines: Vec<String> = Vec::new();

    let mut class_name = file_stem_name(rel_path);
    let mut class_summary = String::new();
    let mut class_prefixes: Vec<String> = vec![String::new()];
    let mut class_is_endpoint_container = false;
    let mut class_framework = "Spring MVC".to_owned();
    let mut brace_depth: i32 = 0;
    let mut class_depth: Option<i32> = None;

    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();

        if in_block_comment {
            if let Some(end_idx) = trimmed.find("*/") {
                let part = clean_comment_fragment(&trimmed[..end_idx]);
                if !part.is_empty() {
                    block_comment_lines.push(part);
                }
                in_block_comment = false;
                if !block_comment_lines.is_empty() {
                    pending_comments.push(block_comment_lines[0].clone());
                    block_comment_lines.clear();
                }
            } else {
                let part = clean_comment_fragment(trimmed);
                if !part.is_empty() && block_comment_lines.is_empty() {
                    block_comment_lines.push(part);
                }
            }
            i += 1;
            continue;
        }

        if trimmed.starts_with("/*") {
            let after = trimmed.trim_start_matches("/*").trim_start_matches('*');
            if let Some(end_idx) = after.find("*/") {
                let part = clean_comment_fragment(&after[..end_idx]);
                if !part.is_empty() {
                    pending_comments.push(part);
                }
            } else {
                in_block_comment = true;
                block_comment_lines.clear();
                let part = clean_comment_fragment(after);
                if !part.is_empty() {
                    block_comment_lines.push(part);
                }
            }
            i += 1;
            continue;
        }

        if trimmed.starts_with("//") {
            let c = clean_comment_fragment(trimmed);
            if !c.is_empty() {
                pending_comments.push(c);
            }
            i += 1;
            continue;
        }

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        let mut effective_trimmed = trimmed;
        if trimmed.starts_with('@') {
            if let Some((ann_part, code_tail)) = split_inline_annotations_and_code(trimmed) {
                pending_annotations.extend(parse_annotations_from_buf(ann_part));
                effective_trimmed = code_tail;
            } else {
                let (ann_list, next_i) = read_annotations_from(&lines, i);
                pending_annotations.extend(ann_list);
                i = next_i;
                continue;
            }
        }

        if class_depth.is_none() && is_class_or_interface_decl(effective_trimmed) {
            if let Some(cname) = extract_declared_type_name(effective_trimmed) {
                class_name = cname;
            }
            class_summary = resolve_summary(&pending_annotations, &pending_comments, true);
            let (prefixes, is_container, fw) = resolve_class_annotations(&pending_annotations, &constants);
            class_prefixes = prefixes;
            class_is_endpoint_container = is_container;
            class_framework = fw;
            class_depth = Some(brace_depth + brace_delta(effective_trimmed));

            pending_annotations.clear();
            pending_comments.clear();
            brace_depth += brace_delta(effective_trimmed);
            i += 1;
            continue;
        }

        if let Some(cd) = class_depth
            && brace_depth == cd
            && !pending_annotations.is_empty()
        {
            let mappings = resolve_method_annotations(&pending_annotations, &constants, &class_framework);
            if !mappings.is_empty() && (class_is_endpoint_container || has_mapping_annotation(&pending_annotations)) {
                let (sig_text, sig_end_i, method_line, method_col, method_name) =
                    read_method_signature_with_first(&lines, i, effective_trimmed);
                let summary = resolve_summary(&pending_annotations, &pending_comments, false);
                let (path_params, query_params, headers, body_json, content_type) =
                    extract_method_params(&sig_text, dto_index, &ctrl_imports);

                for (http_method, method_path, fw) in mappings {
                    for prefix in &class_prefixes {
                        let full_path = join_paths(prefix, &method_path);
                        let id = format!("{module}:{class_name}:{method_name}:{http_method}:{full_path}:{method_line}");
                        out.push(ApiEndpoint {
                            id,
                            module: module.to_owned(),
                            controller: class_name.clone(),
                            controller_summary: class_summary.clone(),
                            method_name: method_name.clone(),
                            http_method: http_method.clone(),
                            path: full_path,
                            summary: summary.clone(),
                            file_path: abs_path.to_owned(),
                            rel_path: rel_path.to_owned(),
                            line: method_line,
                            column: method_col,
                            framework: fw.clone(),
                            base_url: base_url.to_owned(),
                            path_params: path_params.clone(),
                            query_params: query_params.clone(),
                            headers: headers.clone(),
                            body_json: body_json.clone(),
                            content_type: content_type.clone(),
                        });
                    }
                }

                pending_annotations.clear();
                pending_comments.clear();
                brace_depth += brace_delta(effective_trimmed);
                if sig_end_i > i {
                    for l in &lines[i + 1..=sig_end_i] {
                        brace_depth += brace_delta(l);
                    }
                }
                i = sig_end_i + 1;
                continue;
            }
        }

        if !effective_trimmed.starts_with("package ") && !effective_trimmed.starts_with("import ") {
            pending_annotations.clear();
            pending_comments.clear();
        }
        brace_depth += brace_delta(effective_trimmed);
        if let Some(cd) = class_depth
            && brace_depth < cd
        {
            class_depth = None;
        }
        i += 1;
    }

    out
}

fn file_stem_name(path: &str) -> String {
    let fname = path.rsplit(['/', '\\']).next().unwrap_or(path);
    fname
        .strip_suffix(".java")
        .or_else(|| fname.strip_suffix(".kt"))
        .unwrap_or(fname)
        .to_owned()
}

fn extract_string_constants(lines: &[&str]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw in lines {
        let t = raw.trim();
        if (t.contains("static final String ") || t.contains("const val "))
            && let Some((lhs, rhs)) = t.split_once('=')
            && let Some(name) = lhs.split_whitespace().last()
            && let Some(val) = extract_quoted_literal(rhs.trim().trim_end_matches(';'))
        {
            map.insert(name.to_owned(), val);
        }
    }
    map
}

fn extract_quoted_literal(s: &str) -> Option<String> {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        Some(s[1..s.len() - 1].to_owned())
    } else {
        None
    }
}

pub(super) fn clean_comment_fragment(s: &str) -> String {
    let t = s
        .trim()
        .trim_start_matches("/**")
        .trim_start_matches("/*")
        .trim_start_matches("*/")
        .trim_start_matches("//")
        .trim_start_matches('*')
        .trim();
    if t.is_empty() || t.starts_with('@') || t.chars().all(|c| c == '-' || c == '=' || c == '*') {
        return String::new();
    }
    if t.starts_with('<') && t.ends_with('>') {
        return String::new();
    }
    t.to_owned()
}

/// Skips from an opening `(` at `start` to the byte index right after its matching `)`.
fn skip_paren_group(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if esc {
            esc = false;
        } else if b == b'\\' && in_str {
            esc = true;
        } else if b == b'"' {
            in_str = !in_str;
        } else if !in_str {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
        }
        i += 1;
    }
    i
}

/// If a line begins with one or more complete `@Annotation(...)` tokens followed by
/// non-comment Java/Kotlin code on the same line (e.g. `@GetMapping("/a") public void a() {`),
/// splits it into `(annotations_prefix, trailing_code)`.
fn split_inline_annotations_and_code(trimmed: &str) -> Option<(&str, &str)> {
    let bytes = trimmed.as_bytes();
    let mut pos = 0usize;
    let mut seen_ann = false;
    while pos < bytes.len() && bytes[pos] == b'@' {
        seen_ann = true;
        pos += 1;
        let name_start = pos;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'.')
        {
            pos += 1;
        }
        if pos == name_start {
            return None;
        }
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'(' {
            let end = skip_paren_group(bytes, pos);
            if end <= pos + 1 || bytes[end - 1] != b')' {
                // Multi-line annotation; let `read_annotations_from` handle it.
                return None;
            }
            pos = end;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
        }
    }
    if !seen_ann {
        return None;
    }
    let rest = trimmed[pos..].trim();
    if rest.is_empty() || rest.starts_with("//") || rest.starts_with("/*") {
        None
    } else {
        Some((&trimmed[..pos], rest))
    }
}

fn update_depths_ignoring_literals(line: &str, paren_depth: &mut i32, brace_depth: &mut i32) {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if escaped {
            escaped = false;
            idx += 1;
            continue;
        }
        if (in_str || in_char) && b == b'\\' {
            escaped = true;
            idx += 1;
            continue;
        }
        if !in_str && !in_char && b == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            break;
        }
        if !in_char && b == b'"' {
            in_str = !in_str;
        } else if !in_str && b == b'\'' {
            in_char = !in_char;
        } else if !in_str && !in_char {
            match b {
                b'(' => *paren_depth += 1,
                b')' => *paren_depth = (*paren_depth - 1).max(0),
                b'{' => *brace_depth += 1,
                b'}' => *brace_depth = (*brace_depth - 1).max(0),
                _ => {}
            }
        }
        idx += 1;
    }
}

fn parse_annotations_from_buf(buf: &str) -> Vec<AnnotationInfo> {
    let mut result = Vec::new();
    let bytes = buf.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'@' {
            pos += 1;
            let name_start = pos;
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'.')
            {
                pos += 1;
            }
            let full_name = &buf[name_start..pos];
            let short_name = full_name.rsplit('.').next().unwrap_or(full_name).to_owned();
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let mut args = String::new();
            if pos < bytes.len() && bytes[pos] == b'(' {
                let end = skip_paren_group(bytes, pos);
                if end > pos + 1 && bytes[end - 1] == b')' {
                    args = buf[pos + 1..end - 1].trim().to_owned();
                }
                pos = end;
            }
            if !short_name.is_empty() {
                result.push(AnnotationInfo { name: short_name, args });
            }
        } else {
            pos += 1;
        }
    }
    result
}

fn read_annotations_from(lines: &[&str], start: usize) -> (Vec<AnnotationInfo>, usize) {
    let mut buf = String::new();
    let mut i = start;
    let mut paren_depth = 0i32;
    let mut brace_depth = 0i32;

    while i < lines.len() {
        let t = lines[i].trim();
        if i > start && paren_depth == 0 && brace_depth == 0 && !t.starts_with('@') {
            break;
        }
        if i > start && paren_depth == 0 && brace_depth == 0 && split_inline_annotations_and_code(t).is_some() {
            break;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(t);
        update_depths_ignoring_literals(t, &mut paren_depth, &mut brace_depth);
        i += 1;
        if paren_depth == 0 && brace_depth == 0 {
            if i < lines.len() {
                let next_t = lines[i].trim();
                if next_t.starts_with('@') && split_inline_annotations_and_code(next_t).is_none() {
                    continue;
                }
            }
            break;
        }
    }

    (parse_annotations_from_buf(&buf), i)
}

pub(super) fn is_class_or_interface_decl(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
        return false;
    }
    let has_kw = t.contains(" class ")
        || t.starts_with("class ")
        || t.contains(" interface ")
        || t.starts_with("interface ")
        || t.contains(" object ")
        || t.starts_with("object ");
    has_kw && !t.ends_with(';')
}

fn extract_declared_type_name(line: &str) -> Option<String> {
    for kw in ["class ", "interface ", "object "] {
        if let Some(pos) = line.find(kw) {
            let rest = line[pos + kw.len()..].trim();
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                .collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn resolve_summary(anns: &[AnnotationInfo], comments: &[String], is_class: bool) -> String {
    for ann in anns {
        if ann.name == "Operation"
            && let Some(s) = extract_named_or_default_string(&ann.args, &["summary", "description"])
        {
            return s;
        }
        if ann.name == "ApiOperation"
            && let Some(s) = extract_named_or_default_string(&ann.args, &["value", "notes"])
        {
            return s;
        }
        if is_class && (ann.name == "Tag" || ann.name == "Tags" || ann.name == "Api") {
            if ann.name == "Tags"
                && let Some(tag_pos) = ann.args.find("@Tag")
            {
                let after = &ann.args[tag_pos + 4..];
                if let (Some(l), Some(r)) = (after.find('('), after.rfind(')'))
                    && r > l
                    && let Some(s) = extract_named_or_default_string(&after[l + 1..r], &["name", "description"])
                {
                    return s;
                }
            }
            let keys: &[&str] = if ann.name == "Tag" {
                &["name", "description"]
            } else {
                &["tags", "value", "description"]
            };
            if let Some(s) = extract_named_or_default_string(&ann.args, keys) {
                return s;
            }
        }
    }
    comments.last().cloned().unwrap_or_default()
}

fn resolve_class_annotations(
    anns: &[AnnotationInfo],
    constants: &HashMap<String, String>,
) -> (Vec<String>, bool, String) {
    let mut prefixes = Vec::new();
    let mut is_container = false;
    let mut fw = "Spring MVC".to_owned();

    for ann in anns {
        match ann.name.as_str() {
            "RestController" | "Controller" | "RestControllerAdvice" => is_container = true,
            "FeignClient" => {
                is_container = true;
                fw = "OpenFeign".to_owned();
                prefixes.extend(extract_paths_from_args(&ann.args, &["path"], constants));
            }
            "RequestMapping" => {
                prefixes.extend(extract_paths_from_args(&ann.args, &["value", "path"], constants));
            }
            "Path" => {
                is_container = true;
                fw = "JAX-RS".to_owned();
                prefixes.extend(extract_paths_from_args(&ann.args, &["value"], constants));
            }
            _ => {}
        }
    }

    if prefixes.is_empty() {
        prefixes.push(String::new());
    }
    (prefixes, is_container, fw)
}

fn has_mapping_annotation(anns: &[AnnotationInfo]) -> bool {
    anns.iter().any(|a| {
        matches!(
            a.name.as_str(),
            "RequestMapping"
                | "GetMapping"
                | "PostMapping"
                | "PutMapping"
                | "DeleteMapping"
                | "PatchMapping"
                | "GET"
                | "POST"
                | "PUT"
                | "DELETE"
                | "PATCH"
                | "HEAD"
                | "OPTIONS"
        )
    })
}

fn resolve_method_annotations(
    anns: &[AnnotationInfo],
    constants: &HashMap<String, String>,
    class_fw: &str,
) -> Vec<(String, String, String)> {
    const SHORTHAND_MAPPINGS: &[(&str, &str)] = &[
        ("GetMapping", "GET"),
        ("PostMapping", "POST"),
        ("PutMapping", "PUT"),
        ("DeleteMapping", "DELETE"),
        ("PatchMapping", "PATCH"),
    ];
    let mut results = Vec::new();
    let mut jaxrs_methods = Vec::new();
    let mut jaxrs_paths = Vec::new();

    for ann in anns {
        if let Some((_, http_method)) = SHORTHAND_MAPPINGS.iter().find(|(k, _)| *k == ann.name) {
            for p in extract_paths_or_empty(&ann.args, constants) {
                results.push(((*http_method).into(), p, class_fw.to_owned()));
            }
            continue;
        }
        match ann.name.as_str() {
            "RequestMapping" => {
                let methods = extract_request_methods(&ann.args);
                let paths = extract_paths_or_empty(&ann.args, constants);
                for m in methods {
                    for p in &paths {
                        results.push((m.clone(), p.clone(), class_fw.to_owned()));
                    }
                }
            }
            "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS" => {
                jaxrs_methods.push(ann.name.clone());
            }
            "Path" => jaxrs_paths.extend(extract_paths_or_empty(&ann.args, constants)),
            _ => {}
        }
    }

    if !jaxrs_methods.is_empty() {
        if jaxrs_paths.is_empty() {
            jaxrs_paths.push(String::new());
        }
        for m in jaxrs_methods {
            for p in &jaxrs_paths {
                results.push((m.clone(), p.clone(), "JAX-RS".into()));
            }
        }
    }

    results
}

fn extract_paths_or_empty(args: &str, constants: &HashMap<String, String>) -> Vec<String> {
    let paths = extract_paths_from_args(args, &["value", "path"], constants);
    if paths.is_empty() { vec![String::new()] } else { paths }
}

fn extract_paths_from_args(
    args: &str,
    keys: &[&str],
    constants: &HashMap<String, String>,
) -> Vec<String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return vec![];
    }
    for part in split_top_level(trimmed, ',') {
        let p = part.trim();
        if let Some((k, v)) = p.split_once('=') {
            if keys.contains(&k.trim()) {
                return parse_string_or_array_expr(v.trim(), constants);
            }
        } else {
            return parse_string_or_array_expr(p, constants);
        }
    }
    vec![]
}

fn parse_string_or_array_expr(expr: &str, constants: &HashMap<String, String>) -> Vec<String> {
    let t = expr.trim();
    if t.starts_with('{') && t.ends_with('}') {
        let inner = &t[1..t.len() - 1];
        return split_top_level(inner, ',')
            .into_iter()
            .filter_map(|item| eval_string_expr(item.trim(), constants))
            .collect();
    }
    if let Some(s) = eval_string_expr(t, constants) {
        return vec![s];
    }
    vec![]
}

fn eval_string_expr(expr: &str, constants: &HashMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut matched = false;
    for part in split_top_level(expr, '+') {
        let p = part.trim();
        if let Some(lit) = extract_quoted_literal(p) {
            out.push_str(&lit);
            matched = true;
        } else if let Some(val) = constants.get(p) {
            out.push_str(val);
            matched = true;
        } else if !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
            out.push_str(&format!("${{{p}}}"));
            matched = true;
        }
    }
    if matched { Some(out) } else { None }
}

fn extract_request_methods(args: &str) -> Vec<String> {
    let mut methods = Vec::new();
    for m in ["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"] {
        let pat = format!("RequestMethod.{m}");
        if args.contains(&pat) {
            methods.push(m.to_owned());
        }
    }
    if methods.is_empty() {
        methods.push("GET".to_owned());
    }
    methods
}

fn extract_named_or_default_string(args: &str, keys: &[&str]) -> Option<String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return None;
    }
    for part in split_top_level(trimmed, ',') {
        let p = part.trim();
        if let Some((k, v)) = p.split_once('=') {
            if keys.contains(&k.trim()) {
                let v = v.trim();
                if let Some(lit) = extract_quoted_literal(v) {
                    return Some(lit);
                }
                if v.starts_with('{') && v.ends_with('}') {
                    let items = parse_string_or_array_expr(v, &HashMap::new());
                    if !items.is_empty() {
                        return Some(items.join(", "));
                    }
                }
            }
        } else if let Some(lit) = extract_quoted_literal(p) {
            return Some(lit);
        }
    }
    None
}

fn read_method_signature(lines: &[&str], start: usize) -> (String, usize, u32, u32, String) {
    let first = lines.get(start).map(|l| l.trim()).unwrap_or("");
    read_method_signature_with_first(lines, start, first)
}

fn read_method_signature_with_first(
    lines: &[&str],
    start: usize,
    first_trimmed: &str,
) -> (String, usize, u32, u32, String) {
    let mut sig = String::new();
    let mut i = start;
    let mut paren_depth = 0i32;
    let mut seen_paren = false;
    let mut method_line = start as u32;
    let mut method_col = 0u32;

    while i < lines.len() {
        let raw = lines[i];
        let t = if i == start { first_trimmed } else { raw.trim() };
        if !seen_paren && t.contains('(') {
            method_line = i as u32;
            if let Some(name) = extract_method_name_before_paren(t)
                && let Some(byte_pos) = raw.find(&name)
            {
                method_col = raw[..byte_pos].encode_utf16().count() as u32;
            }
        }
        if !sig.is_empty() {
            sig.push(' ');
        }
        sig.push_str(t);

        let bytes = t.as_bytes();
        let mut in_str = false;
        let mut in_char = false;
        let mut escaped = false;
        let mut has_open_brace_outside_str = false;
        let mut idx = 0usize;
        while idx < bytes.len() {
            let b = bytes[idx];
            if escaped {
                escaped = false;
                idx += 1;
                continue;
            }
            if (in_str || in_char) && b == b'\\' {
                escaped = true;
                idx += 1;
                continue;
            }
            if !in_str && !in_char && b == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
                break;
            }
            if !in_char && b == b'"' {
                in_str = !in_str;
            } else if !in_str && b == b'\'' {
                in_char = !in_char;
            } else if !in_str && !in_char {
                if b == b'(' {
                    seen_paren = true;
                    paren_depth += 1;
                } else if b == b')' && seen_paren {
                    paren_depth = (paren_depth - 1).max(0);
                } else if b == b'{' {
                    has_open_brace_outside_str = true;
                }
            }
            idx += 1;
        }
        if seen_paren && paren_depth == 0 && (has_open_brace_outside_str || t.ends_with(';')) {
            break;
        }
        if i - start >= 20 {
            break;
        }
        i += 1;
    }

    let method_name = extract_method_name_before_paren(&sig).unwrap_or_else(|| "endpoint".into());
    (sig, i.min(lines.len().saturating_sub(1)), method_line, method_col, method_name)
}

fn extract_method_name_before_paren(sig: &str) -> Option<String> {
    let paren = sig.find('(')?;
    let before = sig[..paren].trim();
    let token = before.split_whitespace().last()?;
    let clean: String = token
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if clean.is_empty() { None } else { Some(clean) }
}

fn extract_method_params(
    sig: &str,
    dto_index: &DtoIndex,
    ctrl_imports: &ImportContext,
) -> (Vec<KeyValueItem>, Vec<KeyValueItem>, Vec<KeyValueItem>, Option<String>, Option<String>) {
    let mut path_params = Vec::new();
    let mut query_params = Vec::new();
    let mut headers = Vec::new();
    let mut body_json = None;
    let mut content_type = None;

    let Some(p1) = sig.find('(') else {
        return (path_params, query_params, headers, body_json, content_type);
    };
    let end = skip_paren_group(sig.as_bytes(), p1);
    if end <= p1 + 1 || sig.as_bytes()[end - 1] != b')' {
        return (path_params, query_params, headers, body_json, content_type);
    }
    let p2 = end - 1;

    for raw_param in split_top_level(&sig[p1 + 1..p2], ',') {
        let param = raw_param.trim();
        if param.is_empty() {
            continue;
        }
        let clean_decl = strip_param_annotations(param);
        let Some((ty, nm)) = parse_param_type_and_name(&clean_decl) else {
            continue;
        };

        if matches!(
            ty.as_str(),
            "HttpServletRequest"
                | "HttpServletResponse"
                | "HttpSession"
                | "Principal"
                | "Authentication"
                | "BindingResult"
                | "Errors"
                | "Model"
                | "ModelMap"
        ) || param.contains("@RequestAttribute")
            || param.contains("@AuthenticationPrincipal")
        {
            continue;
        }

        if param.contains("@RequestBody") {
            let sample = build_sample_json(&ty, dto_index, ctrl_imports, 0);
            body_json = Some(serde_json::to_string_pretty(&sample).unwrap_or_else(|_| "{}".into()));
            content_type = Some("application/json".into());
        } else if param.contains("@PathVariable") {
            let key = extract_annotation_str(param, &["PathVariable"]).unwrap_or_else(|| nm.clone());
            path_params.push(KeyValueItem {
                key,
                value: sample_scalar_str(&ty),
                description: ty,
                enabled: true,
            });
        } else if param.contains("@RequestHeader") {
            let key = extract_annotation_str(param, &["RequestHeader"]).unwrap_or_else(|| nm.clone());
            headers.push(KeyValueItem {
                key,
                value: sample_scalar_str(&ty),
                description: ty,
                enabled: true,
            });
        } else if param.contains("@RequestParam") || is_simple_scalar_or_query_dto(&ty) {
            if is_simple_scalar(&ty) {
                let key = extract_annotation_str(param, &["RequestParam"]).unwrap_or_else(|| nm.clone());
                let default_val = extract_named_attr_in_param(param, "defaultValue")
                    .unwrap_or_else(|| sample_scalar_str(&ty));
                query_params.push(KeyValueItem {
                    key,
                    value: default_val,
                    description: ty,
                    enabled: true,
                });
            } else if let Some(dto) = dto_index.resolve(&ty, ctrl_imports) {
                for (f, _) in collect_all_fields(dto, dto_index, 0) {
                    query_params.push(KeyValueItem {
                        key: f.name.clone(),
                        value: sample_scalar_str(&f.type_name),
                        description: if f.comment.is_empty() { f.type_name.clone() } else { f.comment.clone() },
                        enabled: false,
                    });
                }
            }
        }
    }

    (path_params, query_params, headers, body_json, content_type)
}

fn strip_param_annotations(param: &str) -> String {
    let bytes = param.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'(' {
                i = skip_paren_group(bytes, i);
            }
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out.trim().to_owned()
}

pub(super) fn extract_annotation_str(text: &str, names: &[&str]) -> Option<String> {
    for name in names {
        let needle = format!("@{name}(");
        if let Some(pos) = text.find(&needle) {
            let after = &text[pos + needle.len()..];
            if let Some(end) = after.find(')') {
                let args = &after[..end];
                if let Some(s) = extract_named_or_default_string(args, &["value", "name"])
                    && !s.is_empty()
                {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn extract_named_attr_in_param(param: &str, key: &str) -> Option<String> {
    let pos = param.find(key)?;
    let rest = param[pos + key.len()..].trim_start();
    let after_eq = rest.strip_prefix('=')?.trim_start();
    if after_eq.starts_with('"') {
        let end = after_eq[1..].find('"')?;
        Some(after_eq[1..1 + end].to_owned())
    } else {
        None
    }
}

pub fn join_paths(prefix: &str, suffix: &str) -> String {
    let p = prefix.trim().trim_matches('/');
    let s = suffix.trim().trim_matches('/');
    match (p.is_empty(), s.is_empty()) {
        (true, true) => "/".to_owned(),
        (true, false) => format!("/{s}"),
        (false, true) => format!("/{p}"),
        (false, false) => format!("/{p}/{s}"),
    }
}

pub(super) fn split_top_level(text: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut paren = 0i32;
    let mut brace = 0i32;
    let mut angle = 0i32;
    let mut in_str = false;
    let mut escaped = false;

    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_str {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            current.push(ch);
            continue;
        }
        if !in_str {
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '{' => brace += 1,
                '}' => brace = (brace - 1).max(0),
                '<' => angle += 1,
                '>' => angle = (angle - 1).max(0),
                c if c == sep && paren == 0 && brace == 0 && angle == 0 => {
                    parts.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_spring_controller_and_modules_and_dto() {
        let root_pom = "<project><artifactId>xiaowan</artifactId></project>";
        let mod_pom = "<project><parent><artifactId>xiaowan</artifactId></parent><artifactId>ruoyi-modules-openapi</artifactId></project>";
        let app_yml = "server:\n  port: 9201\n  servlet:\n    context-path: /openapi\n";
        let dto_src = r#"
package com.ruoyi.openapi;
public class TokenReq {
    /** 目标系统编码 */
    private String systemCode;
    private Long userId;
}
"#;
        let ctrl_src = r#"
package com.ruoyi.openapi.controller;
import com.ruoyi.openapi.TokenReq;
import org.springframework.web.bind.annotation.*;

@RestController
@RequestMapping("/external/heatstation/users")
public class TargetTokenController {
    /**
     * 接收取 Token 请求，转给目标系统
     */
    @PostMapping("/getTargetSystemToken")
    public ApiResponse<String> getTargetSystemToken(@RequestBody TokenReq req, @RequestParam("source") String source) {
        return null;
    }
}
"#;
        let files = vec![
            ("/proj/pom.xml".into(), root_pom.into()),
            ("/proj/ruoyi-modules/ruoyi-modules-openapi/pom.xml".into(), mod_pom.into()),
            ("/proj/ruoyi-modules/ruoyi-modules-openapi/src/main/resources/application.yml".into(), app_yml.into()),
            ("/proj/ruoyi-modules/ruoyi-modules-openapi/src/main/java/com/ruoyi/openapi/TokenReq.java".into(), dto_src.into()),
            ("/proj/ruoyi-modules/ruoyi-modules-openapi/src/main/java/com/ruoyi/openapi/TargetTokenController.java".into(), ctrl_src.into()),
        ];

        let res = scan_files("/proj", "xiaowan", "http://localhost:8080", true, &files);
        assert_eq!(res.endpoints.len(), 1);
        let ep = &res.endpoints[0];
        assert_eq!(ep.module, "ruoyi-modules-openapi");
        assert_eq!(ep.http_method, "POST");
        assert_eq!(ep.path, "/external/heatstation/users/getTargetSystemToken");
        assert_eq!(ep.summary, "接收取 Token 请求，转给目标系统");
        assert_eq!(ep.base_url, "http://localhost:9201/openapi");
        assert_eq!(ep.query_params.len(), 1);
        assert_eq!(ep.query_params[0].key, "source");
        let body = ep.body_json.as_ref().unwrap();
        assert!(body.contains("systemCode"));
        assert!(body.contains("userId"));
    }

    #[test]
    fn handles_one_line_methods_and_multiline_signatures() {
        let src = r#"
package com.suicheji.controller;
@RestController
@RequestMapping("/api")
public class VehicleController {
  @GetMapping("/vehicle-models")
  public ApiResponse<String> models(VehicleModelQuery query) { return ApiResponse.ok(); }
  @GetMapping("/vehicles/{id}")
  public ApiResponse<String> detail(@RequestAttribute(Auth.USER) User user, @PathVariable @Positive Long id) {
    return ApiResponse.ok();
  }
  @PutMapping("/vehicles/{id}")
  public ApiResponse<String> update(@RequestAttribute(Auth.USER) User user, @PathVariable @Positive Long id,
      @Valid @RequestBody VehicleUpdateRequest request) { return ApiResponse.ok(); }
}
"#;
        let files = vec![
            ("/s/pom.xml".into(), "<project><artifactId>suicheji-api</artifactId></project>".into()),
            ("/s/src/main/java/com/suicheji/controller/VehicleController.java".into(), src.into()),
        ];
        let res = scan_files("/s", "suicheji", "http://localhost:8080", true, &files);
        assert_eq!(res.endpoints.len(), 3);
        assert_eq!(res.endpoints[0].path, "/api/vehicle-models");
        assert_eq!(res.endpoints[1].path, "/api/vehicles/{id}");
        assert_eq!(res.endpoints[1].path_params.len(), 1);
        assert_eq!(res.endpoints[1].path_params[0].key, "id");
        assert_eq!(res.endpoints[2].http_method, "PUT");
        assert!(res.endpoints[2].body_json.is_some());
    }

    #[test]
    fn auto_detect_excludes_feign_and_common_non_web_modules() {
        let files = vec![
            ("/r/pom.xml".into(), "<project><packaging>pom</packaging><artifactId>ruoyi</artifactId></project>".into()),
            ("/r/ruoyi-api/ruoyi-api-system/pom.xml".into(), "<project><artifactId>ruoyi-api-system</artifactId></project>".into()),
            (
                "/r/ruoyi-api/ruoyi-api-system/src/main/java/RemoteUserService.java".into(),
                "@FeignClient(contextId = \"remoteUserService\")\npublic interface RemoteUserService {\n  @GetMapping(\"/user/info\")\n  String info();\n}\n".into(),
            ),
            ("/r/ruoyi-common/ruoyi-common-mongodb/pom.xml".into(), "<project><artifactId>ruoyi-common-mongodb</artifactId></project>".into()),
            (
                "/r/ruoyi-common/ruoyi-common-mongodb/src/main/java/MongoHelperController.java".into(),
                "@RestController\npublic class MongoHelperController {\n  @GetMapping(\"/mongo/ping\")\n  public String ping() { return \"ok\"; }\n}\n".into(),
            ),
            (
                "/r/ruoyi-modules/ruoyi-modules-system/pom.xml".into(),
                "<project><artifactId>ruoyi-modules-system</artifactId><dependencies><dependency><artifactId>spring-boot-starter-web</artifactId></dependency></dependencies></project>".into(),
            ),
            (
                "/r/ruoyi-modules/ruoyi-modules-system/src/main/resources/application.yml".into(),
                "server:\n  port: 9201\n".into(),
            ),
            (
                "/r/ruoyi-modules/ruoyi-modules-system/src/main/java/SysUserController.java".into(),
                "@RestController\n@RequestMapping(\"/system/user\")\npublic class SysUserController {\n  @GetMapping(\"/list\")\n  public String list() { return \"\"; }\n}\n".into(),
            ),
        ];
        let res = scan_files("/r", "ruoyi", "http://localhost:8080", true, &files);
        assert_eq!(res.modules, vec!["ruoyi-api-system", "ruoyi-common-mongodb", "ruoyi-modules-system"]);
        assert_eq!(res.web_modules, vec!["ruoyi-modules-system"]);
        assert_eq!(res.module_base_urls.get("ruoyi-modules-system").map(String::as_str), Some("http://localhost:9201"));
        assert!(!res.module_base_urls.contains_key("ruoyi-api-system"));
        assert!(!res.module_base_urls.contains_key("ruoyi-common-mongodb"));
    }

    #[test]
    fn extracts_tag_operation_and_javadoc_controller_summary() {
        let src = r#"
package com.ruoyi.csm.controller;

/**
 * 交款方式控制器
 *
 * @author author
 */
@Tag(name = "交款方式管理接口")
@Slf4j
@RestController
@RequestMapping("/paymentMethod")
@RequiredArgsConstructor
public class PaymentMethodController extends BaseController {

    private final IPaymentMethodService paymentMethodService;

    @Operation(summary = "列表查询")
    @GetMapping("/list")
    public R<List<PaymentMethod>> getPaymentMethodList() {
        return R.ok(paymentMethodService.getPaymentMethodList());
    }

    @Operation(summary = "新增")
    @PostMapping
    public R<Void> add() { return R.ok(); }
}
"#;
        let files = vec![
            ("/w/ruoyi-modules/ruoyi-modules-csm/pom.xml".into(), "<project><artifactId>ruoyi-modules-csm</artifactId></project>".into()),
            ("/w/ruoyi-modules/ruoyi-modules-csm/src/main/java/com/ruoyi/csm/controller/PaymentMethodController.java".into(), src.into()),
        ];
        let res = scan_files("/w", "xiaowan", "http://localhost:8080", true, &files);
        assert_eq!(res.endpoints.len(), 2);
        assert_eq!(res.endpoints[0].controller, "PaymentMethodController");
        assert_eq!(res.endpoints[0].controller_summary, "交款方式管理接口");
        assert_eq!(res.endpoints[0].summary, "列表查询");
        assert_eq!(res.endpoints[0].path, "/paymentMethod/list");
        assert_eq!(res.endpoints[1].http_method, "POST");
        assert_eq!(res.endpoints[1].summary, "新增");
        assert_eq!(res.endpoints[1].path, "/paymentMethod");
    }

    #[test]
    fn extracts_tag_and_javadoc_with_extra_class_annotations() {
        let src = r#"
package com.ruoyi.openapi.controller;

import io.swagger.v3.oas.annotations.tags.Tag;
import org.springframework.validation.annotation.Validated;
import org.springframework.web.bind.annotation.*;

/**
 * 外部开放接口认证
 *
 * @author author
 */
@Validated
@Tag(name = "外部开放接口认证")
@RestController
@RequestMapping("/external/auth")
@RequiredArgsConstructor
public class ExternalAuthController {
    /**
     * 获取外部接口 token
     */
    @PostMapping("/token")
    public String token() { return ""; }
}
"#;
        let eps = parse_source_endpoints(
            "/repo/ruoyi-modules-openapi/src/ExternalAuthController.java",
            "ruoyi-modules-openapi/src/ExternalAuthController.java",
            "ruoyi-modules-openapi",
            "http://localhost:8080",
            src,
            &DtoIndex::default(),
        );
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].controller_summary, "外部开放接口认证");
        assert_eq!(eps[0].path, "/external/auth/token");
    }

    #[test]
    fn resolves_dtos_by_package_and_import_context() {
        let dto_a = r#"
package a;
import a.sub.NestedItem;
public class RequestDto {
    private String account;
    private NestedItem item;
}
"#;
        let nested_a = r#"
package a.sub;
public class NestedItem {
    private String code;
}
"#;
        let dto_z = r#"
package z;
import z.sub.NestedItem;
public class RequestDto {
    private Long invoiceId;
    private NestedItem item;
}
"#;
        let nested_z = r#"
package z.sub;
public class NestedItem {
    private Long wrongNumber;
}
"#;
        let ctrl_account = r#"
package c;
import a.RequestDto;
import org.springframework.web.bind.annotation.*;
@RestController
public class AccountController {
    @PostMapping("/account")
    public void save(@RequestBody RequestDto dto) {}
}
"#;
        let ctrl_ambiguous = r#"
package c;
import ext.RequestDto;
import org.springframework.web.bind.annotation.*;
@RestController
public class ExternalController {
    @PostMapping("/external")
    public void ext(@RequestBody RequestDto dto) {}
}
"#;
        let files = vec![
            ("/p/src/main/java/a/RequestDto.java".into(), dto_a.into()),
            ("/p/src/main/java/a/sub/NestedItem.java".into(), nested_a.into()),
            ("/p/src/main/java/z/RequestDto.java".into(), dto_z.into()),
            ("/p/src/main/java/z/sub/NestedItem.java".into(), nested_z.into()),
            ("/p/src/main/java/c/AccountController.java".into(), ctrl_account.into()),
            ("/p/src/main/java/c/ExternalController.java".into(), ctrl_ambiguous.into()),
        ];

        let res = scan_files("/p", "demo", "http://localhost:8080", true, &files);
        let acct = res.endpoints.iter().find(|e| e.path == "/account").unwrap();
        let acct_json: serde_json::Value = serde_json::from_str(acct.body_json.as_ref().unwrap()).unwrap();
        assert!(acct_json.get("account").is_some(), "expected a.RequestDto.account, got {acct_json}");
        assert!(acct_json.get("invoiceId").is_none(), "must not borrow z.RequestDto.invoiceId, got {acct_json}");
        assert!(acct_json["item"].get("code").is_some(), "expected a.sub.NestedItem.code, got {acct_json}");
        assert!(acct_json["item"].get("wrongNumber").is_none(), "must not borrow z.sub.NestedItem, got {acct_json}");

        let ext = res.endpoints.iter().find(|e| e.path == "/external").unwrap();
        let ext_json: serde_json::Value = serde_json::from_str(ext.body_json.as_ref().unwrap()).unwrap();
        assert_eq!(ext_json, serde_json::json!({}), "external/unmatched import must stay empty");
    }

    #[test]
    fn preserves_declaring_imports_for_inherited_dto_fields() {
        let item_a = r#"
package a.items;
public class Item {
    private String expected;
}
"#;
        let base_a = r#"
package a;
import a.items.Item;
public class Base {
    private Item detail;
}
"#;
        let item_b = r#"
package b.items;
public class Item {
    private Long wrong;
}
"#;
        let req_b = r#"
package b;
import a.Base;
import b.items.Item;
public class Request extends Base {
    private String name;
    private Item childItem;
}
"#;
        let req_b_no_item = r#"
package b;
import a.Base;
public class RequestNoChildItem extends Base {
    private String name;
}
"#;
        let ctrl = r#"
package c;
import b.Request;
import b.RequestNoChildItem;
import org.springframework.web.bind.annotation.*;
@RestController
public class InheritController {
    @PostMapping("/inherit")
    public void submit(@RequestBody Request req) {}

    @PostMapping("/inherit-clean")
    public void submitClean(@RequestBody RequestNoChildItem req) {}
}
"#;
        let files = vec![
            ("/p/src/main/java/a/items/Item.java".into(), item_a.into()),
            ("/p/src/main/java/a/Base.java".into(), base_a.into()),
            ("/p/src/main/java/b/items/Item.java".into(), item_b.into()),
            ("/p/src/main/java/b/Request.java".into(), req_b.into()),
            ("/p/src/main/java/b/RequestNoChildItem.java".into(), req_b_no_item.into()),
            ("/p/src/main/java/c/InheritController.java".into(), ctrl.into()),
        ];

        let res = scan_files("/p", "demo", "http://localhost:8080", true, &files);

        let ep = res.endpoints.iter().find(|e| e.path == "/inherit").unwrap();
        let body: serde_json::Value = serde_json::from_str(ep.body_json.as_ref().unwrap()).unwrap();
        assert!(body["detail"].get("expected").is_some(), "inherited field must use a.items.Item, got {body}");
        assert!(body["detail"].get("wrong").is_none(), "inherited field must not use child import b.items.Item, got {body}");
        assert!(body["childItem"].get("wrong").is_some(), "child field must still use b.items.Item, got {body}");
        assert!(body.get("name").is_some());

        let ep_clean = res.endpoints.iter().find(|e| e.path == "/inherit-clean").unwrap();
        let body_clean: serde_json::Value = serde_json::from_str(ep_clean.body_json.as_ref().unwrap()).unwrap();
        assert!(body_clean["detail"].get("expected").is_some(), "inherited field must resolve even when child has no Item import, got {body_clean}");
    }

    #[test]
    fn unbalanced_delimiters_in_annotation_strings_and_inline_annotations_do_not_drop_endpoints() {
        let open_api = r#"
package com.demo;
import org.springframework.web.bind.annotation.*;
@Api(tags = {"分包结算(进度-完工结算"})
@RestController
@RequestMapping("/v1/openApi")
public class OpenApiController {
    @PostMapping(value = "/frontCategoryTree/getDetailTree")
    @ApiOperation(value = "前台类目清单项树型结构获取,type = {(分包1 物料2 机械3 专业4 其他5)")
    @NoCheckToken
    public String getDetailTree(@RequestBody String req) {
        return req;
    }

    @GetMapping("/categoryTree/info")
    @ApiOperation(value = "品类详情")
    @NoCheckToken
    public String info(@RequestParam("id") Long id) {
        return "ok";
    }
}
"#;
        let inline_ctrl = r#"
package com.demo;
import org.springframework.web.bind.annotation.*;
@Slf4j
@RestController @RequestMapping("/v1/oss") public class OssController {
    @GetMapping("/policy") @NoCheckToken public String getPolicy() {
        return "ok";
    }

    @GetMapping("/export/zip") public void exportZip() {
    }
}
"#;
        let files = vec![
            ("/p/src/main/java/com/demo/OpenApiController.java".into(), open_api.into()),
            ("/p/src/main/java/com/demo/OssController.java".into(), inline_ctrl.into()),
        ];

        let res = scan_files("/p", "demo", "http://localhost:8080", true, &files);
        let paths: Vec<String> = res.endpoints.iter().map(|e| format!("{} {}", e.http_method, e.path)).collect();
        assert!(paths.contains(&"POST /v1/openApi/frontCategoryTree/getDetailTree".to_owned()), "got {paths:?}");
        assert!(paths.contains(&"GET /v1/openApi/categoryTree/info".to_owned()), "got {paths:?}");
        assert!(paths.contains(&"GET /v1/oss/policy".to_owned()), "got {paths:?}");
        assert!(paths.contains(&"GET /v1/oss/export/zip".to_owned()), "got {paths:?}");
    }
}
