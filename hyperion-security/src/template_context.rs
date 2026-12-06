// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Cross-file template auto-escape analysis for Spring MVC views (Thymeleaf & FreeMarker).
//!
//! In Spring MVC applications using Thymeleaf (`.html`/`.htm`) or HTML-escaped FreeMarker
//! (`.ftlh`), `Model.addAttribute(...)` / `ModelAndView.addObject(...)` / `Map.put(...)`
//! values are HTML-escaped by default (`th:text`, `[[${...}]]`, `${x}` in `.ftlh`).
//! Flagging every `Model.addAttribute` blindly produces high false-positive rates on
//! idiomatic Spring applications.
//!
//! This module indexes template files under workspace `templates/` directories and analyzes
//! each template for unescaped rendering sinks (`th:utext`, `[(${...})]`, FreeMarker
//! `?no_esc`, unescaped `.ftl` interpolations, and dangerous event/URL attribute contexts).
//! When a controller renders a known template:
//! - Safe auto-escaped templates suppress the `Model.addAttribute` XSS false positive.
//! - Unescaped directives confirm the XSS and attach the exact template file and line number.
//! - Workspaces with no indexed templates preserve conservative XSS reporting.

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Supported server-side HTML template engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateEngine {
    /// Thymeleaf HTML template (auto-escapes by default except `th:utext`, `[(${...})]`, etc.).
    Thymeleaf,
    /// FreeMarker `.ftlh` (HTML auto-escaping enabled by default unless `?no_esc`).
    FreeMarkerAutoEscaped,
    /// FreeMarker `.ftl` (unescaped by default unless `<#ftl output_format="HTML">` or `<#escape>`).
    FreeMarkerRaw,
}

/// An unescaped rendering sink discovered inside a template file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnescapedTemplateSink {
    pub template_path: PathBuf,
    pub line: u32,
    pub directive: String,
    /// Root model attribute identifier referenced inside the expression, if statically identifiable.
    /// For example, `th:utext="${user.bio}"` -> `Some("user")`.
    pub attribute_root: Option<String>,
    pub snippet: String,
}

/// Parsed security summary of a single template file.
#[derive(Debug, Clone)]
pub struct TemplateFileSummary {
    pub path: PathBuf,
    pub engine: TemplateEngine,
    /// Unescaped sinks found in this template.
    pub unescaped_sinks: Vec<UnescapedTemplateSink>,
    /// Model attribute roots referenced safely via auto-escaping directives.
    pub escaped_attributes: HashSet<String>,
}

/// Result of correlating a controller `Model.addAttribute` / `ModelAndView.addObject` call
/// against indexed workspace templates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateXssVerdict {
    /// No template files are indexed for this workspace; keep conservative reporting.
    NoTemplatesIndexed,
    /// At least one matching template renders the attribute (or dynamic expression) unescaped.
    UnescapedSink(UnescapedTemplateSink),
    /// Matching template(s) exist and use only auto-escaping directives for this attribute.
    AutoEscapedSafe,
}

/// Directories that never hold JVM server-side templates and should be skipped during
/// workspace discovery (e.g., frontend/build/report trees in polyglot monorepos).
const IGNORED_MONOREPO_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    "out",
    "coverage",
    "playwright-report",
    "storybook-static",
    "static",
    "public",
    "__pycache__",
    "venv",
];

/// Returns `true` if `dir` directly contains a JVM build marker (`pom.xml`, Gradle, SBT).
#[must_use]
pub fn is_jvm_build_root(dir: &Path) -> bool {
    [
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "build.sbt",
    ]
    .iter()
    .any(|marker| dir.join(marker).is_file())
}

/// Returns `true` if `dir` looks like a JVM module root (build file or standard `src/main/{lang}` layout).
#[must_use]
pub fn is_jvm_module_root(dir: &Path) -> bool {
    if is_jvm_build_root(dir) {
        return true;
    }
    let src_main = dir.join("src").join("main");
    ["java", "kotlin", "groovy", "scala"]
        .iter()
        .any(|lang| src_main.join(lang).is_dir())
        || src_main.join("resources").join("templates").is_dir()
}

/// Returns `true` if `path` has a supported server-side template file extension.
#[must_use]
pub fn is_template_extension(path: &Path) -> bool {
    template_engine_for_path(path).is_some()
}

fn template_engine_for_path(path: &Path) -> Option<TemplateEngine> {
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => Some(TemplateEngine::Thymeleaf),
        "ftlh" => Some(TemplateEngine::FreeMarkerAutoEscaped),
        "ftl" => Some(TemplateEngine::FreeMarkerRaw),
        _ => None,
    }
}

fn is_ignored_dir_name(name: &str) -> bool {
    name.starts_with('.') || IGNORED_MONOREPO_DIRS.contains(&name)
}

fn is_frontend_only_subdir(dir: &Path) -> bool {
    dir.join("package.json").is_file() && !is_jvm_module_root(dir)
}

fn has_nearby_jvm_sources(root: &Path, follow_symlinks: bool) -> bool {
    let walker = WalkDir::new(root)
        .max_depth(4)
        .follow_links(follow_symlinks)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy();
                if is_ignored_dir_name(&name) || is_frontend_only_subdir(entry.path()) {
                    return false;
                }
            }
            true
        });

    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext, "java" | "kt" | "kts" | "groovy" | "scala"))
        {
            return true;
        }
    }
    false
}

/// Discover JVM module roots under `root` (including `root` itself and multi-module /
/// polyglot monorepo subprojects), skipping hidden, build-output, and frontend-only subtrees.
#[must_use]
pub fn discover_jvm_module_roots(root: &Path, follow_symlinks: bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let walker = WalkDir::new(root)
        .max_depth(4)
        .follow_links(follow_symlinks)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if !entry.file_type().is_dir() {
                return false;
            }
            let name = entry.file_name().to_string_lossy();
            if is_ignored_dir_name(&name) {
                return false;
            }
            // In polyglot monorepos (e.g., backend/ + frontend/), never descend into
            // a standalone JS/TS package subtree that has no JVM build marker.
            if is_frontend_only_subdir(entry.path()) {
                return false;
            }
            true
        });

    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path();
        if is_jvm_module_root(dir) && !roots.iter().any(|existing| existing == dir) {
            roots.push(dir.to_path_buf());
        }
    }

    // If `root` is nested inside a JVM module (e.g. `src/main/java`), climb ancestors
    // up to the nearest build or `.git` boundary.
    if roots.is_empty() {
        for ancestor in root.ancestors().take(8) {
            if is_jvm_module_root(ancestor) {
                roots.push(ancestor.to_path_buf());
                break;
            }
            if ancestor.join(".git").exists() {
                break;
            }
        }
    }

    roots
}

/// Workspace index of HTML templates keyed by Spring MVC logical view name
/// (e.g., `"owners/ownerDetails"` -> `templates/owners/ownerDetails.html`).
#[derive(Debug, Default, Clone)]
pub struct WorkspaceTemplates {
    template_roots: Vec<PathBuf>,
    templates: HashMap<String, TemplateFileSummary>,
}

impl WorkspaceTemplates {
    /// Discover and analyze Thymeleaf / FreeMarker templates reachable from `root`.
    ///
    /// Returns an empty index for pure non-JVM workspaces (e.g. standalone HTML/JS/Python
    /// projects) and skips frontend-only subtrees in polyglot monorepos.
    #[must_use]
    pub fn from_root(root: &Path, follow_symlinks: bool) -> Self {
        let jvm_module_roots = discover_jvm_module_roots(root, follow_symlinks);
        let has_jvm_context =
            !jvm_module_roots.is_empty() || has_nearby_jvm_sources(root, follow_symlinks);
        if !has_jvm_context {
            return Self::default();
        }

        let mut search_roots = Vec::new();
        let mut push_candidate = |candidate: PathBuf| {
            if candidate.is_dir() && !search_roots.contains(&candidate) {
                search_roots.push(candidate);
            }
        };

        // Module-scoped template roots (covers single-module, Gradle/Maven multi-module,
        // and polyglot monorepos with e.g. `backend/src/main/resources/templates`).
        for module_root in &jvm_module_roots {
            push_candidate(
                module_root
                    .join("src")
                    .join("main")
                    .join("resources")
                    .join("templates"),
            );
            push_candidate(module_root.join("resources").join("templates"));
            if !is_frontend_only_subdir(module_root) {
                push_candidate(module_root.join("templates"));
            }
        }

        // Direct `templates/` inside root, or sibling `resources/templates` when scanning `src/main/java`.
        for ancestor in root.ancestors().take(8) {
            if !is_frontend_only_subdir(ancestor) {
                push_candidate(ancestor.join("templates"));
            }
            push_candidate(ancestor.join("resources").join("templates"));
            push_candidate(
                ancestor
                    .join("src")
                    .join("main")
                    .join("resources")
                    .join("templates"),
            );
            // Stop climbing once we find a Maven/Gradle/git workspace root.
            if is_jvm_build_root(ancestor) || ancestor.join(".git").exists() {
                break;
            }
        }

        let mut instance = Self {
            template_roots: search_roots.clone(),
            templates: HashMap::new(),
        };

        for template_root in &search_roots {
            for entry in WalkDir::new(template_root)
                .max_depth(8)
                .follow_links(follow_symlinks)
                .into_iter()
                .filter_entry(|entry| {
                    if entry.depth() == 0 {
                        return true;
                    }
                    if entry.file_type().is_dir() {
                        let name = entry.file_name().to_string_lossy();
                        return !is_ignored_dir_name(&name);
                    }
                    true
                })
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
            {
                let _ = instance.upsert_under_root(template_root, entry.path());
            }
        }

        instance
    }

    fn upsert_under_root(&mut self, template_root: &Path, path: &Path) -> bool {
        let Some(engine) = template_engine_for_path(path) else {
            return false;
        };
        let Ok(rel) = path.strip_prefix(template_root) else {
            return false;
        };
        // Never index static assets or hidden/build directories under a template root.
        if rel.parent().is_some_and(|parent| {
            parent
                .components()
                .any(|c| is_ignored_dir_name(&c.as_os_str().to_string_lossy()))
        }) {
            return false;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            return false;
        };
        let view_name = logical_view_name(rel);
        let summary = analyze_template(path, &content, engine);
        self.templates.insert(view_name, summary);
        true
    }

    /// Discovered template root directories in this workspace.
    #[must_use]
    pub fn template_roots(&self) -> &[PathBuf] {
        &self.template_roots
    }

    /// Incrementally insert or update a single template file if it lies inside one of the
    /// workspace's JVM template roots. Returns `true` if the template index was updated.
    pub fn upsert_file(&mut self, path: &Path) -> bool {
        let Some(template_root) = self.matching_template_root(path) else {
            return false;
        };
        self.upsert_under_root(&template_root, path)
    }

    /// Incrementally remove a deleted template file from the index. Returns `true` if an
    /// entry was removed.
    pub fn remove_file(&mut self, path: &Path) -> bool {
        let before = self.templates.len();
        self.templates.retain(|_, summary| summary.path != path);
        self.templates.len() != before
    }

    /// Returns `true` if `path` lies inside a tracked JVM template root.
    #[must_use]
    pub fn is_tracked_template_path(&self, path: &Path) -> bool {
        is_template_extension(path) && self.matching_template_root(path).is_some()
    }

    fn matching_template_root(&self, path: &Path) -> Option<PathBuf> {
        if let Some(root) = self
            .template_roots
            .iter()
            .find(|root| path.starts_with(root))
        {
            return Some(root.clone());
        }
        // Handle newly created `src/main/resources/templates/...` directories that did not
        // exist during initial discovery.
        for ancestor in path.ancestors().skip(1) {
            if ancestor.file_name().and_then(|n| n.to_str()) == Some("templates")
                && ancestor
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("resources")
            {
                let candidate = ancestor.to_path_buf();
                return Some(candidate);
            }
        }
        None
    }

    /// Returns `true` if no template files were discovered in the workspace.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    /// Number of indexed templates.
    #[must_use]
    pub fn len(&self) -> usize {
        self.templates.len()
    }

    /// Look up a template summary by logical view name (leading/trailing slashes and
    /// extensions are normalized).
    #[must_use]
    pub fn get_view(&self, view_name: &str) -> Option<&TemplateFileSummary> {
        let normalized = normalize_view_name(view_name);
        self.templates.get(&normalized)
    }

    /// Evaluate whether pushing `attribute_name` into a Spring MVC model inside a controller
    /// method/class is safe (auto-escaped) or reaches an unescaped template sink.
    ///
    /// - `method_views`: logical view names returned directly by the enclosing method.
    /// - `class_views`: logical view names returned by any method in the enclosing controller class
    ///   (used when the model is populated inside a helper or `@ModelAttribute` method).
    #[must_use]
    pub fn evaluate_model_xss(
        &self,
        attribute_name: Option<&str>,
        method_views: &[String],
        class_views: &[String],
    ) -> TemplateXssVerdict {
        if self.templates.is_empty() {
            return TemplateXssVerdict::NoTemplatesIndexed;
        }

        // Choose candidate templates: prefer views returned directly by the method,
        // then views referenced by the enclosing controller class, then all workspace templates.
        let mut candidates: Vec<&TemplateFileSummary> = Vec::new();
        for view in method_views {
            if let Some(summary) = self.get_view(view) {
                candidates.push(summary);
            }
        }
        if candidates.is_empty() {
            for view in class_views {
                if let Some(summary) = self.get_view(view) {
                    candidates.push(summary);
                }
            }
        }
        if candidates.is_empty() {
            // If method explicitly returned only redirects (no HTML views), don't flag HTML XSS.
            if !method_views.is_empty()
                && method_views
                    .iter()
                    .all(|v| v.starts_with("redirect:") || v.starts_with("forward:"))
            {
                return TemplateXssVerdict::AutoEscapedSafe;
            }
            candidates.extend(self.templates.values());
        }

        // Check whether any candidate template renders this attribute via an unescaped sink.
        for template in &candidates {
            if let Some(sink) = find_matching_unescaped_sink(template, attribute_name) {
                return TemplateXssVerdict::UnescapedSink(sink.clone());
            }
        }

        // If at least one candidate template was resolved and none have a matching unescaped
        // sink, the template engine auto-escapes this attribute.
        TemplateXssVerdict::AutoEscapedSafe
    }
}

fn find_matching_unescaped_sink<'a>(
    template: &'a TemplateFileSummary,
    attribute_name: Option<&str>,
) -> Option<&'a UnescapedTemplateSink> {
    if template.unescaped_sinks.is_empty() {
        return None;
    }
    match attribute_name {
        Some(attr) => template.unescaped_sinks.iter().find(|sink| {
            sink.attribute_root
                .as_deref()
                .is_none_or(|root| root == attr)
        }),
        None => template.unescaped_sinks.first(),
    }
}

fn logical_view_name(rel_path: &Path) -> String {
    let mut normalized = rel_path.to_string_lossy().replace('\\', "/");
    for suffix in [".html", ".htm", ".ftlh", ".ftl"] {
        if let Some(stripped) = normalized.strip_suffix(suffix) {
            normalized = stripped.to_string();
            break;
        }
    }
    normalized.trim_start_matches('/').to_string()
}

fn normalize_view_name(view: &str) -> String {
    let trimmed = view.trim().trim_start_matches('/');
    for suffix in [".html", ".htm", ".ftlh", ".ftl"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

/// Analyze a single template file's contents for escaped vs. unescaped attribute usages.
#[must_use]
pub fn analyze_template(path: &Path, content: &str, engine: TemplateEngine) -> TemplateFileSummary {
    let mut unescaped_sinks = Vec::new();
    let mut escaped_attributes = HashSet::new();

    // FreeMarker `.ftl` files can opt into HTML auto-escaping via header directives.
    let effective_engine = if engine == TemplateEngine::FreeMarkerRaw
        && (content.contains("output_format=\"HTML\"")
            || content.contains("output_format='HTML'")
            || content.contains("<#escape ")
            || content.contains("<#autoesc>"))
    {
        TemplateEngine::FreeMarkerAutoEscaped
    } else {
        engine
    };

    for (idx, line) in content.lines().enumerate() {
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        match effective_engine {
            TemplateEngine::Thymeleaf => {
                analyze_thymeleaf_line(
                    path,
                    line,
                    line_no,
                    &mut unescaped_sinks,
                    &mut escaped_attributes,
                );
            }
            TemplateEngine::FreeMarkerAutoEscaped => {
                analyze_freemarker_line(
                    path,
                    line,
                    line_no,
                    true,
                    &mut unescaped_sinks,
                    &mut escaped_attributes,
                );
            }
            TemplateEngine::FreeMarkerRaw => {
                analyze_freemarker_line(
                    path,
                    line,
                    line_no,
                    false,
                    &mut unescaped_sinks,
                    &mut escaped_attributes,
                );
            }
        }
    }

    TemplateFileSummary {
        path: path.to_path_buf(),
        engine: effective_engine,
        unescaped_sinks,
        escaped_attributes,
    }
}

fn analyze_thymeleaf_line(
    path: &Path,
    line: &str,
    line_no: u32,
    unescaped_sinks: &mut Vec<UnescapedTemplateSink>,
    escaped_attributes: &mut HashSet<String>,
) {
    // 1. `th:utext="..."` or `data-th-utext="..."` — explicitly disables HTML escaping.
    for directive in ["th:utext", "data-th-utext"] {
        if let Some(attr_val) = extract_html_attr_value(line, directive) {
            let roots = extract_dollar_expr_roots(&attr_val);
            if roots.is_empty() {
                unescaped_sinks.push(UnescapedTemplateSink {
                    template_path: path.to_path_buf(),
                    line: line_no,
                    directive: directive.to_string(),
                    attribute_root: None,
                    snippet: line.trim().to_string(),
                });
            } else {
                for root in roots {
                    unescaped_sinks.push(UnescapedTemplateSink {
                        template_path: path.to_path_buf(),
                        line: line_no,
                        directive: directive.to_string(),
                        attribute_root: Some(root),
                        snippet: line.trim().to_string(),
                    });
                }
            }
        }
    }

    // 2. Unescaped Thymeleaf inline expression: `[(${expr})]`
    let mut rest = line;
    while let Some(pos) = rest.find("[(") {
        let after = &rest[pos + 2..];
        if let Some(end) = after.find(")]") {
            let inner = &after[..end];
            let roots = extract_dollar_expr_roots(inner);
            if roots.is_empty() {
                unescaped_sinks.push(UnescapedTemplateSink {
                    template_path: path.to_path_buf(),
                    line: line_no,
                    directive: "[(...)]".to_string(),
                    attribute_root: None,
                    snippet: line.trim().to_string(),
                });
            } else {
                for root in roots {
                    unescaped_sinks.push(UnescapedTemplateSink {
                        template_path: path.to_path_buf(),
                        line: line_no,
                        directive: "[(...)]".to_string(),
                        attribute_root: Some(root),
                        snippet: line.trim().to_string(),
                    });
                }
            }
            rest = &after[end + 2..];
        } else {
            break;
        }
    }

    // 3. Dangerous event-handler attributes (`th:onclick`, `th:onerror`, `th:onload`, `th:onmouseover`)
    for directive in ["th:onclick", "th:onerror", "th:onload", "th:onmouseover"] {
        if let Some(attr_val) = extract_html_attr_value(line, directive) {
            for root in extract_dollar_expr_roots(&attr_val) {
                unescaped_sinks.push(UnescapedTemplateSink {
                    template_path: path.to_path_buf(),
                    line: line_no,
                    directive: directive.to_string(),
                    attribute_root: Some(root),
                    snippet: line.trim().to_string(),
                });
            }
        }
    }

    // 4. Safe auto-escaped Thymeleaf directives: record referenced attribute roots.
    for directive in [
        "th:text",
        "data-th-text",
        "th:value",
        "th:object",
        "th:each",
        "th:title",
        "th:placeholder",
    ] {
        if let Some(attr_val) = extract_html_attr_value(line, directive) {
            for root in extract_dollar_expr_roots(&attr_val) {
                escaped_attributes.insert(root);
            }
        }
    }
    let mut inline_rest = line;
    while let Some(pos) = inline_rest.find("[[") {
        let after = &inline_rest[pos + 2..];
        if let Some(end) = after.find("]]") {
            for root in extract_dollar_expr_roots(&after[..end]) {
                escaped_attributes.insert(root);
            }
            inline_rest = &after[end + 2..];
        } else {
            break;
        }
    }
}

fn analyze_freemarker_line(
    path: &Path,
    line: &str,
    line_no: u32,
    auto_escaped: bool,
    unescaped_sinks: &mut Vec<UnescapedTemplateSink>,
    escaped_attributes: &mut HashSet<String>,
) {
    let mut rest = line;
    while let Some(pos) = rest.find("${") {
        let after = &rest[pos + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let expr = after[..end].trim();
        let root = extract_leading_ident(expr);
        let explicitly_unescaped = expr.contains("?no_esc");
        let explicitly_escaped = expr.contains("?html") || expr.contains("?esc");

        if explicitly_unescaped || (!auto_escaped && !explicitly_escaped) {
            unescaped_sinks.push(UnescapedTemplateSink {
                template_path: path.to_path_buf(),
                line: line_no,
                directive: if explicitly_unescaped {
                    "?no_esc".to_string()
                } else {
                    "${...} (unescaped .ftl)".to_string()
                },
                attribute_root: root,
                snippet: line.trim().to_string(),
            });
        } else if let Some(r) = root {
            escaped_attributes.insert(r);
        }

        rest = &after[end + 1..];
    }
}

/// Extract the quoted value of an HTML attribute like `th:utext="${bio}"` from `line`.
fn extract_html_attr_value(line: &str, attr_name: &str) -> Option<String> {
    let idx = line.find(attr_name)?;
    let after_name = line[idx + attr_name.len()..].trim_start();
    let after_eq = after_name.strip_prefix('=')?.trim_start();
    let quote = after_eq.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let inner = &after_eq[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

/// Extract root identifiers from all `${...}` interpolations in a template expression.
/// Example: `${owner.firstName + ' ' + owner.lastName}` -> `["owner"]`.
fn extract_dollar_expr_roots(text: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("${") {
        let after = &rest[pos + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let expr = after[..end].trim();
        if let Some(ident) = extract_leading_ident(expr) {
            if !roots.contains(&ident) {
                roots.push(ident);
            }
        }
        rest = &after[end + 1..];
    }
    roots
}

fn extract_leading_ident(expr: &str) -> Option<String> {
    let trimmed = expr.trim_start_matches(['(', ' ', '!']);
    let mut ident = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        let valid = if idx == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_'
        };
        if valid {
            ident.push(ch);
        } else {
            break;
        }
    }
    if ident.is_empty() {
        None
    } else {
        Some(ident)
    }
}

/// Extract Spring MVC logical view names returned by a Java method (or constructed via
/// `new ModelAndView("viewName")` / `mav.setViewName("viewName")`).
#[must_use]
pub fn extract_java_returned_views(node: &SyntaxNode) -> Vec<String> {
    let mut views = Vec::new();

    for desc in node.descendants() {
        match desc.kind() {
            SyntaxKind::RETURN_STMT => {
                for lit in desc.descendants() {
                    if lit.kind() == SyntaxKind::LITERAL_EXPR {
                        if let Some(s) = unquote_java_string(lit.text().to_string().trim()) {
                            push_unique_view(&mut views, s);
                        }
                    }
                }
            }
            SyntaxKind::NEW_EXPR => {
                let text = desc.text().to_string();
                if text.contains("ModelAndView") {
                    if let Some(arg_list) =
                        desc.children().find(|c| c.kind() == SyntaxKind::ARG_LIST)
                    {
                        if let Some(first_lit) = arg_list
                            .children()
                            .find(|c| c.kind() == SyntaxKind::LITERAL_EXPR)
                        {
                            if let Some(s) =
                                unquote_java_string(first_lit.text().to_string().trim())
                            {
                                push_unique_view(&mut views, s);
                            }
                        }
                    }
                }
            }
            SyntaxKind::METHOD_CALL_EXPR => {
                let text = desc.text().to_string();
                if text.contains("setViewName(") {
                    if let Some(arg_list) =
                        desc.children().find(|c| c.kind() == SyntaxKind::ARG_LIST)
                    {
                        if let Some(first_lit) = arg_list
                            .children()
                            .find(|c| c.kind() == SyntaxKind::LITERAL_EXPR)
                        {
                            if let Some(s) =
                                unquote_java_string(first_lit.text().to_string().trim())
                            {
                                push_unique_view(&mut views, s);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    views
}

/// Extract the model attribute name from a Spring MVC `Model.addAttribute` / `ModelAndView.addObject`
/// / `Map.put` call node.
///
/// - 2-arg form `model.addAttribute("bio", bio)` -> `Some("bio")`
/// - 1-arg form `mav.addObject(owner)` -> `Some("owner")` (best-effort variable name)
#[must_use]
pub fn extract_java_model_attribute_name(call_node: &SyntaxNode) -> Option<String> {
    let arg_list = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)?;
    let args: Vec<SyntaxNode> = arg_list
        .children()
        .filter(|c| crate::scanner::utilities::is_expr_kind(c.kind()))
        .collect();
    if args.len() >= 2 {
        let first_text = args[0].text().to_string();
        return unquote_java_string(first_text.trim());
    }
    if args.len() == 1 && args[0].kind() == SyntaxKind::NAME_EXPR {
        let ident = args[0].text().to_string().trim().to_string();
        if !ident.is_empty() {
            return Some(ident);
        }
    }
    None
}

fn push_unique_view(views: &mut Vec<String>, candidate: String) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed.contains(' ') {
        return;
    }
    if !views.iter().any(|v| v == trimmed) {
        views.push(trimmed.to_string());
    }
}

fn unquote_java_string(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thymeleaf_th_text_is_auto_escaped_and_th_utext_is_flagged() {
        let safe_html = r#"
            <html>
              <body>
                <h1 th:text="${owner.firstName}">Name</h1>
                <p>[[${owner.city}]]</p>
              </body>
            </html>
        "#;
        let summary = analyze_template(
            Path::new("templates/owners/ownerDetails.html"),
            safe_html,
            TemplateEngine::Thymeleaf,
        );
        assert!(summary.unescaped_sinks.is_empty());
        assert!(summary.escaped_attributes.contains("owner"));

        let unsafe_html = r#"
            <html>
              <body>
                <div th:utext="${bio}">bio</div>
                <p>[(${rawHtml})]</p>
              </body>
            </html>
        "#;
        let unsafe_summary = analyze_template(
            Path::new("templates/profile.html"),
            unsafe_html,
            TemplateEngine::Thymeleaf,
        );
        assert_eq!(unsafe_summary.unescaped_sinks.len(), 2);
        assert_eq!(
            unsafe_summary.unescaped_sinks[0].attribute_root.as_deref(),
            Some("bio")
        );
        assert_eq!(unsafe_summary.unescaped_sinks[0].directive, "th:utext");
        assert_eq!(
            unsafe_summary.unescaped_sinks[1].attribute_root.as_deref(),
            Some("rawHtml")
        );
        assert_eq!(unsafe_summary.unescaped_sinks[1].directive, "[(...)]");
    }

    #[test]
    fn freemarker_ftlh_auto_escapes_unless_no_esc() {
        let ftlh = r#"
            <p>${username}</p>
            <div>${bio?no_esc}</div>
        "#;
        let summary = analyze_template(
            Path::new("templates/user.ftlh"),
            ftlh,
            TemplateEngine::FreeMarkerAutoEscaped,
        );
        assert_eq!(summary.unescaped_sinks.len(), 1);
        assert_eq!(
            summary.unescaped_sinks[0].attribute_root.as_deref(),
            Some("bio")
        );
        assert!(summary.escaped_attributes.contains("username"));
    }

    #[test]
    fn workspace_template_evaluation_distinguishes_safe_and_unsafe_attributes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tpl_dir = dir.path().join("src/main/resources/templates/owners");
        std::fs::create_dir_all(&tpl_dir).expect("mkdir");
        std::fs::write(
            tpl_dir.join("ownerDetails.html"),
            "<span th:text=\"${owner.name}\"></span>\n<div th:utext=\"${rawBio}\"></div>\n",
        )
        .expect("write");

        let wt = WorkspaceTemplates::from_root(&dir.path().join("src/main/java"), false);
        assert_eq!(wt.len(), 1);

        let views = vec!["owners/ownerDetails".to_string()];
        assert_eq!(
            wt.evaluate_model_xss(Some("owner"), &views, &views),
            TemplateXssVerdict::AutoEscapedSafe
        );
        match wt.evaluate_model_xss(Some("rawBio"), &views, &views) {
            TemplateXssVerdict::UnescapedSink(sink) => {
                assert_eq!(sink.line, 2);
                assert_eq!(sink.directive, "th:utext");
            }
            other => panic!("expected UnescapedSink, got {other:?}"),
        }
    }

    #[test]
    fn non_jvm_html_project_does_not_index_templates() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("package.json"), r#"{"name":"web"}"#).expect("write");
        let tpl_dir = dir.path().join("templates");
        std::fs::create_dir_all(&tpl_dir).expect("mkdir");
        std::fs::write(tpl_dir.join("index.html"), "<h1>Hello</h1>").expect("write");
        std::fs::write(dir.path().join("index.html"), "<h1>Root</h1>").expect("write");

        let wt = WorkspaceTemplates::from_root(dir.path(), false);
        assert!(
            wt.is_empty(),
            "non-JVM HTML project must not index templates"
        );
    }

    #[test]
    fn polyglot_monorepo_indexes_jvm_templates_and_skips_frontend_html() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Frontend JS/HTML subtree
        let frontend_tpl = dir.path().join("frontend/templates");
        std::fs::create_dir_all(&frontend_tpl).expect("mkdir");
        std::fs::write(dir.path().join("frontend/package.json"), r#"{"name":"ui"}"#)
            .expect("write");
        std::fs::write(
            frontend_tpl.join("landing.html"),
            "<div th:utext=\"${x}\"></div>",
        )
        .expect("write");

        // Backend JVM Spring Boot subtree
        let backend_tpl = dir.path().join("backend/src/main/resources/templates");
        std::fs::create_dir_all(&backend_tpl).expect("mkdir");
        std::fs::write(dir.path().join("backend/pom.xml"), "<project/>").expect("write");
        std::fs::write(
            backend_tpl.join("home.html"),
            "<span th:text=\"${owner}\"></span>",
        )
        .expect("write");

        let wt = WorkspaceTemplates::from_root(dir.path(), false);
        assert_eq!(wt.len(), 1);
        assert!(wt.get_view("home").is_some());
        assert!(wt.get_view("landing").is_none());
    }

    #[test]
    fn incremental_template_upsert_and_remove_updates_verdict() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("pom.xml"), "<project/>").expect("write");
        let tpl_dir = dir.path().join("src/main/resources/templates/owners");
        std::fs::create_dir_all(&tpl_dir).expect("mkdir");
        let html_path = tpl_dir.join("detail.html");
        std::fs::write(&html_path, "<span th:text=\"${bio}\"></span>").expect("write");

        let mut wt = WorkspaceTemplates::from_root(dir.path(), false);
        let views = vec!["owners/detail".to_string()];
        assert_eq!(
            wt.evaluate_model_xss(Some("bio"), &views, &views),
            TemplateXssVerdict::AutoEscapedSafe
        );

        // User edits HTML template to unescaped `th:utext`
        std::fs::write(&html_path, "<div th:utext=\"${bio}\"></div>").expect("write");
        assert!(wt.upsert_file(&html_path));
        assert!(matches!(
            wt.evaluate_model_xss(Some("bio"), &views, &views),
            TemplateXssVerdict::UnescapedSink(_)
        ));

        // Unrelated non-JVM HTML outside template roots is ignored
        let stray = dir.path().join("frontend/index.html");
        std::fs::create_dir_all(stray.parent().unwrap()).expect("mkdir");
        std::fs::write(&stray, "<div th:utext=\"${bio}\"></div>").expect("write");
        assert!(!wt.upsert_file(&stray));

        // Removing the template reverts index
        assert!(wt.remove_file(&html_path));
        assert_eq!(
            wt.evaluate_model_xss(Some("bio"), &views, &views),
            TemplateXssVerdict::NoTemplatesIndexed
        );
    }
}
