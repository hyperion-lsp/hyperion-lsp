// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! MCP tool definitions and execution handlers backed by Hyperion's live
//! semantic engine, refactoring engine, launch resolver, formatter, and SAST
//! security scanner.
//!
//! All line and column parameters and outputs are **1-based** to match editor
//! display and avoid off-by-one errors for LLM agents.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use hyperion_fmt::{format_source, FormatConfig};
use hyperion_security::{FrameworkRegistry, ScanConfig, SecurityScanner, Severity};
use hyperion_workspace::Language;
use serde_json::{json, Value};
use tower_lsp::lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    Diagnostic, DiagnosticSeverity, DocumentChangeOperation, DocumentChanges, DocumentSymbol,
    DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams, GotoDefinitionResponse,
    HoverContents, HoverParams, Location, MarkedString, NumberOrString, OneOf, PartialResultParams,
    Position, ReferenceContext, ReferenceParams, RenameParams, ResourceOp, SymbolInformation,
    SymbolKind, TextDocumentIdentifier, TextDocumentPositionParams, Url, WorkDoneProgressParams,
    WorkspaceEdit, WorkspaceSymbolParams,
};
use tower_lsp::LanguageServer;

use crate::diagnostic_engine::collect_diagnostics_for_file;
use crate::launch::{resolve_launch, LaunchRequest, LaunchTarget};
use crate::mcp::protocol::ToolDefinition;
use crate::mcp::session::McpSession;
use crate::search_cli::{Outcome, SearchSession};

const DEFAULT_LIMIT: usize = 100;

/// Return the full catalog of Hyperion MCP tools exposed via `tools/list`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "hyperion_workspace_status",
            description: "Inspect Hyperion workspace root, indexing readiness (sources, JDK/Gradle/Maven libraries, refactoring readiness), index statistics, detected build system, and detected JVM frameworks.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "wait_ready": {
                        "type": "boolean",
                        "description": "If true, wait for initial workspace indexing and startup library loading to settle before returning. Default: false."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_diagnostics",
            description: "Run instant javac-style type checking, parse error detection, nullability analysis, code inspections, and optional security checks on one or more Java/Kotlin files without running Gradle or Maven.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Path to a single Java/Kotlin file (workspace-relative or absolute)."
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of Java/Kotlin file paths (workspace-relative or absolute). Use either `file` or `files`."
                    },
                    "include_security": {
                        "type": "boolean",
                        "description": "Include security diagnostics in results. Default: true."
                    },
                    "min_severity": {
                        "type": "string",
                        "enum": ["error", "warning", "info", "hint"],
                        "description": "Filter diagnostics to at least this severity. Default: all."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_symbols",
            description: "Search workspace symbols across Java and Kotlin by query, or list the structured symbol outline (classes, methods, fields) of a single file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Workspace symbol search query (fuzzy/substring match across classes, methods, fields)."
                    },
                    "file": {
                        "type": "string",
                        "description": "Path to a file to retrieve its hierarchical document symbol outline."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum number of workspace symbols to return. Default: 50."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_definition",
            description: "Go to the semantic definition of a symbol across workspace Java/Kotlin code, JDK sources, and dependency JARs. Supports either file+line+column OR a symbol query such as `UserService.findById` or `com.example.UserService`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute) for position-based lookup."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number in `file`."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number (UTF-16 / character offset) in `file`."
                    },
                    "query": {
                        "type": "string",
                        "description": "Symbol name, `Type.member`, or fully qualified name (alternative to file+line+column)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_references",
            description: "Find exact compiler-accurate references to a symbol across Java and Kotlin files. Supports either file+line+column OR a symbol query (`Type.member`, FQN, or simple name). Prefer this over text grep.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute) for position-based lookup."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number in `file`."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number in `file`."
                    },
                    "include_declaration": {
                        "type": "boolean",
                        "description": "Include the symbol's own declaration in position-based reference results. Default: true."
                    },
                    "query": {
                        "type": "string",
                        "description": "Symbol name, `Type.member`, or fully qualified name (alternative to file+line+column)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "description": "Maximum number of references to return. Default: 100."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_hover",
            description: "Inspect resolved type signature, modifiers, Javadoc/KDoc, and security details for the symbol at a specific file, line, and column.",
            input_schema: json!({
                "type": "object",
                "required": ["file", "line", "column"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_implementations",
            description: "Find all implementing classes and subclasses of an interface or class across the workspace. Supports either file+line+column OR a type query.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number."
                    },
                    "query": {
                        "type": "string",
                        "description": "Type simple name or fully qualified name (alternative to file+line+column)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum number of implementations to return. Default: 100."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_call_hierarchy",
            description: "Trace incoming callers and/or outgoing callees for the method or constructor at a file, line, and column (Java and Kotlin).",
            input_schema: json!({
                "type": "object",
                "required": ["file", "line", "column"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number."
                    },
                    "direction": {
                        "type": "string",
                        "enum": ["incoming", "outgoing", "both"],
                        "description": "Which call graph direction to return. Default: `both`."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_rename",
            description: "Compiler-safe cross-file symbol rename (including class file renames and package moves) across Java and Kotlin. Defaults to dry-run preview (`apply: false`); pass `apply: true` to write edits and file renames to disk.",
            input_schema: json!({
                "type": "object",
                "required": ["file", "line", "column", "new_name"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path containing the symbol to rename."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number of the symbol."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number of the symbol."
                    },
                    "new_name": {
                        "type": "string",
                        "description": "New identifier (or package name when renaming a package)."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, apply text edits and file renames directly to disk. Default: false (preview only)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_security_scan",
            description: "Run Hyperion SAST security scanning (taint analysis + framework checks + build dependency checks) on a file or directory, returning CWE IDs, severity, taint flow steps, and remediation guidance.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File or directory to scan (workspace-relative or absolute). Defaults to the workspace root."
                    },
                    "min_severity": {
                        "type": "string",
                        "enum": ["info", "low", "medium", "high", "critical"],
                        "description": "Minimum finding severity to include. Default: `low`."
                    },
                    "interprocedural": {
                        "type": "boolean",
                        "description": "Enable cross-file interprocedural taint analysis when scanning a directory. Default: true."
                    },
                    "exclude_tests": {
                        "type": "boolean",
                        "description": "Exclude test files/directories when scanning a directory. Default: false."
                    },
                    "jars": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional compiled dependency JAR paths (workspace-relative or absolute) to analyze for bytecode-derived taint summaries and transitive sinks. Resolved project classpath JARs are included automatically."
                    },
                    "auto_classpath": {
                        "type": "boolean",
                        "description": "Automatically discover offline Maven/Gradle classpath JARs and transitive dependencies for bytecode sinks and reachable-CVE analysis. Default: true."
                    },
                    "advisory_db": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional OSV JSON advisory file(s) or directories to load alongside Hyperion's built-in JVM CVE catalog."
                    },
                    "reachability": {
                        "type": "boolean",
                        "description": "Correlate Maven/Gradle dependency CVEs against first-party Java/Kotlin call graphs and JAR bytecode bridges. Default: true for directories, false for single files."
                    },
                    "include_fixes": {
                        "type": "boolean",
                        "description": "Compute compiler-safe deterministic auto-remediation patches for supported findings (read-only preview). Default: false."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum number of findings to return. Default: 100."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_resolve_launch",
            description: "Resolve the exact run, debug, or test launch configuration (main class, classpath, Gradle/Maven test command, module root) for a Java or Kotlin file and optional cursor position.",
            input_schema: json!({
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path containing a main method or test."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based line number to target a specific test method or main entry point."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based column number (defaults to 1 when `line` is supplied)."
                    },
                    "target": {
                        "type": "string",
                        "enum": ["auto", "main", "test"],
                        "description": "Launch target preference. Default: `auto`."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_format",
            description: "Format or check formatting of Java source files using Hyperion's built-in formatter (palantir-java-format style). Defaults to check-only (`apply: false`); pass `apply: true` to write changes to disk.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Single Java file path to format or check."
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of Java file paths to format or check."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, write formatted output to disk. Default: false (check only)."
                    }
                },
                "additionalProperties": false
            }),
        },
    ]
}

/// Dispatch an MCP `tools/call` invocation to the matching Hyperion tool.
pub async fn dispatch_tool(session: &mut McpSession, name: &str, args: &Value) -> Result<Value> {
    session.ensure_started(None).await?;

    match name {
        "hyperion_workspace_status" => tool_workspace_status(session, args).await,
        "hyperion_diagnostics" => tool_diagnostics(session, args).await,
        "hyperion_symbols" => tool_symbols(session, args).await,
        "hyperion_definition" => tool_definition(session, args).await,
        "hyperion_references" => tool_references(session, args).await,
        "hyperion_hover" => tool_hover(session, args).await,
        "hyperion_implementations" => tool_implementations(session, args).await,
        "hyperion_call_hierarchy" => tool_call_hierarchy(session, args).await,
        "hyperion_rename" => tool_rename(session, args).await,
        "hyperion_security_scan" => tool_security_scan(session, args).await,
        "hyperion_resolve_launch" => tool_resolve_launch(session, args).await,
        "hyperion_format" => tool_format(session, args).await,
        other => bail!("unknown tool: {other}"),
    }
}

// ---------------------------------------------------------------------------
// Tool 1: hyperion_workspace_status
// ---------------------------------------------------------------------------

async fn tool_workspace_status(session: &McpSession, args: &Value) -> Result<Value> {
    let wait_ready = arg_bool(args, "wait_ready").unwrap_or(false);
    if wait_ready {
        let _ = session.wait_ready(true).await?;
    }

    let root = session.workspace_root()?.to_path_buf();
    let backend = session.backend()?;
    let workspace_ready = backend.is_workspace_ready();
    let libraries_settled = backend.are_startup_libraries_settled();
    let refactoring_ready = backend.is_destructive_refactoring_ready();
    let index_diagnostic = backend.workspace_index().get_index_diagnostic();

    let build_system = detect_build_system(&root);
    let root_for_fw = root.clone();
    let frameworks: Vec<String> = tokio::task::spawn_blocking(move || {
        let mut registry = FrameworkRegistry::with_builtin();
        registry
            .detect_frameworks(&root_for_fw)
            .into_iter()
            .filter(|res| res.confidence.exceeds_threshold())
            .map(|res| res.framework_id)
            .collect()
    })
    .await
    .unwrap_or_default();

    Ok(json!({
        "workspace_root": root.display().to_string(),
        "workspace_ready": workspace_ready,
        "libraries_settled": libraries_settled,
        "refactoring_ready": refactoring_ready,
        "build_system": build_system,
        "detected_frameworks": frameworks,
        "index_diagnostic": index_diagnostic
    }))
}

fn detect_build_system(root: &Path) -> &'static str {
    if root.join("settings.gradle").exists()
        || root.join("settings.gradle.kts").exists()
        || root.join("build.gradle").exists()
        || root.join("build.gradle.kts").exists()
    {
        "gradle"
    } else if root.join("pom.xml").exists() {
        "maven"
    } else {
        "plain"
    }
}

// ---------------------------------------------------------------------------
// Tool 2: hyperion_diagnostics
// ---------------------------------------------------------------------------

async fn tool_diagnostics(session: &mut McpSession, args: &Value) -> Result<Value> {
    let paths = collect_file_args(session, args)?;
    if paths.is_empty() {
        bail!("provide `file` or non-empty `files`");
    }

    let include_security = arg_bool(args, "include_security").unwrap_or(true);
    let min_severity = arg_str(args, "min_severity")
        .map(parse_lsp_severity)
        .transpose()?;

    // Wait for workspace sources + startup libraries (JDK/Gradle/Maven) so
    // standard library and dependency types resolve accurately.
    let workspace_ready = session.wait_ready(true).await?;

    let mut per_file = Vec::with_capacity(paths.len());
    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    let mut info_count = 0usize;
    let mut hint_count = 0usize;

    for path in paths {
        let synced = session.ensure_document_synced(&path).await?;
        let backend = session.backend()?;
        let mut options = backend.diagnostic_options();
        options.run_security = include_security;

        let language_id = match synced.language {
            Language::Java => "java",
            Language::Kotlin => "kotlin",
            Language::Groovy => "groovy",
            Language::Scala => "scala",
        };

        let raw_diags = collect_diagnostics_for_file(
            synced.file_id,
            language_id,
            &synced.text,
            backend.semantic_host(),
            include_security.then(|| backend.security_provider()),
            workspace_ready,
            options,
        )
        .await;

        let mut items = Vec::new();
        for diag in raw_diags {
            let sev = diag.severity.unwrap_or(DiagnosticSeverity::ERROR);
            if let Some(min_sev) = min_severity {
                if !severity_meets_min(sev, min_sev) {
                    continue;
                }
            }
            match sev {
                DiagnosticSeverity::ERROR => error_count += 1,
                DiagnosticSeverity::WARNING => warning_count += 1,
                DiagnosticSeverity::INFORMATION => info_count += 1,
                DiagnosticSeverity::HINT => hint_count += 1,
                _ => info_count += 1,
            }
            items.push(format_diagnostic(&diag));
        }

        per_file.push(json!({
            "file": session.relativize(&synced.path),
            "count": items.len(),
            "diagnostics": items
        }));
    }

    Ok(json!({
        "workspace_ready": workspace_ready,
        "summary": {
            "errors": error_count,
            "warnings": warning_count,
            "info": info_count,
            "hints": hint_count,
            "total": error_count + warning_count + info_count + hint_count
        },
        "files": per_file
    }))
}

fn parse_lsp_severity(raw: &str) -> Result<DiagnosticSeverity> {
    match raw.to_ascii_lowercase().as_str() {
        "error" => Ok(DiagnosticSeverity::ERROR),
        "warning" => Ok(DiagnosticSeverity::WARNING),
        "info" | "information" => Ok(DiagnosticSeverity::INFORMATION),
        "hint" => Ok(DiagnosticSeverity::HINT),
        other => bail!("invalid min_severity '{other}' (expected error, warning, info, or hint)"),
    }
}

const fn severity_meets_min(actual: DiagnosticSeverity, min: DiagnosticSeverity) -> bool {
    // LSP severities: Error=1 (most severe), Warning=2, Information=3, Hint=4
    severity_rank(actual) <= severity_rank(min)
}

const fn severity_rank(sev: DiagnosticSeverity) -> u8 {
    match sev {
        DiagnosticSeverity::ERROR => 1,
        DiagnosticSeverity::WARNING => 2,
        DiagnosticSeverity::INFORMATION => 3,
        DiagnosticSeverity::HINT => 4,
        _ => 3,
    }
}

fn severity_label(sev: Option<DiagnosticSeverity>) -> &'static str {
    match sev.unwrap_or(DiagnosticSeverity::ERROR) {
        DiagnosticSeverity::ERROR => "error",
        DiagnosticSeverity::WARNING => "warning",
        DiagnosticSeverity::INFORMATION => "info",
        DiagnosticSeverity::HINT => "hint",
        _ => "info",
    }
}

fn format_diagnostic(diag: &Diagnostic) -> Value {
    let code = diag.code.as_ref().map(|c| match c {
        NumberOrString::Number(n) => n.to_string(),
        NumberOrString::String(s) => s.clone(),
    });
    json!({
        "severity": severity_label(diag.severity),
        "line": diag.range.start.line + 1,
        "column": diag.range.start.character + 1,
        "end_line": diag.range.end.line + 1,
        "end_column": diag.range.end.character + 1,
        "source": diag.source,
        "code": code,
        "message": diag.message
    })
}

// ---------------------------------------------------------------------------
// Tool 3: hyperion_symbols
// ---------------------------------------------------------------------------

async fn tool_symbols(session: &mut McpSession, args: &Value) -> Result<Value> {
    if let Some(file_arg) = arg_str(args, "file") {
        let path = session.resolve_path(file_arg)?;
        let synced = session.ensure_document_synced(&path).await?;
        let response = session
            .backend()?
            .document_symbol(DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .map_err(|err| anyhow!("document_symbol failed: {err}"))?;

        let symbols = match response {
            Some(DocumentSymbolResponse::Nested(nested)) => nested
                .iter()
                .map(format_document_symbol)
                .collect::<Vec<_>>(),
            Some(DocumentSymbolResponse::Flat(flat)) => flat
                .iter()
                .map(|sym| format_symbol_information(session, sym))
                .collect::<Vec<_>>(),
            None => Vec::new(),
        };

        return Ok(json!({
            "mode": "document",
            "file": session.relativize(&synced.path),
            "symbols": symbols
        }));
    }

    let query = arg_str(args, "query").unwrap_or("");
    let limit = arg_usize(args, "limit").unwrap_or(50).clamp(1, 500);
    let _ = session.wait_ready(false).await?;
    session.refresh_tracked_documents().await?;

    let response = session
        .backend()?
        .symbol(WorkspaceSymbolParams {
            query: query.to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .map_err(|err| anyhow!("workspace symbol search failed: {err}"))?
        .unwrap_or_default();

    let total = response.len();
    let symbols: Vec<Value> = response
        .iter()
        .take(limit)
        .map(|sym| format_symbol_information(session, sym))
        .collect();

    Ok(json!({
        "mode": "workspace",
        "query": query,
        "total": total,
        "truncated": total > limit,
        "symbols": symbols
    }))
}

fn format_document_symbol(sym: &DocumentSymbol) -> Value {
    let children: Vec<Value> = sym
        .children
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(format_document_symbol)
        .collect();
    let mut obj = json!({
        "name": sym.name,
        "kind": symbol_kind_label(sym.kind),
        "line": sym.selection_range.start.line + 1,
        "column": sym.selection_range.start.character + 1,
        "end_line": sym.range.end.line + 1
    });
    if let Some(detail) = &sym.detail {
        if !detail.is_empty() {
            obj["detail"] = json!(detail);
        }
    }
    if !children.is_empty() {
        obj["children"] = json!(children);
    }
    obj
}

fn format_symbol_information(session: &McpSession, sym: &SymbolInformation) -> Value {
    let file = sym.location.uri.to_file_path().map_or_else(
        |()| sym.location.uri.to_string(),
        |p| session.relativize(&p),
    );
    let mut obj = json!({
        "name": sym.name,
        "kind": symbol_kind_label(sym.kind),
        "file": file,
        "line": sym.location.range.start.line + 1,
        "column": sym.location.range.start.character + 1
    });
    if let Some(container) = &sym.container_name {
        if !container.is_empty() {
            obj["container"] = json!(container);
        }
    }
    obj
}

// ---------------------------------------------------------------------------
// Tool 4: hyperion_definition
// ---------------------------------------------------------------------------

async fn tool_definition(session: &mut McpSession, args: &Value) -> Result<Value> {
    if let Some(query) = arg_str(args, "query") {
        let _ = session.wait_ready(false).await?;
        session.refresh_tracked_documents().await?;
        let root = session.workspace_root()?.to_path_buf();
        let index = session.backend()?.workspace_index();
        let search = SearchSession::from_existing(root, index);
        return Ok(outcome_to_json(
            "definition",
            query,
            search.def(query),
            DEFAULT_LIMIT,
        ));
    }

    let (path, position) = require_file_position(session, args)?;
    let _ = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let response = session
        .backend()?
        .goto_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .map_err(|err| anyhow!("goto_definition failed: {err}"))?;

    let locations = flatten_goto_response(response);
    let formatted: Vec<Value> = locations
        .iter()
        .map(|loc| format_location(session, loc))
        .collect();

    Ok(json!({
        "count": formatted.len(),
        "definitions": formatted
    }))
}

// ---------------------------------------------------------------------------
// Tool 5: hyperion_references
// ---------------------------------------------------------------------------

async fn tool_references(session: &mut McpSession, args: &Value) -> Result<Value> {
    let limit = arg_usize(args, "limit")
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, 1000);

    if let Some(query) = arg_str(args, "query") {
        let _ = session.wait_ready(false).await?;
        session.refresh_tracked_documents().await?;
        let root = session.workspace_root()?.to_path_buf();
        let index = session.backend()?.workspace_index();
        let search = SearchSession::from_existing(root, index);
        return Ok(outcome_to_json(
            "references",
            query,
            search.refs(query),
            limit,
        ));
    }

    let (path, position) = require_file_position(session, args)?;
    let include_declaration = arg_bool(args, "include_declaration").unwrap_or(true);
    let _ = session.wait_ready(false).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let locations = session
        .backend()?
        .references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            context: ReferenceContext {
                include_declaration,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .map_err(|err| anyhow!("references failed: {err}"))?
        .unwrap_or_default();

    let total = locations.len();
    let formatted: Vec<Value> = locations
        .iter()
        .take(limit)
        .map(|loc| format_location(session, loc))
        .collect();

    Ok(json!({
        "total": total,
        "truncated": total > limit,
        "references": formatted
    }))
}

// ---------------------------------------------------------------------------
// Tool 6: hyperion_hover
// ---------------------------------------------------------------------------

async fn tool_hover(session: &mut McpSession, args: &Value) -> Result<Value> {
    let (path, position) = require_file_position(session, args)?;
    let _ = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let hover = session
        .backend()?
        .hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .map_err(|err| anyhow!("hover failed: {err}"))?;

    let Some(hover) = hover else {
        return Ok(json!({
            "found": false,
            "contents": null
        }));
    };

    let contents = extract_hover_text(&hover.contents);
    let range = hover.range.map(|r| {
        json!({
            "start_line": r.start.line + 1,
            "start_column": r.start.character + 1,
            "end_line": r.end.line + 1,
            "end_column": r.end.character + 1
        })
    });

    Ok(json!({
        "found": true,
        "contents": contents,
        "range": range
    }))
}

fn extract_hover_text(contents: &HoverContents) -> String {
    match contents {
        HoverContents::Scalar(ms) => marked_string_text(ms),
        HoverContents::Array(items) => items
            .iter()
            .map(marked_string_text)
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(markup) => markup.value.clone(),
    }
}

fn marked_string_text(ms: &MarkedString) -> String {
    match ms {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString(ls) => format!("```{}\n{}\n```", ls.language, ls.value),
    }
}

// ---------------------------------------------------------------------------
// Tool 7: hyperion_implementations
// ---------------------------------------------------------------------------

async fn tool_implementations(session: &mut McpSession, args: &Value) -> Result<Value> {
    let limit = arg_usize(args, "limit")
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, 500);

    if let Some(query) = arg_str(args, "query") {
        let _ = session.wait_ready(false).await?;
        session.refresh_tracked_documents().await?;
        let root = session.workspace_root()?.to_path_buf();
        let index = session.backend()?.workspace_index();
        let search = SearchSession::from_existing(root, index);
        return Ok(outcome_to_json(
            "implementations",
            query,
            search.impls(query),
            limit,
        ));
    }

    let (path, position) = require_file_position(session, args)?;
    let _ = session.wait_ready(false).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let response = session
        .backend()?
        .goto_implementation(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .map_err(|err| anyhow!("goto_implementation failed: {err}"))?;

    let locations = flatten_goto_response(response);
    let total = locations.len();
    let formatted: Vec<Value> = locations
        .iter()
        .take(limit)
        .map(|loc| format_location(session, loc))
        .collect();

    Ok(json!({
        "total": total,
        "truncated": total > limit,
        "implementations": formatted
    }))
}

// ---------------------------------------------------------------------------
// Tool 8: hyperion_call_hierarchy
// ---------------------------------------------------------------------------

async fn tool_call_hierarchy(session: &mut McpSession, args: &Value) -> Result<Value> {
    let (path, position) = require_file_position(session, args)?;
    let direction = arg_str(args, "direction").unwrap_or("both");
    let want_incoming = matches!(direction, "incoming" | "both");
    let want_outgoing = matches!(direction, "outgoing" | "both");
    if !want_incoming && !want_outgoing {
        bail!("invalid direction '{direction}' (expected incoming, outgoing, or both)");
    }

    let _ = session.wait_ready(false).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let prepared = session
        .backend()?
        .prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .map_err(|err| anyhow!("prepare_call_hierarchy failed: {err}"))?
        .unwrap_or_default();

    let Some(target) = prepared.into_iter().next() else {
        return Ok(json!({
            "found": false,
            "target": null,
            "incoming": [],
            "outgoing": []
        }));
    };

    let incoming = if want_incoming {
        session
            .backend()?
            .incoming_calls(CallHierarchyIncomingCallsParams {
                item: target.clone(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .map_err(|err| anyhow!("incoming_calls failed: {err}"))?
            .unwrap_or_default()
            .into_iter()
            .map(|call| {
                let sites: Vec<Value> = call
                    .from_ranges
                    .iter()
                    .map(|r| {
                        json!({
                            "line": r.start.line + 1,
                            "column": r.start.character + 1
                        })
                    })
                    .collect();
                json!({
                    "caller": format_call_hierarchy_item(session, &call.from),
                    "call_sites": sites
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let outgoing = if want_outgoing {
        session
            .backend()?
            .outgoing_calls(CallHierarchyOutgoingCallsParams {
                item: target.clone(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .map_err(|err| anyhow!("outgoing_calls failed: {err}"))?
            .unwrap_or_default()
            .into_iter()
            .map(|call| {
                let sites: Vec<Value> = call
                    .from_ranges
                    .iter()
                    .map(|r| {
                        json!({
                            "line": r.start.line + 1,
                            "column": r.start.character + 1
                        })
                    })
                    .collect();
                json!({
                    "callee": format_call_hierarchy_item(session, &call.to),
                    "call_sites": sites
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    Ok(json!({
        "found": true,
        "target": format_call_hierarchy_item(session, &target),
        "incoming": incoming,
        "outgoing": outgoing
    }))
}

fn format_call_hierarchy_item(
    session: &McpSession,
    item: &tower_lsp::lsp_types::CallHierarchyItem,
) -> Value {
    let file = item
        .uri
        .to_file_path()
        .map_or_else(|()| item.uri.to_string(), |p| session.relativize(&p));
    json!({
        "name": item.name,
        "kind": symbol_kind_label(item.kind),
        "detail": item.detail,
        "file": file,
        "line": item.selection_range.start.line + 1,
        "column": item.selection_range.start.character + 1
    })
}

// ---------------------------------------------------------------------------
// Tool 9: hyperion_rename
// ---------------------------------------------------------------------------

async fn tool_rename(session: &mut McpSession, args: &Value) -> Result<Value> {
    let (path, position) = require_file_position(session, args)?;
    let new_name = arg_str(args, "new_name")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing required string argument `new_name`"))?;
    let apply = arg_bool(args, "apply").unwrap_or(false);

    let _ = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;
    // Allow any background dependent-invalidation from didOpen/didChange to settle
    // so destructive refactoring sees a complete workspace generation.
    let _ = session
        .wait_refactoring_ready(Duration::from_secs(5))
        .await?;

    let prepare = session
        .backend()?
        .prepare_rename(TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: synced.uri.clone(),
            },
            position,
        })
        .await
        .map_err(|err| anyhow!("prepare_rename failed: {err}"))?;

    if prepare.is_none() {
        return Ok(json!({
            "can_rename": false,
            "applied": false,
            "reason": "No renameable symbol at the specified position"
        }));
    }

    let edit = session
        .backend()?
        .rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            new_name: new_name.to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .map_err(|err| anyhow!("rename failed: {err}"))?;

    let Some(edit) = edit else {
        return Ok(json!({
            "can_rename": false,
            "applied": false,
            "reason": "Rename produced no workspace edits (symbol may be external or workspace index is incomplete)"
        }));
    };

    let preview = summarize_workspace_edit(session, &edit);
    if apply {
        let applied_summary = session.apply_workspace_edit(&edit).await?;
        Ok(json!({
            "can_rename": true,
            "applied": true,
            "new_name": new_name,
            "summary": applied_summary,
            "preview": preview
        }))
    } else {
        Ok(json!({
            "can_rename": true,
            "applied": false,
            "new_name": new_name,
            "preview": preview
        }))
    }
}

fn summarize_workspace_edit(session: &McpSession, edit: &WorkspaceEdit) -> Value {
    let mut edits_by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut resource_ops: Vec<Value> = Vec::new();

    let mut push_doc_edit = |uri: &Url, te: &tower_lsp::lsp_types::TextEdit| {
        let file = uri
            .to_file_path()
            .map_or_else(|()| uri.to_string(), |p| session.relativize(&p));
        edits_by_file.entry(file).or_default().push(json!({
            "start_line": te.range.start.line + 1,
            "start_column": te.range.start.character + 1,
            "end_line": te.range.end.line + 1,
            "end_column": te.range.end.character + 1,
            "new_text": te.new_text
        }));
    };

    if let Some(doc_changes) = &edit.document_changes {
        match doc_changes {
            DocumentChanges::Edits(edits) => {
                for doc_edit in edits {
                    for te in &doc_edit.edits {
                        let edit_item = match te {
                            OneOf::Left(e) => e,
                            OneOf::Right(a) => &a.text_edit,
                        };
                        push_doc_edit(&doc_edit.text_document.uri, edit_item);
                    }
                }
            }
            DocumentChanges::Operations(ops) => {
                for op in ops {
                    match op {
                        DocumentChangeOperation::Edit(doc_edit) => {
                            for te in &doc_edit.edits {
                                let edit_item = match te {
                                    OneOf::Left(e) => e,
                                    OneOf::Right(a) => &a.text_edit,
                                };
                                push_doc_edit(&doc_edit.text_document.uri, edit_item);
                            }
                        }
                        DocumentChangeOperation::Op(res) => match res {
                            ResourceOp::Create(c) => {
                                let file = c.uri.to_file_path().map_or_else(
                                    |()| c.uri.to_string(),
                                    |p| session.relativize(&p),
                                );
                                resource_ops.push(json!({ "op": "create", "file": file }));
                            }
                            ResourceOp::Rename(r) => {
                                let from = r.old_uri.to_file_path().map_or_else(
                                    |()| r.old_uri.to_string(),
                                    |p| session.relativize(&p),
                                );
                                let to = r.new_uri.to_file_path().map_or_else(
                                    |()| r.new_uri.to_string(),
                                    |p| session.relativize(&p),
                                );
                                resource_ops
                                    .push(json!({ "op": "rename", "from": from, "to": to }));
                            }
                            ResourceOp::Delete(d) => {
                                let file = d.uri.to_file_path().map_or_else(
                                    |()| d.uri.to_string(),
                                    |p| session.relativize(&p),
                                );
                                resource_ops.push(json!({ "op": "delete", "file": file }));
                            }
                        },
                    }
                }
            }
        }
    } else if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            for te in edits {
                push_doc_edit(uri, te);
            }
        }
    }

    let total_edits: usize = edits_by_file.values().map(Vec::len).sum();
    let files: Vec<Value> = edits_by_file
        .into_iter()
        .map(|(file, edits)| {
            json!({
                "file": file,
                "edit_count": edits.len(),
                "edits": edits
            })
        })
        .collect();

    json!({
        "file_count": files.len(),
        "total_text_edits": total_edits,
        "files": files,
        "resource_operations": resource_ops
    })
}

// ---------------------------------------------------------------------------
// Tool 10: hyperion_security_scan
// ---------------------------------------------------------------------------

async fn tool_security_scan(session: &McpSession, args: &Value) -> Result<Value> {
    let target = match arg_str(args, "path") {
        Some(raw) => session.resolve_path(raw)?,
        None => session.workspace_root()?.to_path_buf(),
    };
    if !target.exists() {
        bail!("scan target does not exist: {}", target.display());
    }

    let min_severity = match arg_str(args, "min_severity") {
        Some(raw) => parse_security_severity(raw)?,
        None => Severity::Low,
    };
    let interprocedural = arg_bool(args, "interprocedural").unwrap_or(true);
    let exclude_tests = arg_bool(args, "exclude_tests").unwrap_or(false);
    let auto_classpath = arg_bool(args, "auto_classpath").unwrap_or(true);
    let reachability = arg_bool(args, "reachability").unwrap_or_else(|| target.is_dir());
    let include_fixes = arg_bool(args, "include_fixes").unwrap_or(false);
    let limit = arg_usize(args, "limit")
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, 500);
    let workspace_root = session.workspace_root()?.to_path_buf();

    let mut advisory_db_paths: Vec<PathBuf> = Vec::new();
    if let Some(raw_dbs) = args.get("advisory_db").and_then(Value::as_array) {
        for entry in raw_dbs {
            if let Some(raw) = entry.as_str() {
                advisory_db_paths.push(session.resolve_path(raw)?);
            }
        }
    }

    let discovered_cp = if auto_classpath {
        let cp_root = if target.is_dir() {
            &target
        } else {
            &workspace_root
        };
        hyperion_security::discover_workspace_classpath(
            cp_root,
            &hyperion_security::ClasspathDiscoveryOptions {
                include_test_jars: !exclude_tests,
                ..hyperion_security::ClasspathDiscoveryOptions::default()
            },
        )
        .await
    } else {
        hyperion_security::WorkspaceClasspath::default()
    };

    let mut jar_paths: Vec<PathBuf> = discovered_cp.resolved_jars.clone();
    if let Some(known) = session
        .backend()?
        .project_classpaths()
        .known_dependency_jars(&workspace_root)
    {
        jar_paths.extend(known);
    }
    if let Some(raw_jars) = args.get("jars").and_then(Value::as_array) {
        for entry in raw_jars {
            if let Some(raw) = entry.as_str() {
                jar_paths.push(session.resolve_path(raw)?);
            }
        }
    }
    jar_paths.sort();
    jar_paths.dedup();

    let resolved_deps = discovered_cp.dependencies;
    let target_clone = target.clone();
    let root_clone = workspace_root.clone();
    let (
        findings,
        detected_frameworks,
        files_scanned,
        bytecode_stats,
        reachability_report,
        planned_fixes,
    ) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut registry = FrameworkRegistry::with_builtin();
        let detected: Vec<String> = registry
            .detect_frameworks(&root_clone)
            .into_iter()
            .filter(|r| r.confidence.exceeds_threshold())
            .map(|r| r.framework_id)
            .collect();
        let (sources, sinks, sanitizers) = registry.into_registries();

        let mut config = ScanConfig {
            min_severity,
            interprocedural,
            exclude_tests,
            ..ScanConfig::default()
        };
        if !exclude_tests {
            config
                .exclude_patterns
                .retain(|p| p != "**/test/**" && p != "**/tests/**");
        }

        let mut scanner = SecurityScanner::with_frameworks(config, sources, sinks, sanitizers);
        let bytecode_stats = if jar_paths.is_empty() {
            hyperion_security::BytecodeAnalysisStats::default()
        } else {
            scanner.load_classpath_jars(&jar_paths)
        };

        let (mut findings, files_scanned) = if target_clone.is_file() {
            let source = hyperion_workspace::read_source_file(&target_clone)
                .with_context(|| format!("failed to read {}", target_clone.display()))?;
            (scanner.scan_source(&source, &target_clone), 1usize)
        } else {
            let (dir_findings, stats) = scanner.scan_directory_with_stats(&target_clone);
            (dir_findings, stats.files_scanned)
        };

        let reachability_report = if reachability {
            let reach_root = if target_clone.is_dir() {
                &target_clone
            } else {
                &root_clone
            };
            let mut advisory_db = hyperion_security::AdvisoryDatabase::with_builtin();
            let _ = advisory_db.load_default_cache();
            for db_path in &advisory_db_paths {
                advisory_db.load_path(db_path).map_err(|e| {
                    anyhow!("failed to load advisory DB {}: {e}", db_path.display())
                })?;
            }
            let opts = hyperion_security::ReachabilityOptions {
                advisories: Some(&advisory_db),
                resolved_dependencies: &resolved_deps,
                classpath_jars: &jar_paths,
            };
            Some(
                hyperion_security::analyze_workspace_cve_reachability_with_options(
                    reach_root,
                    &mut findings,
                    &opts,
                ),
            )
        } else {
            None
        };

        findings.retain(|f| f.severity >= min_severity);

        let planned_fixes = if include_fixes {
            Some(hyperion_security::plan_fixes(&findings))
        } else {
            None
        };

        Ok((
            findings,
            detected,
            files_scanned,
            bytecode_stats,
            reachability_report,
            planned_fixes,
        ))
    })
    .await
    .context("security scan task panicked")??;

    let mut by_severity = BTreeMap::new();
    for f in &findings {
        *by_severity.entry(f.severity.to_string()).or_insert(0usize) += 1;
    }

    let total = findings.len();
    let formatted: Vec<Value> = findings
        .iter()
        .take(limit)
        .map(|f| {
            let loc = f.display_location();
            let dataflow: Vec<Value> = f
                .dataflow
                .iter()
                .map(|step| {
                    json!({
                        "file": session.relativize(&step.location.file),
                        "line": step.location.line,
                        "column": step.location.column,
                        "description": step.description,
                        "code": step.code_snippet.trim()
                    })
                })
                .collect();
            json!({
                "id": f.id,
                "rule_id": f.rule_id,
                "vuln_type": f.vuln_type.as_str(),
                "cwe": f.vuln_type.cwe_id(),
                "severity": f.severity.to_string(),
                "confidence": f.confidence,
                "file": session.relativize(&loc.file),
                "line": loc.line,
                "column": loc.column,
                "end_line": loc.end_line,
                "end_column": loc.end_column,
                "message": f.message,
                "code_snippet": f.code_snippet.trim(),
                "dataflow": dataflow,
                "remediation": f.remediation
            })
        })
        .collect();

    let mut payload = json!({
        "target": session.relativize(&target),
        "files_scanned": files_scanned,
        "detected_frameworks": detected_frameworks,
        "bytecode_analysis": bytecode_stats,
        "summary": {
            "total": total,
            "by_severity": by_severity
        },
        "truncated": total > limit,
        "findings": formatted
    });

    if let Some(report) = reachability_report {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("cve_reachability".to_string(), json!(report));
        }
    }
    if let Some(plan) = planned_fixes {
        let fixes_json: Vec<Value> = plan
            .fixes
            .iter()
            .map(|fix| {
                json!({
                    "finding_id": fix.finding_id,
                    "vuln_type": fix.vuln_type,
                    "file": session.relativize(&fix.file),
                    "line": fix.line,
                    "description": fix.description,
                    "original_line": fix.original_line,
                    "replacement_line": fix.replacement_line
                })
            })
            .collect();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("proposed_fixes".to_string(), json!(fixes_json));
        }
    }

    Ok(payload)
}

fn parse_security_severity(raw: &str) -> Result<Severity> {
    match raw.to_ascii_lowercase().as_str() {
        "info" => Ok(Severity::Info),
        "low" => Ok(Severity::Low),
        "medium" => Ok(Severity::Medium),
        "high" => Ok(Severity::High),
        "critical" => Ok(Severity::Critical),
        other => {
            bail!("invalid min_severity '{other}' (expected info, low, medium, high, or critical)")
        }
    }
}

// ---------------------------------------------------------------------------
// Tool 11: hyperion_resolve_launch
// ---------------------------------------------------------------------------

async fn tool_resolve_launch(session: &McpSession, args: &Value) -> Result<Value> {
    let file_arg =
        arg_str(args, "file").ok_or_else(|| anyhow!("missing required string argument `file`"))?;
    let path = session.resolve_path(file_arg)?;
    let text = hyperion_workspace::read_source_file(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;

    let position = arg_u32(args, "line").map(|line| {
        let col = arg_u32(args, "column").unwrap_or(1);
        Position::new(line.saturating_sub(1), col.saturating_sub(1))
    });
    let target = LaunchTarget::parse(arg_str(args, "target"));

    let _ = session.wait_ready(true).await?;
    let workspace_root = session.workspace_root()?.to_path_buf();
    let store = session.backend()?.project_classpaths();

    let resolved = resolve_launch(&LaunchRequest {
        path: &path,
        text: &text,
        position,
        target,
        workspace_root: &workspace_root,
        store,
    });

    match resolved {
        Some(mut launch) => {
            if let Some(obj) = launch.as_object_mut() {
                obj.insert("found".to_string(), json!(true));
                obj.insert("file".to_string(), json!(session.relativize(&path)));
            }
            Ok(launch)
        }
        None => Ok(json!({
            "found": false,
            "file": session.relativize(&path),
            "launch": null,
            "reason": "No matching main entry point or test target found"
        })),
    }
}

// ---------------------------------------------------------------------------
// Tool 12: hyperion_format
// ---------------------------------------------------------------------------

async fn tool_format(session: &mut McpSession, args: &Value) -> Result<Value> {
    let paths = collect_file_args(session, args)?;
    if paths.is_empty() {
        bail!("provide `file` or non-empty `files`");
    }
    let apply = arg_bool(args, "apply").unwrap_or(false);
    let config = FormatConfig::default();

    let mut results = Vec::with_capacity(paths.len());
    let mut changed_count = 0usize;

    for path in paths {
        if path.extension().and_then(|e| e.to_str()) != Some("java") {
            bail!(
                "hyperion_format currently supports .java files only: {}",
                path.display()
            );
        }
        let source = hyperion_workspace::read_source_file(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let formatted = format_source(&source, &config)
            .map_err(|err| anyhow!("failed to format {}: {err}", path.display()))?;
        let needs_formatting = source != formatted;
        if needs_formatting {
            changed_count += 1;
            if apply {
                std::fs::write(&path, &formatted)
                    .with_context(|| format!("failed to write {}", path.display()))?;
                let _ = session.ensure_document_synced(&path).await;
            }
        }
        results.push(json!({
            "file": session.relativize(&path),
            "changed": needs_formatting,
            "applied": apply && needs_formatting
        }));
    }

    Ok(json!({
        "applied": apply,
        "files_checked": results.len(),
        "files_needing_formatting": changed_count,
        "results": results
    }))
}

// ---------------------------------------------------------------------------
// Shared argument parsing & formatting helpers
// ---------------------------------------------------------------------------

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn arg_u32(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
}

fn collect_file_args(session: &McpSession, args: &Value) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if let Some(single) = arg_str(args, "file") {
        out.push(session.resolve_path(single)?);
    }
    if let Some(arr) = args.get("files").and_then(Value::as_array) {
        for item in arr {
            let raw = item
                .as_str()
                .ok_or_else(|| anyhow!("entries in `files` must be strings"))?;
            out.push(session.resolve_path(raw)?);
        }
    }
    Ok(out)
}

fn require_file_position(session: &McpSession, args: &Value) -> Result<(PathBuf, Position)> {
    let file_arg = arg_str(args, "file")
        .ok_or_else(|| anyhow!("missing required string argument `file` (or provide `query`)"))?;
    let line = arg_u32(args, "line")
        .filter(|&n| n >= 1)
        .ok_or_else(|| anyhow!("missing required 1-based integer argument `line`"))?;
    let column = arg_u32(args, "column")
        .filter(|&n| n >= 1)
        .ok_or_else(|| anyhow!("missing required 1-based integer argument `column`"))?;
    let path = session.resolve_path(file_arg)?;
    Ok((path, Position::new(line - 1, column - 1)))
}

fn flatten_goto_response(response: Option<GotoDefinitionResponse>) -> Vec<Location> {
    match response {
        Some(GotoDefinitionResponse::Scalar(loc)) => vec![loc],
        Some(GotoDefinitionResponse::Array(locs)) => locs,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
        None => Vec::new(),
    }
}

fn format_location(session: &McpSession, loc: &Location) -> Value {
    let line_1based = loc.range.start.line + 1;
    let col_1based = loc.range.start.character + 1;
    let (file, snippet) = match loc.uri.to_file_path() {
        Ok(path) => {
            let snippet = read_line_snippet(&path, loc.range.start.line);
            (session.relativize(&path), snippet)
        }
        Err(()) => (loc.uri.to_string(), None),
    };
    json!({
        "file": file,
        "line": line_1based,
        "column": col_1based,
        "end_line": loc.range.end.line + 1,
        "end_column": loc.range.end.character + 1,
        "text": snippet
    })
}

fn read_line_snippet(path: &Path, line_0based: u32) -> Option<String> {
    let text = hyperion_workspace::read_source_file(path).ok()?;
    text.lines()
        .nth(line_0based as usize)
        .map(|l| l.trim().to_string())
}

fn outcome_to_json(field_name: &str, query: &str, outcome: Outcome, limit: usize) -> Value {
    match outcome {
        Outcome::Hits(hits) => {
            let total = hits.len();
            let limited: Vec<_> = hits.into_iter().take(limit).collect();
            json!({
                "query": query,
                "status": "ok",
                "total": total,
                "truncated": total > limit,
                field_name: limited
            })
        }
        Outcome::Ambiguous(candidates) => json!({
            "query": query,
            "status": "ambiguous",
            "message": format!("Ambiguous symbol '{query}'; re-run with a fully qualified name"),
            "candidates": candidates
        }),
        Outcome::Unavailable(reason) => json!({
            "query": query,
            "status": "unavailable",
            "message": reason
        }),
    }
}

const fn symbol_kind_label(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::ENUM_MEMBER => "enum_member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::TYPE_PARAMETER => "type_parameter",
        _ => "symbol",
    }
}
