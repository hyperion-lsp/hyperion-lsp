// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

// Security tests intentionally materialize finding sets for readable assertions,
// and some verify deterministic confidence constants exactly. Production code
// remains subject to the workspace's strict lint policy.
#![cfg_attr(test, allow(clippy::float_cmp, clippy::needless_collect))]

//! Hyperion Security Scanner
//!
//! Type-aware taint analysis for JVM languages.
//! Uses hyperion-parser's AST to find security vulnerabilities.

pub mod analysis_context;
pub mod anchor;
pub mod annotation_utils;
pub mod autofix;
pub mod bytecode_taint;
pub mod cache;
mod call_target;
pub mod callgraph;
pub mod checks;
pub mod classpath_discovery;
pub mod config;
pub mod constant_eval;
pub mod context;
pub mod finding;
pub mod fixpoint;
pub mod frameworks;
pub mod highlighter;
pub mod interprocedural;
pub mod kotlin_scanner;
pub mod logging_context;
pub mod lsp_integration;
pub mod method_summaries;
pub mod osv;
pub mod reachability;
pub mod report;
pub mod response_context;
pub mod sanitizers;
pub mod scanner;
pub mod security_config;
pub mod semantic_index;
pub mod sinks;
pub mod sources;
pub mod summary_generator;
pub mod symbolic_taint;
pub mod symbolic_tracker;
pub mod taint;
pub mod template_context;
pub mod type_resolver;

pub use analysis_context::AnalysisContext;
pub use annotation_utils::{
    get_annotation_attribute, has_annotation, has_produces_media_type, is_rest_controller,
};
pub use autofix::{
    apply_fixes, plan_fix_for_finding_in_memory, plan_fixes, ApplySummary, PlannedFix,
    RemediationPlan,
};
pub use bytecode_taint::BytecodeAnalysisStats;
pub use cache::ScanCache;
pub use callgraph::{CallGraph as AstCallGraph, MethodId, MethodInfo};
pub use classpath_discovery::{
    discover_workspace_classpath, ClasspathDiscoveryOptions, ResolvedDependency, WorkspaceClasspath,
};
pub use config::ScanConfig;
pub use constant_eval::{
    extract_constant_fields, ConstantEvaluator, ConstantValue, ReturnValueKind,
};
pub use context::{get_containing_class_name, get_containing_method_name, is_demo_or_test_context};
pub use finding::{
    diff_findings, group_findings, Finding, FindingGroup, FindingPattern, FlowStep, Severity,
    VulnType,
};
pub use fixpoint::{FixpointAnalysis, FixpointResult, SinkInfo};
pub use frameworks::{Framework, FrameworkRegistry};
pub use highlighter::CodeHighlighter;
pub use interprocedural::{CallGraph, MethodSummary, SummaryDatabase};
pub use logging_context::{LoggingContext, LoggingContextSource, LoggingSafety};
pub use lsp_integration::{
    finding_to_code_actions, finding_to_code_actions_with_source_provider, finding_to_diagnostic,
    finding_to_hover,
};
pub use method_summaries::{MethodSummaryRegistry, TaintBehavior};
pub use osv::{default_osv_cache_dir, AdvisoryDatabase, AdvisoryEntry, OsvAdvisory};
pub use reachability::{
    analyze_workspace_cve_reachability, analyze_workspace_cve_reachability_with_options,
    CveReachabilityEntry, ReachabilityEvidence, ReachabilityOptions, ReachabilityReport,
    ReachabilityStatus,
};
pub use report::{build_sarif_value, render_json, render_sarif, render_text};
pub use response_context::{ResponseContext, ResponseContextAnalyzer};
pub use sanitizers::{SanitizerPattern, SanitizerRegistry};
pub use scanner::{ScanStats, SecurityScanner, WorkspaceHydrationStats};
pub use security_config::{RouteAuthAction, SecurityRouteRule, SpringSecurityPolicy};
pub use semantic_index::{ParamSinkSummary, ReturnTypeInfo, WorkspaceSemanticIndex};
pub use sinks::{SinkPattern, SinkRegistry};
pub use sources::{SourceKind, SourcePattern, SourceRegistry};
pub use summary_generator::{CallEdgeSummary, SummaryGenerator};
pub use symbolic_taint::{SymbolicTaint, TaintOrigins};
pub use symbolic_tracker::SymbolicTracker;
pub use taint::{TaintState, VulnTypes};
pub use template_context::{
    discover_jvm_module_roots, is_jvm_build_root, is_jvm_module_root, is_template_extension,
    TemplateEngine, TemplateFileSummary, TemplateXssVerdict, UnescapedTemplateSink,
    WorkspaceTemplates,
};
pub use type_resolver::TypeAwareAnalyzer;
