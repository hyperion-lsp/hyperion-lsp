// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! MCP tool definitions and execution handlers backed by Hyperion's live
//! semantic engine, refactoring engine, launch resolver, formatter, and SAST
//! security scanner.
//!
//! All line and column parameters and outputs are **1-based** to match editor
//! display and avoid off-by-one errors for LLM agents.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use hyperion_fmt::{format_source, FormatConfig};
use hyperion_security::{FrameworkRegistry, ScanConfig, SecurityScanner, Severity};
use hyperion_workspace::Language;
use serde_json::{json, Value};
use tower_lsp::lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CodeAction, CodeActionContext, CodeActionKind, CodeActionOrCommand, CodeActionParams,
    CodeActionTriggerKind, Diagnostic, DiagnosticSeverity, DocumentChangeOperation,
    DocumentChanges, DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse,
    GotoDefinitionParams, GotoDefinitionResponse, HoverContents, HoverParams, Location,
    MarkedString, MessageType, NumberOrString, OneOf, PartialResultParams, Position, Range,
    ReferenceContext, ReferenceParams, RenameParams, ResourceOp, SymbolInformation, SymbolKind,
    TextDocumentIdentifier, TextDocumentPositionParams, TypeHierarchyItem,
    TypeHierarchyPrepareParams, TypeHierarchySubtypesParams, TypeHierarchySupertypesParams, Url,
    WorkDoneProgressParams, WorkspaceEdit, WorkspaceSymbolParams,
};
use tower_lsp::LanguageServer;

use crate::diagnostic_engine::collect_diagnostics_for_file;
use crate::launch::{resolve_launch, LaunchRequest, LaunchTarget};
use crate::mcp::protocol::ToolDefinition;
use crate::mcp::session::McpSession;
use crate::run_executor::{
    compile_and_run_tests_with_project_classpaths, compile_and_run_with_project_classpaths,
};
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
            description: "Format or check formatting of Java and Kotlin source files (`.java`, `.kt`, `.kts`) using Hyperion's built-in formatter (palantir-java-format / Kotlin official style). Defaults to check-only (`apply: false`); pass `apply: true` to write changes to disk.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Single Java or Kotlin file path to format or check."
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of Java or Kotlin file paths to format or check."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, write formatted output to disk. Default: false (check only)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_code_actions",
            description: "List or apply compiler-backed LSP code actions (quick fixes, auto-imports, organize imports, implement missing members, override methods, semantic extract variable/method, surround-with) for a Java or Kotlin file position/selection. Live diagnostics for the target range are attached automatically. Defaults to preview-only (`apply: false`).",
            input_schema: json!({
                "type": "object",
                "required": ["file", "line"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based start line number."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based start column number. Default: 1."
                    },
                    "end_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based end line number for range selections (defaults to `line`)."
                    },
                    "end_column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based end column number for range selections (defaults to `column`)."
                    },
                    "kind": {
                        "type": "string",
                        "description": "Optional LSP code action kind filter (e.g. `quickfix`, `refactor.extract`, `source.organizeImports`, `source.generate.implement`)."
                    },
                    "action_title": {
                        "type": "string",
                        "description": "Optional title (exact or case-insensitive substring) to select a specific action to preview or apply."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, apply the selected enabled action's WorkspaceEdit to disk and re-sync the workspace. Default: false."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_security_fix",
            description: "Plan or apply deterministic, compiler-safe security auto-remediations across Java, Kotlin, Thymeleaf/FreeMarker templates, and Spring configs (weak crypto, unsafe deserialization, XXE, XSS, etc.). Defaults to dry-run (`apply: false`); pass `apply: true` to patch files on disk, re-sync the live backend, and optionally re-scan to verify finding counts dropped.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File or directory path to scan and remediate (workspace-relative or absolute). Defaults to workspace root."
                    },
                    "rule_id": {
                        "type": "string",
                        "description": "Optional rule ID filter (exact or prefix match, e.g. `SEC001`)."
                    },
                    "min_severity": {
                        "type": "string",
                        "enum": ["info", "low", "medium", "high", "critical"],
                        "description": "Minimum severity to remediate. Default: `low`."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, write deterministic fixes to disk and re-sync affected files. Default: false (plan/preview only)."
                    },
                    "verify": {
                        "type": "boolean",
                        "description": "When `apply: true`, re-run the security scan afterwards to report before/after finding counts. Default: true."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_type_hierarchy",
            description: "Explore supertypes and/or subtypes across Java and Kotlin inheritance hierarchies. Supports either file+line+column OR a type query (simple name or FQN).",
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
                    "query": {
                        "type": "string",
                        "description": "Type simple name or fully qualified name (alternative to file+line+column)."
                    },
                    "direction": {
                        "type": "string",
                        "enum": ["supertypes", "subtypes", "both"],
                        "description": "Which hierarchy direction to traverse. Default: `both`."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5,
                        "description": "Maximum traversal depth in each direction. Default: 2."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_run_main",
            description: "Compile (if needed) and execute a Java or Kotlin `main` entry point directly inside Hyperion's in-process zero-JVM bytecode VM, returning structured stdout/logs and summary without spawning an external JVM.",
            input_schema: json!({
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path containing the `main` method (workspace-relative or absolute)."
                    },
                    "class_name": {
                        "type": "string",
                        "description": "Optional fully qualified main class name. Auto-resolved from `file` when omitted."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "description": "Execution timeout in milliseconds. Default: 15000."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_run_test",
            description: "Compile (if needed) and execute JUnit 5, JUnit 4, or kotlin.test `@Test` methods (with `@BeforeAll`/`@BeforeEach`/`@AfterEach`/`@AfterAll` lifecycle hooks) directly inside Hyperion's in-process zero-JVM bytecode VM, returning structured per-test pass/fail results, assertion diffs, and stdout without spawning an external JVM.",
            input_schema: json!({
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path containing the test class (workspace-relative or absolute)."
                    },
                    "class_name": {
                        "type": "string",
                        "description": "Optional test class name (simple or fully qualified). Auto-resolved from `file` when omitted."
                    },
                    "method_name": {
                        "type": "string",
                        "description": "Optional single `@Test` method name to run. When omitted, runs all non-disabled `@Test` methods in the class."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "description": "Execution timeout in milliseconds. Default: 15000."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_run_impacted_tests",
            description: "Discover every JUnit / kotlin.test file impacted by editing a Java or Kotlin source file (via WorkspaceIndex reverse-usage call-graph traversal + mirror test lookup) and run them in-process inside Hyperion's zero-JVM bytecode VM for sub-100ms Jest-like TDD feedback.",
            input_schema: json!({
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Modified source or test file path (workspace-relative or absolute)."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 6,
                        "description": "Maximum reverse-usage traversal depth (hops). Default: 3."
                    },
                    "max_files": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "Maximum impacted test files to execute. Default: 12."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "description": "Execution timeout in milliseconds. Default: 15000."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_verify_change",
            description: "Atomic proof-carrying verification for one or more edited Java/Kotlin files: runs instant javac-style diagnostics, executes impacted tests in-process in Hyperion's bytecode VM, checks security findings, and returns a single pass/fail verification proof badge.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Single edited Java/Kotlin file path (workspace-relative or absolute)."
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Multiple edited Java/Kotlin file paths. Use either `file` or `files`."
                    },
                    "include_security": {
                        "type": "boolean",
                        "description": "Include security vulnerability scan in the proof. Default: true."
                    },
                    "run_tests": {
                        "type": "boolean",
                        "description": "Discover and execute impacted tests in-process. Default: true."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 60000,
                        "description": "Timeout for impacted test execution in milliseconds. Default: 15000."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_change_signature",
            description: "Overload-safe Change Method Signature refactoring for Java methods and Kotlin functions, including cross-language Java ↔ Kotlin call sites, Kotlin named arguments, and trailing lambdas. Rewrites the declaration and all exact call sites (leaving sibling overloads untouched): rename method/function, change return type, add/remove/reorder/retype/rename parameters. Preview by default or apply directly (`apply: true`).",
            input_schema: json!({
                "type": "object",
                "required": ["file", "line", "column"],
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Source file path containing the Java method or Kotlin function declaration (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number of the method/function declaration header (name, return type, or parameter)."
                    },
                    "column": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based column number inside the method/function declaration header."
                    },
                    "new_name": {
                        "type": "string",
                        "description": "Optional new method or function name."
                    },
                    "new_return_type": {
                        "type": "string",
                        "description": "Optional new return type (e.g. `long`, `Int`, `Optional<User>`)."
                    },
                    "remove_parameters": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0 },
                        "description": "0-based indices of parameters to remove from declaration and all call sites."
                    },
                    "reorder_parameters": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0 },
                        "description": "Permutation of surviving parameter indices after removals (e.g. `[1, 0]` to swap two parameters)."
                    },
                    "add_parameters": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["name", "type", "default_value"],
                            "properties": {
                                "index": { "type": "integer", "minimum": 0, "description": "Insertion index (defaults to end)." },
                                "name": { "type": "string" },
                                "type": { "type": "string" },
                                "default_value": { "type": "string", "description": "Expression inserted at existing call sites." },
                                "default_expr": { "type": "string", "description": "Optional Kotlin parameter default value expression placed in the declaration (e.g. `= 0` or `0`)." },
                                "varargs": { "type": "boolean" }
                            }
                        },
                        "description": "New parameters to add to declaration and call sites."
                    },
                    "change_types": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["index", "type"],
                            "properties": {
                                "index": { "type": "integer", "minimum": 0 },
                                "type": { "type": "string" }
                            }
                        },
                        "description": "Parameter type changes by 0-based index."
                    },
                    "rename_parameters": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["index", "name"],
                            "properties": {
                                "index": { "type": "integer", "minimum": 0 },
                                "name": { "type": "string" }
                            }
                        },
                        "description": "Parameter declaration renames by 0-based index."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "If true, apply text edits directly to disk and sync the workspace index. Default: false (preview only)."
                    }
                },
                "additionalProperties": false
            }),
        },
    ]
    .into_iter()
    .chain(crate::mcp::debug::debug_tool_definitions())
    .collect()
}

/// Dispatch an MCP `tools/call` invocation to the matching Hyperion tool.
pub async fn dispatch_tool(session: &mut McpSession, name: &str, args: &Value) -> Result<Value> {
    session.ensure_started(None).await?;

    if name.starts_with("hyperion_debug_") {
        return crate::mcp::debug::dispatch_debug_tool(session, name, args).await;
    }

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
        "hyperion_change_signature" => tool_change_signature(session, args).await,
        "hyperion_security_scan" => tool_security_scan(session, args).await,
        "hyperion_resolve_launch" => tool_resolve_launch(session, args).await,
        "hyperion_format" => tool_format(session, args).await,
        "hyperion_code_actions" => tool_code_actions(session, args).await,
        "hyperion_security_fix" => tool_security_fix(session, args).await,
        "hyperion_type_hierarchy" => tool_type_hierarchy(session, args).await,
        "hyperion_run_main" => tool_run_main(session, args).await,
        "hyperion_run_test" => tool_run_test(session, args).await,
        "hyperion_run_impacted_tests" => tool_run_impacted_tests(session, args).await,
        "hyperion_verify_change" => tool_verify_change(session, args).await,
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
    // A timeout still permits a purely local rename. The provider rechecks
    // readiness before producing any workspace edit.
    let _ = session.wait_refactoring_ready().await?;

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
        let ext = path.extension().and_then(|e| e.to_str());
        let source = hyperion_workspace::read_source_file(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let formatted = match ext {
            Some("java") => format_source(&source, &config)
                .map_err(|err| anyhow!("failed to format {}: {err}", path.display()))?,
            Some("kt" | "kts") => hyperion_fmt::format_kotlin_source(&source, &config)
                .map_err(|err| anyhow!("failed to format {}: {err}", path.display()))?,
            _ => bail!(
                "hyperion_format supports .java, .kt, and .kts files only: {}",
                path.display()
            ),
        };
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
// Tool 13: hyperion_code_actions
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
async fn tool_code_actions(session: &mut McpSession, args: &Value) -> Result<Value> {
    let file_arg =
        arg_str(args, "file").ok_or_else(|| anyhow!("missing required string argument `file`"))?;
    let line = arg_u32(args, "line")
        .filter(|&n| n >= 1)
        .ok_or_else(|| anyhow!("missing required 1-based integer argument `line`"))?;
    let column = arg_u32(args, "column").filter(|&n| n >= 1).unwrap_or(1);
    let end_line = arg_u32(args, "end_line")
        .filter(|&n| n >= 1)
        .unwrap_or(line);
    let end_column = arg_u32(args, "end_column")
        .filter(|&n| n >= 1)
        .unwrap_or(column);

    let kind_filter = arg_str(args, "kind")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title_filter = arg_str(args, "action_title")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let apply = arg_bool(args, "apply").unwrap_or(false);

    let path = session.resolve_path(file_arg)?;
    let workspace_ready = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;

    let range = Range::new(
        Position::new(line - 1, column - 1),
        Position::new(end_line - 1, end_column - 1),
    );

    // Automatically attach live diagnostics overlapping the requested range so
    // quick fixes (auto-imports, create member, security fixes) work seamlessly.
    let backend = session.backend()?;
    let options = backend.diagnostic_options();
    let language_id = match synced.language {
        Language::Java => "java",
        Language::Kotlin => "kotlin",
        Language::Groovy => "groovy",
        Language::Scala => "scala",
    };
    let all_diags = collect_diagnostics_for_file(
        synced.file_id,
        language_id,
        &synced.text,
        backend.semantic_host(),
        options.run_security.then(|| backend.security_provider()),
        workspace_ready,
        options,
    )
    .await;
    let range_diags: Vec<Diagnostic> = all_diags
        .into_iter()
        .filter(|d| ranges_overlap_or_same_line(d.range, range))
        .collect();

    let only = kind_filter.map(|k| vec![CodeActionKind::from(k.to_owned())]);
    let response = backend
        .code_action(CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: synced.uri.clone(),
            },
            range,
            context: CodeActionContext {
                diagnostics: range_diags,
                only,
                trigger_kind: Some(CodeActionTriggerKind::INVOKED),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .map_err(|err| anyhow!("code_action failed: {err}"))?;

    let mut actions: Vec<CodeAction> = Vec::new();
    for item in response.unwrap_or_default() {
        let mut action = match item {
            CodeActionOrCommand::CodeAction(ca) => ca,
            CodeActionOrCommand::Command(cmd) => CodeAction {
                title: cmd.title.clone(),
                command: Some(cmd),
                ..CodeAction::default()
            },
        };
        if let Some(kind_prefix) = kind_filter {
            let matches_kind = action
                .kind
                .as_ref()
                .is_some_and(|k| k.as_str().starts_with(kind_prefix));
            if !matches_kind {
                continue;
            }
        }
        // Resolve lazy actions that defer WorkspaceEdit computation to `codeAction/resolve`.
        if action.edit.is_none() && action.data.is_some() && action.disabled.is_none() {
            if let Ok(resolved) = backend.code_action_resolve(action.clone()).await {
                action = resolved;
            }
        }
        actions.push(action);
    }

    if apply {
        let selected = select_code_action_to_apply(&actions, title_filter)?;
        let Some(edit) = selected.edit.as_ref() else {
            bail!(
                "code action '{}' has no WorkspaceEdit to apply (command-only action)",
                selected.title
            );
        };
        let preview = summarize_workspace_edit(session, edit);
        let applied_summary = session.apply_workspace_edit(edit).await?;
        return Ok(json!({
            "file": session.relativize(&path),
            "applied": true,
            "action_title": selected.title,
            "kind": selected.kind.as_ref().map(CodeActionKind::as_str),
            "summary": applied_summary,
            "preview": preview
        }));
    }

    let filtered: Vec<&CodeAction> = if let Some(filter) = title_filter {
        let lower = filter.to_ascii_lowercase();
        actions
            .iter()
            .filter(|a| a.title.to_ascii_lowercase().contains(&lower))
            .collect()
    } else {
        actions.iter().collect()
    };

    let formatted: Vec<Value> = filtered
        .iter()
        .map(|action| {
            let edit_preview = action
                .edit
                .as_ref()
                .map(|edit| summarize_workspace_edit(session, edit));
            json!({
                "title": action.title,
                "kind": action.kind.as_ref().map(CodeActionKind::as_str),
                "is_preferred": action.is_preferred.unwrap_or(false),
                "disabled": action.disabled.is_some(),
                "disabled_reason": action.disabled.as_ref().map(|d| d.reason.as_str()),
                "has_edit": action.edit.is_some(),
                "command": action.command.as_ref().map(|c| c.command.as_str()),
                "edit_preview": edit_preview
            })
        })
        .collect();

    Ok(json!({
        "file": session.relativize(&path),
        "applied": false,
        "count": formatted.len(),
        "actions": formatted
    }))
}

const fn ranges_overlap_or_same_line(a: Range, b: Range) -> bool {
    let cursor_on_line = b.start.line == b.end.line
        && b.start.character == b.end.character
        && b.start.line >= a.start.line
        && b.start.line <= a.end.line;
    if cursor_on_line {
        return true;
    }
    let a_before_b = a.end.line < b.start.line
        || (a.end.line == b.start.line && a.end.character < b.start.character);
    let b_before_a = b.end.line < a.start.line
        || (b.end.line == a.start.line && b.end.character < a.start.character);
    !a_before_b && !b_before_a
}

fn select_code_action_to_apply<'a>(
    actions: &'a [CodeAction],
    title_filter: Option<&str>,
) -> Result<&'a CodeAction> {
    let enabled_with_edit: Vec<&CodeAction> = actions
        .iter()
        .filter(|a| a.disabled.is_none() && a.edit.is_some())
        .collect();

    if let Some(query) = title_filter {
        if let Some(exact) = enabled_with_edit.iter().find(|a| a.title == query) {
            return Ok(exact);
        }
        let lower = query.to_ascii_lowercase();
        let matches: Vec<&CodeAction> = enabled_with_edit
            .into_iter()
            .filter(|a| a.title.to_ascii_lowercase().contains(&lower))
            .collect();
        return match matches.len() {
            0 => bail!("no enabled code action matched action_title '{query}'"),
            1 => Ok(matches[0]),
            _ => {
                let titles: Vec<&str> = matches.iter().map(|a| a.title.as_str()).collect();
                bail!(
                    "ambiguous action_title '{query}'; matched: {}",
                    titles.join(", ")
                )
            }
        };
    }

    match enabled_with_edit.len() {
        0 => bail!("no applicable code actions with edits at this position"),
        1 => Ok(enabled_with_edit[0]),
        _ => {
            let preferred: Vec<&CodeAction> = enabled_with_edit
                .iter()
                .copied()
                .filter(|a| a.is_preferred == Some(true))
                .collect();
            if preferred.len() == 1 {
                return Ok(preferred[0]);
            }
            let titles: Vec<&str> = enabled_with_edit.iter().map(|a| a.title.as_str()).collect();
            bail!(
                "multiple applicable code actions found; pass `action_title` to pick one: {}",
                titles.join(", ")
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Tool 14: hyperion_security_fix
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
async fn tool_security_fix(session: &mut McpSession, args: &Value) -> Result<Value> {
    let target = match arg_str(args, "path") {
        Some(raw) => session.resolve_path(raw)?,
        None => session.workspace_root()?.to_path_buf(),
    };
    if !target.exists() {
        bail!("security fix target does not exist: {}", target.display());
    }

    let min_severity = match arg_str(args, "min_severity") {
        Some(raw) => parse_security_severity(raw)?,
        None => Severity::Low,
    };
    let rule_filter = arg_str(args, "rule_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);
    let apply = arg_bool(args, "apply").unwrap_or(false);
    let verify = arg_bool(args, "verify").unwrap_or(true);
    let workspace_root = session.workspace_root()?.to_path_buf();

    let scan_once = |target_path: PathBuf,
                     root_path: PathBuf,
                     min_sev: Severity,
                     rule: Option<String>| async move {
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut registry = FrameworkRegistry::with_builtin();
            let _ = registry.detect_frameworks(&root_path);
            let (sources, sinks, sanitizers) = registry.into_registries();
            let mut config = ScanConfig {
                min_severity: min_sev,
                interprocedural: true,
                exclude_tests: false,
                ..ScanConfig::default()
            };
            config
                .exclude_patterns
                .retain(|p| p != "**/test/**" && p != "**/tests/**");
            let scanner = SecurityScanner::with_frameworks(config, sources, sinks, sanitizers);
            let (mut findings, files_scanned) = if target_path.is_file() {
                let source = hyperion_workspace::read_source_file(&target_path)
                    .with_context(|| format!("failed to read {}", target_path.display()))?;
                (scanner.scan_source(&source, &target_path), 1usize)
            } else {
                let (dir_findings, stats) = scanner.scan_directory_with_stats(&target_path);
                (dir_findings, stats.files_scanned)
            };
            findings.retain(|f| f.severity >= min_sev);
            if let Some(ref rf) = rule {
                findings.retain(|f| {
                    f.rule_id
                        .as_deref()
                        .is_some_and(|id| id.to_ascii_uppercase().starts_with(rf))
                });
            }
            Ok((findings, files_scanned))
        })
        .await
        .context("security fix scan task panicked")?
    };

    let (findings_before, files_scanned) = scan_once(
        target.clone(),
        workspace_root.clone(),
        min_severity,
        rule_filter.clone(),
    )
    .await?;
    let total_before = findings_before.len();
    let mut plan = hyperion_security::plan_fixes(&findings_before);
    let unfixable_count = total_before.saturating_sub(plan.fixes.len());

    if !apply {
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
        return Ok(json!({
            "target": session.relativize(&target),
            "applied": false,
            "files_scanned": files_scanned,
            "findings_before": total_before,
            "fixable_count": plan.fixes.len(),
            "unfixable_count": unfixable_count,
            "planned_fixes": fixes_json
        }));
    }

    let apply_summary = hyperion_security::apply_fixes(&mut plan)
        .context("failed to apply deterministic security fixes")?;

    // Re-sync modified JVM source files into the live Backend.
    let mut modified_files: Vec<PathBuf> = plan
        .fixes
        .iter()
        .filter(|f| f.applied)
        .map(|f| f.file.clone())
        .collect();
    modified_files.sort();
    modified_files.dedup();
    for modified in &modified_files {
        if Language::from_path(modified).is_some() {
            let _ = session.ensure_document_synced(modified).await;
        }
    }

    let (findings_after, remaining_summary) = if verify {
        let (after, _) =
            scan_once(target.clone(), workspace_root, min_severity, rule_filter).await?;
        let remaining: Vec<Value> = after
            .iter()
            .take(50)
            .map(|f| {
                let loc = f.display_location();
                json!({
                    "rule_id": f.rule_id,
                    "vuln_type": f.vuln_type.as_str(),
                    "severity": f.severity.to_string(),
                    "file": session.relativize(&loc.file),
                    "line": loc.line,
                    "message": f.message
                })
            })
            .collect();
        (Some(after.len()), Some(remaining))
    } else {
        (None, None)
    };

    let applied_fixes: Vec<Value> = plan
        .fixes
        .iter()
        .map(|fix| {
            json!({
                "finding_id": fix.finding_id,
                "vuln_type": fix.vuln_type,
                "file": session.relativize(&fix.file),
                "line": fix.line,
                "description": fix.description,
                "applied": fix.applied
            })
        })
        .collect();

    Ok(json!({
        "target": session.relativize(&target),
        "applied": true,
        "verified": verify,
        "files_scanned": files_scanned,
        "files_modified": apply_summary.files_modified,
        "fixes_applied": apply_summary.fixes_applied,
        "fixes_skipped": apply_summary.fixes_skipped,
        "unfixable_count": unfixable_count,
        "findings_before": total_before,
        "findings_after": findings_after,
        "findings_resolved": findings_after.map(|after| total_before.saturating_sub(after)),
        "applied_fixes": applied_fixes,
        "remaining_findings": remaining_summary
    }))
}

// ---------------------------------------------------------------------------
// Tool 15: hyperion_type_hierarchy
// ---------------------------------------------------------------------------

async fn tool_type_hierarchy(session: &mut McpSession, args: &Value) -> Result<Value> {
    let direction = arg_str(args, "direction").unwrap_or("both");
    if !matches!(direction, "supertypes" | "subtypes" | "both") {
        bail!("invalid direction '{direction}' (expected supertypes, subtypes, or both)");
    }
    let depth = arg_usize(args, "depth").unwrap_or(2).clamp(1, 5);

    let _ = session.wait_ready(false).await?;

    let (path, position) = if let Some(query) = arg_str(args, "query") {
        session.refresh_tracked_documents().await?;
        let root = session.workspace_root()?.to_path_buf();
        let index = session.backend()?.workspace_index();
        let search = SearchSession::from_existing(root, index);
        match search.def(query) {
            Outcome::Hits(hits) => {
                let Some(first) = hits.first() else {
                    return Ok(json!({
                        "found": false,
                        "query": query,
                        "root": null,
                        "supertypes": [],
                        "subtypes": []
                    }));
                };
                let resolved_path = session.resolve_path(&first.path)?;
                let pos = Position::new(first.line.saturating_sub(1), first.col.saturating_sub(1));
                (resolved_path, pos)
            }
            Outcome::Ambiguous(candidates) => {
                return Ok(json!({
                    "found": false,
                    "status": "ambiguous",
                    "query": query,
                    "message": format!("Ambiguous type '{query}'; re-run with a fully qualified name"),
                    "candidates": candidates
                }));
            }
            Outcome::Unavailable(reason) => {
                return Ok(json!({
                    "found": false,
                    "status": "unavailable",
                    "query": query,
                    "message": reason
                }));
            }
        }
    } else {
        require_file_position(session, args)?
    };

    let synced = session.ensure_document_synced(&path).await?;
    let backend = session.backend()?;
    let prepared = backend
        .prepare_type_hierarchy(TypeHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: synced.uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .map_err(|err| anyhow!("prepare_type_hierarchy failed: {err}"))?;

    let Some(root_item) = prepared.and_then(|v| v.into_iter().next()) else {
        return Ok(json!({
            "found": false,
            "root": null,
            "supertypes": [],
            "subtypes": []
        }));
    };

    let root_key = type_hierarchy_item_key(&root_item);
    let supertypes = if matches!(direction, "supertypes" | "both") {
        let mut visited = HashSet::from([root_key.clone()]);
        collect_type_hierarchy_branch(session, &root_item, true, depth, &mut visited).await
    } else {
        Vec::new()
    };
    let subtypes = if matches!(direction, "subtypes" | "both") {
        let mut visited = HashSet::from([root_key]);
        collect_type_hierarchy_branch(session, &root_item, false, depth, &mut visited).await
    } else {
        Vec::new()
    };

    Ok(json!({
        "found": true,
        "direction": direction,
        "depth": depth,
        "root": format_type_hierarchy_item(session, &root_item),
        "supertypes": supertypes,
        "subtypes": subtypes
    }))
}

fn type_hierarchy_item_key(item: &TypeHierarchyItem) -> (String, u32, u32) {
    (
        item.uri.to_string(),
        item.selection_range.start.line,
        item.selection_range.start.character,
    )
}

fn format_type_hierarchy_item(session: &McpSession, item: &TypeHierarchyItem) -> Value {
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

fn collect_type_hierarchy_branch<'a>(
    session: &'a McpSession,
    item: &'a TypeHierarchyItem,
    is_super: bool,
    remaining_depth: usize,
    visited: &'a mut HashSet<(String, u32, u32)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + 'a>> {
    Box::pin(async move {
        if remaining_depth == 0 {
            return Vec::new();
        }
        let Ok(backend) = session.backend() else {
            return Vec::new();
        };
        let neighbors = if is_super {
            backend
                .supertypes(TypeHierarchySupertypesParams {
                    item: item.clone(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
        } else {
            backend
                .subtypes(TypeHierarchySubtypesParams {
                    item: item.clone(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
        };

        let mut nodes = Vec::new();
        for neighbor in neighbors {
            let key = type_hierarchy_item_key(&neighbor);
            if !visited.insert(key) {
                continue;
            }
            let children = collect_type_hierarchy_branch(
                session,
                &neighbor,
                is_super,
                remaining_depth - 1,
                visited,
            )
            .await;
            let mut node = format_type_hierarchy_item(session, &neighbor);
            if let Some(obj) = node.as_object_mut() {
                obj.insert(
                    if is_super { "supertypes" } else { "subtypes" }.to_string(),
                    json!(children),
                );
            }
            nodes.push(node);
        }
        nodes
    })
}

// ---------------------------------------------------------------------------
// Tool 16: hyperion_run_main
// ---------------------------------------------------------------------------

async fn tool_run_main(session: &mut McpSession, args: &Value) -> Result<Value> {
    let file_arg =
        arg_str(args, "file").ok_or_else(|| anyhow!("missing required string argument `file`"))?;
    let path = session.resolve_path(file_arg)?;
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000)
        .clamp(100, 60_000);

    let _ = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;
    let source_text = synced.text;
    let workspace_root = session.workspace_root()?.to_path_buf();
    let project_classpaths = session.backend()?.project_classpaths().clone();

    let main_class = if let Some(explicit) = arg_str(args, "class_name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        explicit.to_owned()
    } else {
        let resolved = resolve_launch(&LaunchRequest {
            path: &path,
            text: &source_text,
            position: None,
            target: LaunchTarget::Main,
            workspace_root: &workspace_root,
            store: &project_classpaths,
        })
        .ok_or_else(|| {
            anyhow!(
                "no main entry point found in {} (pass `class_name` explicitly if needed)",
                session.relativize(&path)
            )
        })?;
        resolved
            .get("launch")
            .and_then(|launch| launch.get("mainClass"))
            .or_else(|| resolved.get("mainClass"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow!("launch resolver did not return a `mainClass`"))?
    };

    let file_for_run = path.clone();
    let class_for_run = main_class.clone();
    let root_for_run = workspace_root.clone();
    let handle = tokio::task::spawn_blocking(move || {
        compile_and_run_with_project_classpaths(
            &file_for_run,
            &source_text,
            &class_for_run,
            Some(&root_for_run),
            &project_classpaths,
        )
    });

    match tokio::time::timeout(Duration::from_millis(timeout_ms), handle).await {
        Ok(Ok(outcome)) => {
            let success = outcome.summary_type != MessageType::ERROR;
            let logs: Vec<Value> = outcome
                .log_lines
                .iter()
                .map(|(ty, msg)| {
                    json!({
                        "level": message_type_label(*ty),
                        "message": msg
                    })
                })
                .collect();
            let stdout_lines: Vec<&str> = outcome
                .log_lines
                .iter()
                .filter(|(ty, _)| *ty == MessageType::LOG)
                .map(|(_, msg)| msg.as_str())
                .collect();
            Ok(json!({
                "file": session.relativize(&path),
                "main_class": main_class,
                "success": success,
                "timed_out": false,
                "summary": outcome.summary,
                "stdout": stdout_lines.join("\n"),
                "stdout_lines": stdout_lines,
                "logs": logs
            }))
        }
        Ok(Err(join_err)) => bail!("in-process VM execution panicked: {join_err}"),
        Err(_) => Ok(json!({
            "file": session.relativize(&path),
            "main_class": main_class,
            "success": false,
            "timed_out": true,
            "timeout_ms": timeout_ms,
            "summary": format!("Execution of '{main_class}' timed out after {timeout_ms}ms"),
            "stdout": "",
            "stdout_lines": [],
            "logs": []
        })),
    }
}

// ---------------------------------------------------------------------------
// Tool 17: hyperion_run_test
// ---------------------------------------------------------------------------

async fn tool_run_test(session: &mut McpSession, args: &Value) -> Result<Value> {
    let file_arg =
        arg_str(args, "file").ok_or_else(|| anyhow!("missing required string argument `file`"))?;
    let path = session.resolve_path(file_arg)?;
    let class_name = arg_str(args, "class_name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let method_name = arg_str(args, "method_name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000)
        .clamp(100, 60_000);

    let _ = session.wait_ready(true).await?;
    let synced = session.ensure_document_synced(&path).await?;
    let source_text = synced.text;
    let workspace_root = session.workspace_root()?.to_path_buf();
    let project_classpaths = session.backend()?.project_classpaths().clone();

    let file_for_run = path.clone();
    let class_for_run = class_name.clone();
    let method_for_run = method_name.clone();
    let root_for_run = workspace_root.clone();
    let handle = tokio::task::spawn_blocking(move || {
        compile_and_run_tests_with_project_classpaths(
            &file_for_run,
            &source_text,
            class_for_run.as_deref(),
            method_for_run.as_deref(),
            Some(&root_for_run),
            &project_classpaths,
        )
    });

    match tokio::time::timeout(Duration::from_millis(timeout_ms), handle).await {
        Ok(Ok(outcome)) => {
            let success = outcome.summary_type != MessageType::ERROR && outcome.failed == 0;
            let tests: Vec<Value> = outcome
                .results
                .iter()
                .map(|r| {
                    json!({
                        "class_name": r.class_name,
                        "method_name": r.method_name,
                        "display_name": r.display_name,
                        "passed": r.passed,
                        "skipped": r.skipped,
                        "duration_ms": r.duration_ms,
                        "failure_class": r.failure_class,
                        "failure_message": r.failure_message,
                        "stack_trace": r.stack_trace,
                        "stdout": r.stdout,
                        "stderr": r.stderr,
                    })
                })
                .collect();
            let logs: Vec<Value> = outcome
                .log_lines
                .iter()
                .map(|(ty, msg)| {
                    json!({
                        "level": message_type_label(*ty),
                        "message": msg
                    })
                })
                .collect();
            Ok(json!({
                "file": session.relativize(&path),
                "class_name": outcome.class_name,
                "success": success,
                "timed_out": false,
                "total": outcome.total,
                "passed": outcome.passed,
                "failed": outcome.failed,
                "skipped": outcome.skipped,
                "summary": outcome.summary,
                "tests": tests,
                "logs": logs
            }))
        }
        Ok(Err(join_err)) => bail!("in-process VM test execution panicked: {join_err}"),
        Err(_) => Ok(json!({
            "file": session.relativize(&path),
            "class_name": class_name.unwrap_or_default(),
            "success": false,
            "timed_out": true,
            "timeout_ms": timeout_ms,
            "total": 0,
            "passed": 0,
            "failed": 0,
            "summary": format!("Test execution timed out after {timeout_ms}ms"),
            "tests": [],
            "logs": []
        })),
    }
}

// ---------------------------------------------------------------------------
// Tool 17b: hyperion_run_impacted_tests
// ---------------------------------------------------------------------------

async fn tool_run_impacted_tests(session: &mut McpSession, args: &Value) -> Result<Value> {
    let file_arg =
        arg_str(args, "file").ok_or_else(|| anyhow!("missing required string argument `file`"))?;
    let path = session.resolve_path(file_arg)?;
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .map_or(crate::live_test::DEFAULT_IMPACT_MAX_DEPTH, |d| d as usize)
        .min(6);
    let max_files = args
        .get("max_files")
        .and_then(Value::as_u64)
        .map_or(crate::live_test::DEFAULT_IMPACT_MAX_FILES, |f| f as usize)
        .clamp(1, 50);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000)
        .clamp(100, 60_000);

    let _ = session.wait_ready(true).await?;
    session.refresh_tracked_documents().await?;
    let synced = session.ensure_document_synced(&path).await?;
    let source_text = synced.text;
    let workspace_root = session.workspace_root()?.to_path_buf();
    let backend = session.backend()?;
    let index = backend.workspace_index();
    let cache = std::sync::Arc::clone(backend.live_tests());
    let project_classpaths = backend.project_classpaths().clone();

    let file_for_run = path.clone();
    let root_for_run = workspace_root.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let open_buffers = std::collections::HashMap::new();
        crate::live_test::run_impacted_tests(
            &index,
            &cache,
            &file_for_run,
            &source_text,
            Some(&root_for_run),
            &project_classpaths,
            &open_buffers,
            max_depth,
            max_files,
        )
    });

    match tokio::time::timeout(Duration::from_millis(timeout_ms), handle).await {
        Ok(Ok(report)) => Ok(json!({
            "file": session.relativize(&path),
            "success": report.failed == 0,
            "timed_out": false,
            "impacted_count": report.impacted_count,
            "total": report.total,
            "passed": report.passed,
            "failed": report.failed,
            "skipped": report.skipped,
            "elapsed_ms": report.elapsed_ms,
            "summary": report.summary,
            "targets": report.targets.iter().map(|t| json!({
                "file": session.relativize(&t.path),
                "classes": t.class_names,
                "hop_distance": t.hop_distance,
                "reason": t.reason,
            })).collect::<Vec<_>>(),
            "tests": report.tests,
        })),
        Ok(Err(join_err)) => bail!("impacted test execution panicked: {join_err}"),
        Err(_) => Ok(json!({
            "file": session.relativize(&path),
            "success": false,
            "timed_out": true,
            "timeout_ms": timeout_ms,
            "impacted_count": 0,
            "total": 0,
            "passed": 0,
            "failed": 0,
            "skipped": 0,
            "summary": format!("Impacted test execution timed out after {timeout_ms}ms"),
            "tests": [],
        })),
    }
}

// ---------------------------------------------------------------------------
// Tool 17c: hyperion_verify_change
// ---------------------------------------------------------------------------

async fn tool_verify_change(session: &mut McpSession, args: &Value) -> Result<Value> {
    let started = std::time::Instant::now();
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(file) = arg_str(args, "file") {
        paths.push(session.resolve_path(file)?);
    }
    if let Some(arr) = args.get("files").and_then(Value::as_array) {
        for item in arr {
            if let Some(file) = item.as_str() {
                paths.push(session.resolve_path(file)?);
            }
        }
    }
    if paths.is_empty() {
        bail!("provide either `file` or `files` for `hyperion_verify_change`");
    }

    let include_security = arg_bool(args, "include_security").unwrap_or(true);
    let run_tests = arg_bool(args, "run_tests").unwrap_or(true);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000)
        .clamp(100, 60_000);

    let workspace_ready = session.wait_ready(true).await?;
    session.refresh_tracked_documents().await?;

    let mut total_errors = 0usize;
    let mut total_warnings = 0usize;
    let mut total_security = 0usize;
    let mut per_file_diags = Vec::with_capacity(paths.len());
    let mut synced_files = Vec::with_capacity(paths.len());

    for path in &paths {
        let synced = session.ensure_document_synced(path).await?;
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

        let mut file_items = Vec::with_capacity(raw_diags.len());
        for diag in raw_diags {
            let sev = diag.severity.unwrap_or(DiagnosticSeverity::ERROR);
            match sev {
                DiagnosticSeverity::ERROR => total_errors += 1,
                DiagnosticSeverity::WARNING => total_warnings += 1,
                _ => {}
            }
            if diag
                .source
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("security"))
            {
                total_security += 1;
            }
            file_items.push(format_diagnostic(&diag));
        }

        per_file_diags.push(json!({
            "file": session.relativize(&synced.path),
            "count": file_items.len(),
            "diagnostics": file_items,
        }));
        synced_files.push((synced.path, synced.text));
    }

    let mut tests_total = 0usize;
    let mut tests_passed = 0usize;
    let mut tests_failed = 0usize;
    let mut tests_skipped = 0usize;
    let mut tests_needs_jvm = 0usize;
    let mut test_reports = Vec::new();
    let mut timed_out = false;

    if run_tests {
        let workspace_root = session.workspace_root()?.to_path_buf();
        let backend = session.backend()?;
        let index = backend.workspace_index();
        let cache = std::sync::Arc::clone(backend.live_tests());
        let project_classpaths = backend.project_classpaths().clone();

        for (file_path, source_text) in synced_files {
            let idx = std::sync::Arc::clone(&index);
            let live_cache = std::sync::Arc::clone(&cache);
            let cp = project_classpaths.clone();
            let root = workspace_root.clone();
            let fp = file_path.clone();
            let handle = tokio::task::spawn_blocking(move || {
                let open_buffers = std::collections::HashMap::new();
                crate::live_test::run_impacted_tests(
                    &idx,
                    &live_cache,
                    &fp,
                    &source_text,
                    Some(&root),
                    &cp,
                    &open_buffers,
                    crate::live_test::DEFAULT_IMPACT_MAX_DEPTH,
                    crate::live_test::DEFAULT_IMPACT_MAX_FILES,
                )
            });
            match tokio::time::timeout(Duration::from_millis(timeout_ms), handle).await {
                Ok(Ok(report)) => {
                    tests_total += report.total;
                    tests_passed += report.passed;
                    tests_failed += report.failed;
                    tests_skipped += report.skipped;
                    tests_needs_jvm += report.needs_jvm;
                    test_reports.push(report.to_json());
                }
                Ok(Err(join_err)) => bail!("impacted test run panicked: {join_err}"),
                Err(_) => {
                    timed_out = true;
                    break;
                }
            }
        }
    }

    let runtime_info = session.debug.active_runtime_info_summary().await;
    let runtime_deadlocks = runtime_info
        .as_ref()
        .and_then(|r| r.get("deadlocks"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let verified = total_errors == 0
        && tests_failed == 0
        && total_security == 0
        && runtime_deadlocks == 0
        && !timed_out;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let runtime_suffix = if let Some(ref rt) = runtime_info {
        let loaded = rt
            .get("totalLoadedClasses")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if runtime_deadlocks > 0 {
            format!(" · JVM {loaded} classes · {runtime_deadlocks} deadlock(s)")
        } else {
            format!(" · JVM live ({loaded} classes)")
        }
    } else {
        String::new()
    };
    let proof_badge = if verified {
        if tests_total == 0 && tests_needs_jvm > 0 {
            format!(
                "✓ Verified (static) · 0 errors · {tests_needs_jvm} impacted test(s) need JVM · 0 security{runtime_suffix} ({elapsed_ms}ms)"
            )
        } else if tests_needs_jvm > 0 {
            format!(
                "✓ Verified · 0 errors · {tests_passed}/{tests_total} tests ({tests_needs_jvm} need JVM) · 0 security{runtime_suffix} ({elapsed_ms}ms)"
            )
        } else {
            format!(
                "✓ Verified · 0 errors · {tests_passed}/{tests_total} tests · 0 security{runtime_suffix} ({elapsed_ms}ms)"
            )
        }
    } else if timed_out {
        format!("✗ Timed out · {total_errors} error(s) · {tests_failed} test failure(s){runtime_suffix} ({elapsed_ms}ms)")
    } else {
        format!(
            "✗ Failed · {total_errors} error(s) · {tests_failed} test failure(s) · {total_security} security{runtime_suffix} ({elapsed_ms}ms)"
        )
    };

    Ok(json!({
        "verified": verified,
        "proof_badge": proof_badge,
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "files": paths.iter().map(|p| session.relativize(p)).collect::<Vec<_>>(),
        "diagnostics": {
            "errors": total_errors,
            "warnings": total_warnings,
            "per_file": per_file_diags,
        },
        "security": {
            "enabled": include_security,
            "findings": total_security,
        },
        "tests": {
            "enabled": run_tests,
            "total": tests_total,
            "passed": tests_passed,
            "failed": tests_failed,
            "skipped": tests_skipped,
            "needs_jvm": tests_needs_jvm,
            "reports": test_reports,
        },
        "runtime": runtime_info,
    }))
}

// ---------------------------------------------------------------------------
// Tool 18: hyperion_change_signature
// ---------------------------------------------------------------------------

async fn tool_change_signature(session: &mut McpSession, args: &Value) -> Result<Value> {
    let (path, position) = require_file_position(session, args)?;
    let apply = arg_bool(args, "apply").unwrap_or(false);
    let change = crate::code_actions::refactoring::parse_signature_change_from_json(args)
        .map_err(|err| anyhow!("{err}"))?;

    let _ = session.wait_ready(true).await?;
    session.refresh_tracked_documents().await?;
    let synced = session.ensure_document_synced(&path).await?;

    let outcome = session
        .backend()?
        .compute_change_signature(&synced.uri, synced.file_id, synced.text, position, change)
        .await
        .map_err(|err| anyhow!("{err}"))?;

    let preview = summarize_workspace_edit(session, &outcome.workspace_edit);
    if apply {
        let summary = session
            .apply_workspace_edit(&outcome.workspace_edit)
            .await?;
        Ok(json!({
            "applied": true,
            "old_signature": outcome.old_signature,
            "new_signature": outcome.new_signature,
            "call_sites_updated": outcome.call_sites_updated,
            "edit_count": outcome.edit_count,
            "summary": summary,
            "preview": preview
        }))
    } else {
        Ok(json!({
            "applied": false,
            "old_signature": outcome.old_signature,
            "new_signature": outcome.new_signature,
            "call_sites_updated": outcome.call_sites_updated,
            "edit_count": outcome.edit_count,
            "preview": preview
        }))
    }
}

fn message_type_label(ty: MessageType) -> &'static str {
    if ty == MessageType::ERROR {
        "error"
    } else if ty == MessageType::WARNING {
        "warning"
    } else if ty == MessageType::INFO {
        "info"
    } else {
        "log"
    }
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
