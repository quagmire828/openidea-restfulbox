use std::collections::BTreeSet;

#[derive(Clone, Debug)]
pub(crate) struct ModuleInfo {
    pub name: String,
    pub dir_prefix: String,
    pub base_url: Option<String>,
    pub is_web_manifest: bool,
    pub has_web_entry: bool,
    pub has_web_config: bool,
}

pub(crate) fn is_source_file(path: &str) -> bool {
    path.ends_with(".java") || path.ends_with(".kt")
}

pub(crate) fn is_ignored_path(abs_path: &str, root: &str, exclude_tests: bool) -> bool {
    let rel = make_rel_path(abs_path, root);
    let norm = rel.replace('\\', "/");
    if norm.contains("/target/")
        || norm.starts_with("target/")
        || norm.contains("/build/")
        || norm.starts_with("build/")
        || norm.contains("/node_modules/")
        || norm.starts_with("node_modules/")
        || norm.contains("/.git/")
        || norm.starts_with(".git/")
        || norm.contains("/.m2/")
        || norm.starts_with(".m2/")
    {
        return true;
    }
    exclude_tests
        && (norm.contains("/src/test/")
            || norm.starts_with("src/test/")
            || norm.starts_with("tests/")
            || norm.contains("/tests/"))
}

pub(crate) fn make_rel_path(abs_path: &str, root: &str) -> String {
    let clean_root = root.trim_end_matches(['/', '\\']);
    if let Some(rest) = abs_path.strip_prefix(clean_root) {
        rest.trim_start_matches(['/', '\\']).to_owned()
    } else {
        abs_path.to_owned()
    }
}

pub(super) fn has_web_manifest_deps(content: &str) -> bool {
    if content.contains("<packaging>pom</packaging>") {
        return false;
    }
    [
        "spring-boot-starter-web",
        "spring-boot-starter-webflux",
        "spring-boot-starter-jetty",
        "spring-boot-starter-undertow",
        "spring-boot-starter-tomcat",
        "<packaging>war</packaging>",
        "quarkus-rest",
        "quarkus-resteasy",
        "micronaut-http-server",
        "ktor-server",
    ]
    .iter()
    .any(|kw| content.contains(kw))
}

pub(crate) fn has_web_bootstrap_marker(content: &str) -> bool {
    content.contains("@SpringBootApplication")
        || content.contains("@SpringCloudApplication")
        || content.contains("SpringApplication.run(")
        || content.contains("@EnableWebMvc")
        || content.contains("@ApplicationPath")
}

pub(crate) fn discover_modules(root: &str, project_name: &str, files: &[(String, String)]) -> Vec<ModuleInfo> {
    let mut modules = Vec::new();
    let mut gradle_web_dirs: BTreeSet<String> = BTreeSet::new();
    for (abs_path, content) in files {
        let rel = make_rel_path(abs_path, root).replace('\\', "/");
        if rel == "pom.xml" || rel.ends_with("/pom.xml") {
            let dir_prefix = rel
                .strip_suffix("pom.xml")
                .unwrap_or("")
                .trim_end_matches('/')
                .to_owned();
            let name = extract_pom_artifact_id(content).unwrap_or_else(|| {
                dir_prefix
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(project_name)
                    .to_owned()
            });
            modules.push(ModuleInfo {
                name,
                dir_prefix,
                base_url: None,
                is_web_manifest: has_web_manifest_deps(content),
                has_web_entry: false,
                has_web_config: false,
            });
        } else if rel == "settings.gradle" || rel == "settings.gradle.kts" {
            for inc in extract_gradle_includes(content) {
                let dir_prefix = inc.trim_start_matches(':').replace(':', "/");
                let name = dir_prefix
                    .rsplit('/')
                    .next()
                    .unwrap_or(&dir_prefix)
                    .to_owned();
                modules.push(ModuleInfo {
                    name,
                    dir_prefix,
                    base_url: None,
                    is_web_manifest: false,
                    has_web_entry: false,
                    has_web_config: false,
                });
            }
        } else if (rel == "build.gradle"
            || rel == "build.gradle.kts"
            || rel.ends_with("/build.gradle")
            || rel.ends_with("/build.gradle.kts"))
            && has_web_manifest_deps(content)
        {
            let dir_prefix = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("").to_owned();
            gradle_web_dirs.insert(dir_prefix);
        }
    }
    for m in &mut modules {
        if gradle_web_dirs.contains(&m.dir_prefix) {
            m.is_web_manifest = true;
        }
    }
    // Longest dir_prefix first so child modules match before root pom.xml.
    modules.sort_by(|a, b| b.dir_prefix.len().cmp(&a.dir_prefix.len()));
    modules
}

pub(crate) fn match_module(rel_path: &str, modules: &[ModuleInfo], _project_name: &str) -> Option<ModuleInfo> {
    let norm = rel_path.replace('\\', "/");
    for m in modules {
        if m.dir_prefix.is_empty() {
            return Some(m.clone());
        }
        if norm == m.dir_prefix || norm.starts_with(&format!("{}/", m.dir_prefix)) {
            return Some(m.clone());
        }
    }
    None
}

pub(crate) fn fallback_module_name(rel_path: &str, project_name: &str) -> String {
    let norm = rel_path.replace('\\', "/");
    if let Some(pos) = norm.find("/src/") {
        let prefix = &norm[..pos];
        if let Some(last) = prefix.rsplit('/').next()
            && !last.is_empty()
        {
            return last.to_owned();
        }
    }
    project_name.to_owned()
}

fn extract_pom_artifact_id(pom: &str) -> Option<String> {
    let stripped = if let (Some(s), Some(e)) = (pom.find("<parent>"), pom.find("</parent>"))
        && e > s
    {
        format!("{}{}", &pom[..s], &pom[e + "</parent>".len()..])
    } else {
        pom.to_owned()
    };
    let start = stripped.find("<artifactId>")? + "<artifactId>".len();
    let end = stripped[start..].find("</artifactId>")? + start;
    let id = stripped[start..end].trim();
    if id.is_empty() { None } else { Some(id.to_owned()) }
}

fn extract_gradle_includes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("include") {
            let mut rest = t;
            while let Some(q1) = rest.find(['\'', '"']) {
                let quote = rest.as_bytes()[q1] as char;
                let after = &rest[q1 + 1..];
                if let Some(q2) = after.find(quote) {
                    out.push(after[..q2].to_owned());
                    rest = &after[q2 + 1..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

pub(crate) fn discover_config_urls(root: &str, files: &[(String, String)]) -> Vec<(String, String)> {
    let mut ranked: Vec<(String, u8, String)> = Vec::new();
    for (abs_path, content) in files {
        let rel = make_rel_path(abs_path, root).replace('\\', "/");
        let file_name = rel.rsplit('/').next().unwrap_or("");
        let is_app_cfg = (file_name.starts_with("application") || file_name.starts_with("bootstrap"))
            && (file_name.ends_with(".yml")
                || file_name.ends_with(".yaml")
                || file_name.ends_with(".properties"));
        if !is_app_cfg || is_ignored_path(abs_path, root, true) {
            continue;
        }
        let prefix = if rel.starts_with("src/") {
            String::new()
        } else if let Some((mod_dir, _)) = rel.split_once("/src/") {
            mod_dir.trim_end_matches('/').to_owned()
        } else {
            rel.rsplit_once('/')
                .map(|(d, _)| d.trim_end_matches('/').to_owned())
                .unwrap_or_default()
        };
        let (port, ctx_path) = if file_name.ends_with(".properties") {
            parse_properties_server(content)
        } else {
            parse_yaml_server(content)
        };
        if port.is_some() || ctx_path.is_some() {
            let p = port.unwrap_or(8080);
            let cp = ctx_path
                .map(|c| {
                    let c = c.trim().trim_matches(['"', '\'']).trim_end_matches('/').to_owned();
                    if c.is_empty() { String::new() } else if c.starts_with('/') { c } else { format!("/{c}") }
                })
                .unwrap_or_default();
            // Prefer local/default config over dev/test/prod when multiple profiles exist.
            let lower = rel.to_ascii_lowercase();
            let priority = if lower.contains("/local/") || lower.contains("application-local.") {
                0
            } else if file_name == "application.yml"
                || file_name == "application.yaml"
                || file_name == "application.properties"
            {
                1
            } else if lower.contains("/dev/") || lower.contains("application-dev.") {
                2
            } else {
                3
            };
            ranked.push((prefix, priority, format!("http://localhost:{p}{cp}")));
        }
    }
    ranked.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(prefix, _, url)| (prefix, url)).collect()
}

pub(crate) fn find_best_url(dir_prefix: &str, configs: &[(String, String)]) -> Option<String> {
    for (cfg_prefix, url) in configs {
        if cfg_prefix == dir_prefix
            || (!cfg_prefix.is_empty() && dir_prefix.starts_with(&format!("{cfg_prefix}/")))
        {
            return Some(url.clone());
        }
    }
    configs.iter().find(|(p, _)| p.is_empty()).map(|(_, u)| u.clone())
}

fn parse_properties_server(content: &str) -> (Option<u16>, Option<String>) {
    let mut port = None;
    let mut ctx = None;
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with('#') || t.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key == "server.port" {
                port = val.parse().ok();
            } else if key == "server.servlet.context-path" || key == "server.context-path" {
                ctx = Some(val.to_owned());
            }
        }
    }
    (port, ctx)
}

fn parse_yaml_server(content: &str) -> (Option<u16>, Option<String>) {
    let mut port = None;
    let mut ctx = None;
    let mut in_server = false;
    let mut server_indent = 0usize;
    let mut in_servlet = false;
    let mut servlet_indent = 0usize;

    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent <= server_indent && !trimmed.starts_with("server:") {
            in_server = false;
            in_servlet = false;
        }
        if trimmed.starts_with("server:") {
            in_server = true;
            server_indent = indent;
            in_servlet = false;
            continue;
        }
        if in_server {
            if indent <= servlet_indent && !trimmed.starts_with("servlet:") {
                in_servlet = false;
            }
            if trimmed.starts_with("servlet:") {
                in_servlet = true;
                servlet_indent = indent;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("port:")
                && !in_servlet
            {
                let val = rest.split('#').next().unwrap_or("").trim().trim_matches(['"', '\'']);
                if let Ok(p) = val.parse::<u16>() {
                    port = Some(p);
                }
            } else if let Some(rest) = trimmed.strip_prefix("context-path:")
                && (in_servlet || indent > server_indent)
            {
                let val = rest.split('#').next().unwrap_or("").trim().trim_matches(['"', '\'']);
                if !val.is_empty() {
                    ctx = Some(val.to_owned());
                }
            }
        }
    }
    (port, ctx)
}
