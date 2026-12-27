// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Security scanner implementation

use crate::checks::{CheckContext, CheckRegistry};
use crate::config::ScanConfig;
use crate::finding::{Finding, Severity, VulnType};
use crate::logging_context::LoggingContext;
use crate::method_summaries::SummaryScope;
use crate::sinks::SinkRegistry;
use crate::sources::SourceRegistry;

use hyperion_parser::syntax::{AstNode, SourceFile};
use hyperion_parser::{Lexer, Parser, SyntaxNode as RawSyntaxNode};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tracing::{debug, info, instrument, warn};
use walkdir::WalkDir;

use super::utilities::{
    collect_dead_code_ranges, is_suppressed, lower_severity, ScanStats, SecurityScanner,
};
use super::visitor::SecurityVisitor;
impl SecurityScanner {
    #[must_use]
    pub fn new(config: ScanConfig) -> Self {
        let framework_registry = crate::frameworks::FrameworkRegistry::with_builtin();
        let (source_registry, sink_registry, sanitizer_registry) =
            framework_registry.into_registries();
        Self {
            config,
            source_registry,
            sink_registry,
            sanitizer_registry,
            method_summaries: crate::method_summaries::MethodSummaryRegistry::new(),
            logging_context: std::sync::RwLock::new(LoggingContext::unknown()),
            workspace_properties: std::sync::RwLock::new(std::collections::HashMap::new()),
            workspace_summaries: std::sync::RwLock::default(),
            workspace_templates: std::sync::RwLock::new(
                crate::template_context::WorkspaceTemplates::default(),
            ),
            security_policy: std::sync::RwLock::new(
                crate::security_config::SpringSecurityPolicy::default(),
            ),
            semantic_index: std::sync::RwLock::new(std::sync::Arc::new(
                crate::semantic_index::WorkspaceSemanticIndex::default(),
            )),
        }
    }

    /// Create a scanner with framework-specific patterns
    ///
    /// This constructor uses the provided framework registry to build
    /// source/sink/sanitizer registries from enabled frameworks.
    ///
    /// # Arguments
    /// * `config` - Scan configuration
    /// * `framework_registry` - Registry with enabled frameworks
    ///
    /// # Example
    ///
    /// ```ignore
    /// use hyperion_security::{SecurityScanner, ScanConfig};
    /// use hyperion_security::frameworks::FrameworkRegistry;
    ///
    /// let mut registry = FrameworkRegistry::with_builtin();
    /// registry.enable_frameworks(&["spring", "servlet"]);
    /// let (sources, sinks, sanitizers) = registry.into_registries();
    ///
    /// let scanner = SecurityScanner::with_frameworks(
    ///     ScanConfig::default(),
    ///     sources,
    ///     sinks,
    ///     sanitizers,
    /// );
    /// ```
    #[must_use]
    pub fn with_frameworks(
        config: ScanConfig,
        source_registry: SourceRegistry,
        sink_registry: SinkRegistry,
        sanitizer_registry: crate::sanitizers::SanitizerRegistry,
    ) -> Self {
        Self {
            config,
            source_registry,
            sink_registry,
            sanitizer_registry,
            method_summaries: crate::method_summaries::MethodSummaryRegistry::new(),
            logging_context: std::sync::RwLock::new(LoggingContext::unknown()),
            workspace_properties: std::sync::RwLock::new(std::collections::HashMap::new()),
            workspace_summaries: std::sync::RwLock::default(),
            workspace_templates: std::sync::RwLock::new(
                crate::template_context::WorkspaceTemplates::default(),
            ),
            security_policy: std::sync::RwLock::new(
                crate::security_config::SpringSecurityPolicy::default(),
            ),
            semantic_index: std::sync::RwLock::new(std::sync::Arc::new(
                crate::semantic_index::WorkspaceSemanticIndex::default(),
            )),
        }
    }

    /// Analyze compiled classpath `.jar` files in parallel and ingest their bytecode-derived
    /// method taint summaries and transitive library sinks into this scanner.
    pub fn load_classpath_jars(
        &mut self,
        jar_paths: &[PathBuf],
    ) -> crate::bytecode_taint::BytecodeAnalysisStats {
        let (summaries, mut stats) = crate::bytecode_taint::analyze_jars_parallel(jar_paths);
        let (methods_summarized, transitive_sinks_discovered) =
            crate::bytecode_taint::register_bytecode_summaries(
                &summaries,
                &mut self.method_summaries,
                &mut self.sink_registry,
            );
        stats.methods_summarized = methods_summarized;
        stats.transitive_sinks_discovered = transitive_sinks_discovered;
        stats
    }

    /// Analyze compiled `.class` byte buffers and ingest their bytecode-derived
    /// method taint summaries and transitive sinks into this scanner.
    pub fn load_class_bytes(
        &mut self,
        class_buffers: &[&[u8]],
    ) -> crate::bytecode_taint::BytecodeAnalysisStats {
        crate::bytecode_taint::ingest_class_buffers(
            class_buffers,
            &mut self.method_summaries,
            &mut self.sink_registry,
        )
    }

    /// Scan a directory for security issues
    #[instrument(skip(self), fields(dir = %dir.display()))]
    pub fn scan_directory(&self, dir: &Path) -> Vec<Finding> {
        let (findings, _stats) = self.scan_directory_with_stats(dir);
        findings
    }

    /// Scan a directory and return statistics. With `config.interprocedural`, the cross-file
    /// taint findings are added to the per-file ones, which still run.
    #[instrument(skip(self), fields(dir = %dir.display()))]
    pub fn scan_directory_with_stats(&self, dir: &Path) -> (Vec<Finding>, ScanStats) {
        let (mut findings, mut stats) = self.scan_directory_per_file_with_stats(dir);
        if self.config.interprocedural {
            let mut known: HashSet<_> = findings.iter().map(same_issue_key).collect();
            let cross_file: Vec<Finding> = self
                .scan_with_context(dir)
                .into_iter()
                .filter(|finding| known.insert(same_issue_key(finding)))
                .collect();
            Self::update_stats_with_findings(&mut stats, &cross_file);
            findings.extend(cross_file);
        }
        (findings, stats)
    }

    /// Hydrate workspace-wide security context (templates, properties, logging config,
    /// Spring Security policies, type/DI semantic index, and cross-file method summaries)
    /// without running a full directory scan.
    ///
    /// Designed for live LSP sessions so single-file `scan_source` / `scan_syntax_node`
    /// calls enjoy the same precision as full workspace scans.
    #[instrument(skip(self), fields(root = %root.display()))]
    pub fn hydrate_workspace(&self, root: &Path) -> super::utilities::WorkspaceHydrationStats {
        self.update_logging_context(root);
        self.update_workspace_properties(root);
        self.update_workspace_templates(root);

        let files = self.collect_workspace_scannable_files(root);
        self.update_spring_security_policy(&files);
        self.update_semantic_index(&files);
        self.update_workspace_summaries(&files);

        let templates = self.workspace_templates.read().map_or(0, |g| g.len());
        let properties = self.workspace_properties.read().map_or(0, |g| g.len());
        let summaries = self.workspace_summaries.read().map_or(0, |g| g.len());

        super::utilities::WorkspaceHydrationStats {
            jvm_files: files.len(),
            templates,
            properties,
            summaries,
        }
    }

    /// Incrementally refresh workspace security context after a single file is saved,
    /// created, modified, or deleted.
    ///
    /// Returns `true` if any workspace-wide security context changed (indicating open
    /// documents should have their security diagnostics refreshed). Non-JVM HTML files
    /// outside JVM template roots return `false` without doing work.
    pub fn refresh_workspace_file(&self, root: &Path, path: &Path) -> bool {
        // 1. Server-side templates (Thymeleaf `.html`/`.htm`, FreeMarker `.ftl`/`.ftlh`)
        if crate::template_context::is_template_extension(path) {
            if let Ok(mut guard) = self.workspace_templates.write() {
                return if path.exists() {
                    guard.upsert_file(path)
                } else {
                    guard.remove_file(path)
                };
            }
            return false;
        }

        // 2. Application properties (`.properties`)
        if path.extension().is_some_and(|ext| ext == "properties") {
            self.update_workspace_properties(root);
            return true;
        }

        // 3. Logging configs and build descriptors
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.starts_with("logback")
            || file_name.starts_with("log4j")
            || file_name == "pom.xml"
            || file_name.contains("build.gradle")
            || path.extension().is_some_and(|ext| ext == "gradle")
        {
            self.update_logging_context(root);
            return true;
        }

        // 4. Java / Kotlin sources: refresh cross-file summaries and Spring Security policy
        //    when relevant.
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext == "java" || ext == "kt")
        {
            if self.is_excluded(path) {
                return false;
            }
            let files = self.collect_workspace_scannable_files(root);
            self.update_spring_security_policy(&files);
            self.update_semantic_index(&files);
            self.update_workspace_summaries(&files);
            return true;
        }

        false
    }

    /// Collect scannable JVM source & build files under `dir`, skipping hidden/build/frontend subtrees.
    fn collect_workspace_scannable_files(&self, dir: &Path) -> Vec<PathBuf> {
        WalkDir::new(dir)
            .follow_links(self.config.follow_symlinks)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_dir() {
                    let name = entry.file_name().to_string_lossy();
                    if name.starts_with('.')
                        || matches!(
                            name.as_ref(),
                            "node_modules" | "target" | "build" | "dist" | "out" | "coverage"
                        )
                    {
                        return false;
                    }
                    // Skip standalone frontend packages in polyglot monorepos.
                    let p = entry.path();
                    if p.join("package.json").is_file()
                        && !crate::template_context::is_jvm_module_root(p)
                    {
                        return false;
                    }
                }
                true
            })
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .filter(|e| {
                let path = e.path();
                let is_java_or_kotlin = path
                    .extension()
                    .is_some_and(|ext| ext == "java" || ext == "kt");
                let is_build_file = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name == "pom.xml"
                            || name.contains("build.gradle")
                            || path.extension().is_some_and(|ext| ext == "gradle")
                    });
                is_java_or_kotlin || is_build_file
            })
            .filter(|e| {
                let path = e.path();
                if self.is_excluded(path) {
                    debug!("Skipping excluded path: {}", path.display());
                    false
                } else {
                    true
                }
            })
            .map(walkdir::DirEntry::into_path)
            .collect()
    }

    /// Scan a directory file by file, without cross-file taint propagation.
    fn scan_directory_per_file_with_stats(&self, dir: &Path) -> (Vec<Finding>, ScanStats) {
        self.update_logging_context(dir);
        self.update_workspace_properties(dir);
        self.update_workspace_templates(dir);
        let files = self.collect_workspace_scannable_files(dir);

        info!(file_count = files.len(), "Scanning directory");
        self.update_spring_security_policy(&files);
        self.update_semantic_index(&files);
        self.update_workspace_summaries(&files);
        self.scan_files_with_stats(&files)
    }

    fn update_workspace_templates(&self, root: &Path) {
        let templates = crate::template_context::WorkspaceTemplates::from_root(
            root,
            self.config.follow_symlinks,
        );
        if let Ok(mut guard) = self.workspace_templates.write() {
            *guard = templates;
        }
    }

    fn update_spring_security_policy(&self, files: &[PathBuf]) {
        let policy = crate::security_config::SpringSecurityPolicy::from_files(files);
        if let Ok(mut guard) = self.security_policy.write() {
            *guard = policy;
        }
    }

    fn update_semantic_index(&self, files: &[PathBuf]) {
        let index = std::sync::Arc::new(crate::semantic_index::WorkspaceSemanticIndex::from_files(
            self, files,
        ));
        if let Ok(mut guard) = self.semantic_index.write() {
            *guard = index;
        }
    }

    pub(crate) fn semantic_index(
        &self,
    ) -> std::sync::Arc<crate::semantic_index::WorkspaceSemanticIndex> {
        self.semantic_index.read().map_or_else(
            |_| std::sync::Arc::new(crate::semantic_index::WorkspaceSemanticIndex::default()),
            |guard| std::sync::Arc::clone(&guard),
        )
    }

    fn update_workspace_summaries(&self, files: &[PathBuf]) {
        let mut summaries =
            super::local_summaries::summarize_workspace_top_level_classes(self, files);
        if let Ok(sem) = self.semantic_index.read() {
            for (key, summary) in &sem.kotlin_summaries {
                summaries
                    .entry(key.clone())
                    .or_insert_with(|| summary.clone());
            }
        }
        if let Ok(mut guard) = self.workspace_summaries.write() {
            *guard = std::sync::Arc::new(summaries);
        }
    }

    /// The current workspace summaries, with nothing file-local added yet.
    pub(super) fn workspace_summary_scope(&self) -> SummaryScope {
        self.workspace_summaries.read().map_or_else(
            |_| SummaryScope::default(),
            |guard| SummaryScope::new(std::sync::Arc::clone(&guard)),
        )
    }

    fn update_logging_context(&self, root: &Path) {
        let context = LoggingContext::from_root(root);
        if let Ok(mut guard) = self.logging_context.write() {
            *guard = context;
        }
    }

    fn update_workspace_properties(&self, root: &Path) {
        let mut props = std::collections::HashMap::new();
        let mut search_roots = vec![root.to_path_buf()];

        // If scanning a subdirectory inside a Maven/Gradle source tree (e.g., src/main/java/...),
        // also check the sibling `resources` directory so `.properties` files are resolved.
        for ancestor in root.ancestors().take(8) {
            let resources = ancestor.join("resources");
            if resources.is_dir() && !search_roots.contains(&resources) {
                search_roots.push(resources);
                break;
            }
            let main_resources = ancestor.join("src").join("main").join("resources");
            if main_resources.is_dir() && !search_roots.contains(&main_resources) {
                search_roots.push(main_resources);
                break;
            }
        }

        for search_root in search_roots {
            for entry in WalkDir::new(&search_root)
                .max_depth(6)
                .follow_links(self.config.follow_symlinks)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
            {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "properties") {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(path) {
                    for line in content.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty()
                            || trimmed.starts_with('#')
                            || trimmed.starts_with('!')
                        {
                            continue;
                        }
                        if let Some((key, val)) =
                            trimmed.split_once('=').or_else(|| trimmed.split_once(':'))
                        {
                            let k = key.trim();
                            let v = val.trim();
                            if !k.is_empty() && !v.is_empty() {
                                props.entry(k.to_string()).or_insert_with(|| v.to_string());
                            }
                        }
                    }
                }
            }
        }

        if let Ok(mut guard) = self.workspace_properties.write() {
            *guard = props;
        }
    }

    /// Scan source code
    #[instrument(skip(self, source), fields(file = %path.display()))]
    pub fn scan_source(&self, source: &str, path: &Path) -> Vec<Finding> {
        self.scan_source_until(source, path, None)
    }

    /// Scan source text, stopping the checks once `deadline` passes. `scan_file_resilient`
    /// passes the file budget here. Its caller then discards the partial result.
    pub(super) fn scan_source_until(
        &self,
        source: &str,
        path: &Path,
        deadline: Option<Instant>,
    ) -> Vec<Finding> {
        // Check if this is a build file (Gradle or Maven)
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.contains("build.gradle") || file_name == "pom.xml" {
            return self.scan_build_file(source, path);
        }

        // Dispatch Kotlin source files to the native Kotlin CST SAST scanner.
        if path.extension().is_some_and(|ext| ext == "kt") {
            return crate::kotlin_scanner::scan_kotlin_source(self, source, path);
        }

        let tokens = Lexer::new(source).collect();
        let (green_node, errors) = Parser::parse(tokens);
        let root = RawSyntaxNode::new_root(green_node);

        if !errors.is_empty() {
            warn!(
                file = %path.display(),
                error_count = errors.len(),
                "Parse errors encountered"
            );
        }

        let Some(source_file) = SourceFile::cast(root.clone()) else {
            warn!(file = %path.display(), "Failed to cast to SourceFile");
            return vec![];
        };

        let mut findings = Vec::new();
        let mut visitor = SecurityVisitor::new(self, source, path.to_path_buf());

        // Visit all type declarations
        for type_decl in source_file.types() {
            visitor.visit_type_decl(type_decl.syntax());
        }

        findings.extend(visitor.findings);

        // Run pattern-based checks (Phase 3)
        let check_registry = CheckRegistry::new();
        let props_guard = self.workspace_properties.read().ok();
        let policy_guard = self.security_policy.read().ok();
        let check_context = CheckContext::new(path, source)
            .with_deadline(deadline)
            .with_properties(props_guard.as_deref())
            .with_security_policy(policy_guard.as_deref());
        findings.extend(check_registry.check_tree(&root, &check_context));

        let dead_code_ranges = collect_dead_code_ranges(&source_file, source);
        let deprecated_ranges = Self::collect_deprecated_ranges(&root, source);
        Self::adjust_findings_for_context(
            &mut findings,
            path,
            source,
            &dead_code_ranges,
            &deprecated_ranges,
        );
        self.finalize_findings(&mut findings, path, source);
        crate::anchor::anchor_findings(&root, path, source, &mut findings);

        if !findings.is_empty() {
            info!(
                file = %path.display(),
                finding_count = findings.len(),
                "Found security issues"
            );
        }

        findings
    }

    /// Scan using a pre-parsed syntax tree, avoiding redundant lexing/parsing.
    ///
    /// The diagnostic engine already parses every file via Salsa. This method
    /// accepts that parse result directly instead of re-parsing from source.
    #[instrument(skip(self, root, source), fields(file = %path.display()))]
    pub fn scan_syntax_node(
        &self,
        root: &RawSyntaxNode,
        source: &str,
        path: &Path,
    ) -> Vec<Finding> {
        // Check if this is a build file (Gradle or Maven)
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.contains("build.gradle") || file_name == "pom.xml" {
            return self.scan_build_file(source, path);
        }

        let Some(source_file) = SourceFile::cast(root.clone()) else {
            warn!(file = %path.display(), "Failed to cast to SourceFile");
            return vec![];
        };

        let mut findings = Vec::new();
        let mut visitor = SecurityVisitor::new(self, source, path.to_path_buf());

        for type_decl in source_file.types() {
            visitor.visit_type_decl(type_decl.syntax());
        }

        findings.extend(visitor.findings);

        let check_registry = CheckRegistry::new();
        // The LSP path has no timeout accounting, so its checks always run to completion
        let props_guard = self.workspace_properties.read().ok();
        let policy_guard = self.security_policy.read().ok();
        let check_context = CheckContext::new(path, source)
            .with_properties(props_guard.as_deref())
            .with_security_policy(policy_guard.as_deref());
        findings.extend(check_registry.check_tree(root, &check_context));

        let dead_code_ranges = collect_dead_code_ranges(&source_file, source);
        let deprecated_ranges = Self::collect_deprecated_ranges(root, source);
        Self::adjust_findings_for_context(
            &mut findings,
            path,
            source,
            &dead_code_ranges,
            &deprecated_ranges,
        );
        self.finalize_findings(&mut findings, path, source);
        crate::anchor::anchor_findings(root, path, source, &mut findings);

        if !findings.is_empty() {
            info!(
                file = %path.display(),
                finding_count = findings.len(),
                "Found security issues"
            );
        }

        findings
    }

    /// Apply final user-facing filtering and collapse repeated reports of the same sink.
    ///
    /// Finding IDs are intentionally not used here because they only encode the file and
    /// source line; distinct rules or sinks can legitimately share both.
    pub(crate) fn finalize_findings(&self, findings: &mut Vec<Finding>, path: &Path, source: &str) {
        findings.retain(|finding| {
            finding.source_location.file != path || !is_suppressed(finding, source)
        });
        findings.retain(|finding| {
            self.config.should_scan(finding.vuln_type)
                && self.config.meets_severity(finding.severity)
        });

        let mut seen = HashSet::new();
        findings.retain(|finding| {
            let effective_location = finding
                .sink_location
                .as_ref()
                .unwrap_or(&finding.source_location);
            seen.insert((
                finding.vuln_type,
                finding.rule_id.clone(),
                finding.sink_kind.clone(),
                effective_location.clone(),
            ))
        });
    }

    /// Collect 1-based line ranges of declarations explicitly marked `@Deprecated`.
    fn collect_deprecated_ranges(root: &RawSyntaxNode, source: &str) -> Vec<(u32, u32)> {
        use hyperion_parser::modifiers::declaration_modifiers;
        use hyperion_parser::SyntaxKind;

        let lines = crate::anchor::LineTable::new(source);
        let mut ranges = Vec::new();

        for node in root.descendants() {
            if !matches!(
                node.kind(),
                SyntaxKind::CLASS_DECL
                    | SyntaxKind::INTERFACE_DECL
                    | SyntaxKind::ENUM_DECL
                    | SyntaxKind::RECORD_DECL
                    | SyntaxKind::ANNOTATION_DECL
                    | SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
            ) {
                continue;
            }

            if declaration_modifiers(&node).has_annotation("Deprecated") {
                let range = node.text_range();
                let (start_line, _) = lines.line_col(range.start());
                let (end_line, _) = lines.line_col(range.end());
                ranges.push((start_line, end_line));
            }
        }

        ranges
    }

    fn adjust_findings_for_context(
        findings: &mut [Finding],
        path: &Path,
        source: &str,
        dead_code_ranges: &[(u32, u32)],
        deprecated_ranges: &[(u32, u32)],
    ) {
        let path_str = path.to_string_lossy().to_lowercase();
        let source_lower = source.to_lowercase();

        let is_test_path = path_str.contains("/test/")
            || path_str.contains("/tests/")
            || path_str.contains("src/test/")
            || path_str.contains("src/tests/");

        let is_internal_path = path_str.contains("/internal/")
            || source_lower.contains("package ") && source_lower.contains(".internal");

        for finding in findings {
            let same_file = finding.source_location.file == path;
            let line = finding.source_location.line;
            let in_deprecated = same_file
                && deprecated_ranges
                    .iter()
                    .any(|(start, end)| line >= *start && line <= *end);

            if is_test_path || in_deprecated {
                finding.severity = Severity::Info;
                continue;
            }

            if is_internal_path {
                finding.severity = lower_severity(finding.severity);
            }

            if same_file
                && !dead_code_ranges.is_empty()
                && dead_code_ranges
                    .iter()
                    .any(|(start, end)| line >= *start && line <= *end)
            {
                finding.severity = Severity::Info;
            }
        }
    }
}

/// What makes two findings the same issue, whichever pass reported it: the kind of
/// vulnerability and the exact place in the source. The per-file and the cross-file pass
/// word the message and set the rule id differently for the same issue.
fn same_issue_key(finding: &Finding) -> (VulnType, PathBuf, u32, u32) {
    let location = &finding.source_location;
    (
        finding.vuln_type,
        location.file.clone(),
        location.line,
        location.column,
    )
}
