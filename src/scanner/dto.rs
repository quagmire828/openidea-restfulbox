use super::{
    brace_delta, clean_comment_fragment, extract_annotation_str, is_class_or_interface_decl,
    split_top_level,
};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub(crate) struct DtoField {
    pub name: String,
    pub type_name: String,
    pub comment: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ImportContext {
    pub package: String,
    pub explicit: HashMap<String, String>,
    pub wildcards: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct DtoClass {
    pub imports: ImportContext,
    pub super_name: Option<String>,
    pub fields: Vec<DtoField>,
}

#[derive(Default)]
pub(crate) struct DtoIndex {
    by_fqn: HashMap<String, DtoClass>,
}

impl DtoIndex {
    fn insert(&mut self, fqn: String, dto: DtoClass) {
        self.by_fqn.insert(fqn, dto);
    }

    /// On-demand DTO loader: only reads and parses candidate DTO files referenced by actual
    /// endpoints (up to depth 3), avoiding parsing thousands of unrelated Service/DAO files.
    pub(crate) fn ensure_type_loaded<F>(
        &mut self,
        raw_type: &str,
        ctx: &ImportContext,
        depth: usize,
        read_by_stem: &mut F,
    ) where
        F: FnMut(&str) -> Vec<String>,
    {
        if depth >= 3 {
            return;
        }
        let trimmed = raw_type.trim();
        if let Some(inner) = extract_generic_arg(trimmed, &["List", "Set", "Collection", "ArrayList"]) {
            self.ensure_type_loaded(inner, ctx, depth + 1, read_by_stem);
            return;
        }
        let base = simple_type_name(trimmed).trim_end_matches('?');
        if base.is_empty()
            || is_simple_scalar(base)
            || matches!(
                base,
                "Object"
                    | "Map"
                    | "HashMap"
                    | "LinkedHashMap"
                    | "CharSequence"
                    | "Void"
                    | "void"
                    | "short"
                    | "Short"
                    | "byte"
                    | "Byte"
                    | "char"
                    | "Character"
                    | "MultipartFile"
            )
        {
            return;
        }

        if self.resolve(trimmed, ctx).is_none() {
            let mut stems_to_try = vec![base.to_owned()];
            let before_generic = trimmed.split('<').next().unwrap_or(trimmed).trim();
            if let Some((outer, _)) = before_generic.split_once('.') {
                let outer_clean = outer.trim();
                if !outer_clean.is_empty() && outer_clean != base {
                    stems_to_try.push(outer_clean.to_owned());
                }
            }
            for stem in stems_to_try {
                for src in read_by_stem(&stem) {
                    collect_dtos(&src, self);
                }
            }
        }

        let next_targets = self.resolve(trimmed, ctx).map(|dto| {
            let imports = dto.imports.clone();
            let sup = dto.super_name.clone();
            let field_types: Vec<String> = dto
                .fields
                .iter()
                .filter(|f| f.name != "serialVersionUID")
                .map(|f| f.type_name.clone())
                .collect();
            (imports, sup, field_types)
        });

        if let Some((dto_imports, sup, field_types)) = next_targets {
            if let Some(s) = sup {
                self.ensure_type_loaded(&s, &dto_imports, depth + 1, read_by_stem);
            }
            for ft in field_types {
                self.ensure_type_loaded(&ft, &dto_imports, depth + 1, read_by_stem);
            }
        }
    }

    pub fn resolve(&self, raw_type: &str, ctx: &ImportContext) -> Option<&DtoClass> {
        let base = raw_type
            .split('<')
            .next()
            .unwrap_or(raw_type)
            .trim()
            .trim_end_matches('?');
        if base.is_empty() {
            return None;
        }
        if base.contains('.') {
            if let Some(dto) = self.by_fqn.get(base) {
                return Some(dto);
            }
            if let Some((first, rest)) = base.split_once('.')
                && let Some(mapped) = ctx.explicit.get(first)
            {
                let fqn = format!("{mapped}.{rest}");
                if let Some(dto) = self.by_fqn.get(&fqn) {
                    return Some(dto);
                }
            }
            if !ctx.package.is_empty() {
                let fqn = format!("{}.{base}", ctx.package);
                if let Some(dto) = self.by_fqn.get(&fqn) {
                    return Some(dto);
                }
            }
            return None;
        }

        if let Some(fqn) = ctx.explicit.get(base) {
            return self.by_fqn.get(fqn);
        }

        let same_pkg = if ctx.package.is_empty() {
            base.to_owned()
        } else {
            format!("{}.{base}", ctx.package)
        };
        if let Some(dto) = self.by_fqn.get(&same_pkg) {
            return Some(dto);
        }

        let mut matched: Option<&DtoClass> = None;
        for pkg in &ctx.wildcards {
            let candidate = format!("{pkg}.{base}");
            if let Some(dto) = self.by_fqn.get(&candidate) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(dto);
            }
        }
        matched
    }
}

pub(super) fn extract_import_context(lines: &[&str]) -> ImportContext {
    let mut ctx = ImportContext::default();
    for raw in lines {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        if let Some(rest) = t.strip_prefix("package ") {
            let pkg = rest
                .split("//")
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(';')
                .trim();
            if !pkg.is_empty() {
                ctx.package = pkg.to_owned();
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("import ") {
            let imp = rest
                .split("//")
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(';')
                .trim();
            if imp.starts_with("static ") {
                continue;
            }
            if let Some(pkg) = imp.strip_suffix(".*") {
                if !pkg.is_empty() {
                    ctx.wildcards.push(pkg.to_owned());
                }
            } else if let Some((target, alias)) = imp.split_once(" as ") {
                let target = target.trim();
                let alias = alias.trim();
                if !target.is_empty() && !alias.is_empty() {
                    ctx.explicit.insert(alias.to_owned(), target.to_owned());
                }
            } else if let Some(simple) = imp.rsplit('.').next()
                && !simple.is_empty()
            {
                ctx.explicit.insert(simple.to_owned(), imp.to_owned());
            }
            continue;
        }
        if is_class_or_interface_decl(t) {
            break;
        }
    }
    ctx
}

fn qualify_name(pkg: &str, name: &str) -> String {
    if pkg.is_empty() {
        name.to_owned()
    } else {
        format!("{pkg}.{name}")
    }
}

pub(super) fn collect_dtos(content: &str, out: &mut DtoIndex) {
    let lines: Vec<&str> = content.lines().collect();
    let imports = extract_import_context(&lines);
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some((name, super_name, is_record)) = parse_type_header(trimmed) {
            let fqn = qualify_name(&imports.package, &name);
            if is_record {
                let mut sig = trimmed.to_owned();
                let mut j = i;
                while !sig.contains(')') && j + 1 < lines.len() {
                    j += 1;
                    sig.push(' ');
                    sig.push_str(lines[j].trim());
                }
                let mut fields = Vec::new();
                if let (Some(p1), Some(p2)) = (sig.find('('), sig.rfind(')'))
                    && p2 > p1
                {
                    for param in split_top_level(&sig[p1 + 1..p2], ',') {
                        if let Some((ty, nm)) = parse_param_type_and_name(&param) {
                            fields.push(DtoField {
                                name: nm,
                                type_name: ty,
                                comment: String::new(),
                            });
                        }
                    }
                }
                out.insert(fqn, DtoClass { imports: imports.clone(), super_name, fields });
                i = j + 1;
                continue;
            }

            let mut fields = Vec::new();
            let mut depth = brace_delta(trimmed);
            let mut j = i + 1;
            let mut pending_comment = String::new();
            while j < lines.len() && depth > 0 {
                let lt = lines[j].trim();
                if depth == 1 {
                    if lt.starts_with("/**") || lt.starts_with('*') || lt.starts_with("//") {
                        let c = clean_comment_fragment(lt);
                        if !c.is_empty() && pending_comment.is_empty() {
                            pending_comment = c;
                        }
                    } else if let Some(api_prop) = extract_annotation_str(lt, &["ApiModelProperty", "Schema"]) {
                        if !api_prop.is_empty() {
                            pending_comment = api_prop;
                        }
                    } else if let Some((ty, nm)) = parse_java_or_kt_field(lt) {
                        fields.push(DtoField {
                            name: nm,
                            type_name: ty,
                            comment: std::mem::take(&mut pending_comment),
                        });
                    } else if !lt.starts_with('@') && !lt.is_empty() {
                        pending_comment.clear();
                    }
                }
                depth += brace_delta(lt);
                j += 1;
            }
            if !fields.is_empty() || super_name.is_some() {
                out.insert(fqn, DtoClass { imports: imports.clone(), super_name, fields });
            }
            i = j;
            continue;
        }
        i += 1;
    }
}

fn parse_type_header(line: &str) -> Option<(String, Option<String>, bool)> {
    if line.starts_with("//") || line.starts_with("/*") || line.starts_with('*') {
        return None;
    }
    let is_record = line.contains("record ");
    let kw = if is_record {
        "record "
    } else if line.contains("class ") {
        "class "
    } else {
        return None;
    };
    let pos = line.find(kw)?;
    let rest = line[pos + kw.len()..].trim();
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if name.is_empty() {
        return None;
    }
    let super_name = if let Some(ext) = rest.find(" extends ") {
        let after = rest[ext + " extends ".len()..].trim();
        let sn: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
            .collect();
        if sn.is_empty() { None } else { Some(sn) }
    } else {
        None
    };
    Some((name, super_name, is_record))
}

fn parse_java_or_kt_field(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    if t.starts_with('@')
        || t.contains('(')
        || t.contains("static ")
        || t.starts_with("package ")
        || t.starts_with("import ")
        || t.starts_with("return ")
        || t.starts_with('{')
        || t.starts_with('}')
    {
        return None;
    }
    if let Some(rest) = t.strip_prefix("val ").or_else(|| t.strip_prefix("var ")) {
        let clean = rest.split('=').next()?.trim().trim_end_matches([',', ';']);
        let (nm, ty) = clean.split_once(':')?;
        return Some((ty.trim().trim_end_matches('?').to_owned(), nm.trim().to_owned()));
    }
    if !t.ends_with(';') {
        return None;
    }
    let no_semi = t.trim_end_matches(';').split('=').next()?.trim();
    parse_param_type_and_name(no_semi)
}

pub(super) fn parse_param_type_and_name(decl: &str) -> Option<(String, String)> {
    let t = decl
        .trim()
        .trim_start_matches("final ")
        .trim_start_matches("private ")
        .trim_start_matches("protected ")
        .trim_start_matches("public ");
    if let Some((nm, ty)) = t.split_once(':') {
        let nm_clean = nm.split_whitespace().last()?.trim();
        let ty_clean = ty.split('=').next()?.trim().trim_end_matches('?');
        if !nm_clean.is_empty() && !ty_clean.is_empty() {
            return Some((ty_clean.to_owned(), nm_clean.to_owned()));
        }
    }
    let last_space = t.rfind(|c: char| c.is_whitespace())?;
    let ty = t[..last_space].trim();
    let nm = t[last_space..].trim();
    if ty.is_empty() || nm.is_empty() {
        None
    } else {
        Some((ty.to_owned(), nm.to_owned()))
    }
}

pub(super) fn simple_type_name(ty: &str) -> &str {
    ty.split('<')
        .next()
        .unwrap_or(ty)
        .rsplit('.')
        .next()
        .unwrap_or(ty)
        .trim()
}

pub(super) fn is_simple_scalar(ty: &str) -> bool {
    matches!(
        simple_type_name(ty),
        "String"
            | "int"
            | "Integer"
            | "long"
            | "Long"
            | "double"
            | "Double"
            | "float"
            | "Float"
            | "boolean"
            | "Boolean"
            | "BigDecimal"
            | "LocalDate"
            | "LocalDateTime"
            | "Date"
            | "Int"
    )
}

pub(super) fn is_simple_scalar_or_query_dto(ty: &str) -> bool {
    is_simple_scalar(ty)
        || ty.contains("Query")
        || ty.contains("Param")
        || ty.contains("DTO")
        || ty.contains("Dto")
        || ty.contains("Page")
}

pub(super) fn sample_scalar_str(ty: &str) -> String {
    match simple_type_name(ty) {
        "int" | "Integer" | "long" | "Long" | "Int" | "short" | "Short" => "1".into(),
        "double" | "Double" | "float" | "Float" | "BigDecimal" => "0.0".into(),
        "boolean" | "Boolean" => "true".into(),
        "LocalDate" => "2026-01-01".into(),
        "LocalDateTime" | "Date" => "2026-01-01 00:00:00".into(),
        _ => "".into(),
    }
}

pub(super) fn collect_all_fields<'a>(
    dto: &'a DtoClass,
    dto_index: &'a DtoIndex,
    depth: usize,
) -> Vec<(&'a DtoField, &'a ImportContext)> {
    let mut fields = Vec::new();
    if depth < 3
        && let Some(sup) = &dto.super_name
        && let Some(parent) = dto_index.resolve(sup, &dto.imports)
    {
        fields.extend(collect_all_fields(parent, dto_index, depth + 1));
    }
    for f in &dto.fields {
        fields.push((f, &dto.imports));
    }
    fields
}

pub(super) fn build_sample_json(
    ty: &str,
    dto_index: &DtoIndex,
    ctx: &ImportContext,
    depth: usize,
) -> serde_json::Value {
    let trimmed = ty.trim();
    if let Some(inner) = extract_generic_arg(trimmed, &["List", "Set", "Collection", "ArrayList"]) {
        return serde_json::Value::Array(vec![build_sample_json(inner, dto_index, ctx, depth + 1)]);
    }
    let base = simple_type_name(trimmed);
    match base {
        "String" | "CharSequence" => serde_json::Value::String("".into()),
        "int" | "Integer" | "long" | "Long" | "Int" | "short" | "Short" => serde_json::json!(0),
        "double" | "Double" | "float" | "Float" | "BigDecimal" => serde_json::json!(0.0),
        "boolean" | "Boolean" => serde_json::json!(false),
        "LocalDate" => serde_json::json!("2026-01-01"),
        "LocalDateTime" | "Date" => serde_json::json!("2026-01-01T00:00:00"),
        "Map" | "HashMap" | "LinkedHashMap" => serde_json::json!({}),
        _ => {
            if depth >= 3 {
                return serde_json::json!({});
            }
            if let Some(dto) = dto_index.resolve(trimmed, ctx) {
                let mut map = serde_json::Map::new();
                for (f, decl_imports) in collect_all_fields(dto, dto_index, 0) {
                    if f.name == "serialVersionUID" {
                        continue;
                    }
                    map.insert(f.name.clone(), build_sample_json(&f.type_name, dto_index, decl_imports, depth + 1));
                }
                serde_json::Value::Object(map)
            } else {
                serde_json::json!({})
            }
        }
    }
}

fn extract_generic_arg<'a>(ty: &'a str, wrappers: &[&str]) -> Option<&'a str> {
    let base = simple_type_name(ty);
    if !wrappers.contains(&base) {
        return None;
    }
    let lt = ty.find('<')?;
    let gt = ty.rfind('>')?;
    if gt > lt + 1 {
        Some(ty[lt + 1..gt].trim())
    } else {
        None
    }
}
