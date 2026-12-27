// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Source-level method return-taint summarizer for inner classes and workspace helper classes.
//!
//! Runs the intraprocedural flow- and constant-sensitive visitor in return-capture mode on
//! non-void methods to compute exact [`MethodSummary`] entries (`AlwaysClean`, `AlwaysTainted`,
//! `PropagatesArg`, `CombinesArgs`).

use crate::anchor::LineTable;
use crate::finding::Location;
use crate::method_summaries::{MethodSummary, SummaryMap, SummaryScope, TaintBehavior};
use crate::taint::{TaintState, TrustLevel, VulnTypes};
use hyperion_parser::syntax::{AstNode, MethodDecl, SourceFile, SyntaxKind, SyntaxNode, TypeDecl};
use hyperion_parser::{Lexer, Parser};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::utilities::{is_expr_kind, SecurityScanner};
use super::visitor::SecurityVisitor;

const MAX_SUMMARIZED_PARAMS: usize = 6;

/// Extract simple class name from a `CLASS_DECL` node.
pub(super) fn extract_class_name(class_node: &SyntaxNode) -> Option<String> {
    let mut seen_class_kw = false;
    for elem in class_node.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if tok.kind() == SyntaxKind::CLASS_KW {
                seen_class_kw = true;
            } else if seen_class_kw && tok.kind() == SyntaxKind::IDENT {
                return Some(tok.text().to_string());
            }
        }
    }
    None
}

/// Extract `(field_name, simple_type_name)` pairs from `FIELD_DECL` children of a class.
fn extract_field_types(class_node: &SyntaxNode) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for child in class_node.children() {
        if child.kind() != SyntaxKind::FIELD_DECL {
            continue;
        }
        let type_name = child
            .children()
            .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)
            .and_then(|ct| super::utilities::simple_class_type_name(&ct));
        let Some(ty) = type_name else {
            continue;
        };

        // Field variable names appear as IDENT tokens after the type and before `=` / `;`
        let mut past_type = false;
        for elem in child.children_with_tokens() {
            if let Some(n) = elem.as_node() {
                if matches!(
                    n.kind(),
                    SyntaxKind::CLASS_TYPE | SyntaxKind::ARRAY_TYPE | SyntaxKind::PRIMITIVE_TYPE
                ) {
                    past_type = true;
                }
            } else if let Some(tok) = elem.as_token() {
                if tok.kind() == SyntaxKind::EQ || tok.kind() == SyntaxKind::SEMICOLON {
                    break;
                }
                if past_type && tok.kind() == SyntaxKind::IDENT {
                    out.push((tok.text().to_string(), ty.clone()));
                }
            }
        }
    }
    out
}

/// Check if a method declaration has `void` return type.
fn is_void_method(method_node: &SyntaxNode) -> bool {
    for elem in method_node.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if tok.kind() == SyntaxKind::VOID_KW {
                return true;
            }
        } else if let Some(n) = elem.as_node() {
            if n.kind() == SyntaxKind::PRIMITIVE_TYPE
                && n.children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .any(|t| t.kind() == SyntaxKind::VOID_KW)
            {
                return true;
            }
            if n.kind() == SyntaxKind::PARAM_LIST || n.kind() == SyntaxKind::BLOCK_STMT {
                break;
            }
        }
    }
    false
}

/// Extract `(param_name, Option<param_type>)` pairs from a `METHOD_DECL`.
fn extract_method_params(method_node: &SyntaxNode) -> Vec<(String, Option<String>)> {
    let mut params = Vec::new();
    let Some(param_list) = method_node
        .children()
        .find(|c| c.kind() == SyntaxKind::PARAM_LIST)
    else {
        return params;
    };

    for param in param_list.children() {
        if param.kind() != SyntaxKind::PARAM {
            continue;
        }
        let param_type = param
            .children()
            .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)
            .and_then(|ct| super::utilities::simple_class_type_name(&ct));
        let param_name = param
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .filter(|t| t.kind() == SyntaxKind::IDENT || t.kind() == SyntaxKind::TO_KW)
            .last()
            .map(|t| t.text().to_string());
        if let Some(name) = param_name {
            params.push((name, param_type));
        }
    }
    params
}

fn is_framework_context_type(ty: Option<&str>) -> bool {
    matches!(
        ty,
        Some(
            "HttpServletRequest"
                | "HttpServletResponse"
                | "ServletRequest"
                | "ServletResponse"
                | "HttpSession"
                | "ServletContext"
                | "FilterChain"
        )
    )
}

fn has_value_return(body: &SyntaxNode) -> bool {
    body.descendants().any(|n| {
        n.kind() == SyntaxKind::RETURN_STMT && n.children().any(|c| is_expr_kind(c.kind()))
    })
}

#[derive(Debug, Clone, Copy)]
struct ProbeReturn {
    sanitized_for: VulnTypes,
    derived_trust: bool,
}

/// Probe a single method body with an optional tainted parameter index and return taint
/// metadata (`sanitized_for`, `derived_trust`) if any reachable `return` statement produces
/// tainted data.
#[allow(clippy::too_many_arguments)]
fn probe_method_returns_tainted(
    scanner: &SecurityScanner,
    source: &str,
    file: &Path,
    lines: &LineTable<'_>,
    body: &SyntaxNode,
    field_types: &[(String, String)],
    params: &[(String, Option<String>)],
    tainted_param_idx: Option<usize>,
    seed_summaries: &SummaryScope,
) -> Option<ProbeReturn> {
    let mut visitor = SecurityVisitor::new_for_summary_probe(
        scanner,
        source,
        file.to_path_buf(),
        lines.clone(),
        seed_summaries.clone(),
    );

    for (field_name, field_type) in field_types {
        visitor
            .taint_tracker
            .set_var_type(field_name.clone(), field_type.clone());
    }

    for (idx, (param_name, param_type)) in params.iter().enumerate() {
        visitor.current_locals.insert(param_name.clone());
        if let Some(ty) = param_type {
            visitor
                .taint_tracker
                .set_var_type(param_name.clone(), ty.clone());
        }
        if tainted_param_idx == Some(idx) {
            let synthetic_loc = Location {
                file: file.to_path_buf(),
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 1,
            };
            visitor.taint_tracker.mark_tainted(
                param_name.clone(),
                TaintState::tainted_with_trust(
                    format!("parameter:{param_name}"),
                    synthetic_loc,
                    param_name.clone(),
                    VulnTypes::all_vulns(),
                    TrustLevel::Untrusted,
                ),
            );
        }
    }

    visitor.visit_block(body);

    let returns = visitor.capture_return_taints.as_ref()?;
    let tainted_returns: Vec<&TaintState> = returns
        .iter()
        .filter_map(|r| r.as_ref())
        .filter(|t| t.is_tainted())
        .collect();
    if tainted_returns.is_empty() {
        return None;
    }

    let all = VulnTypes::all_vulns();
    let mut sanitized_for = all;
    let mut all_derived = true;
    for t in tainted_returns {
        sanitized_for &= all & !t.dangerous_for();
        if t.trust_level() != Some(TrustLevel::Derived) {
            all_derived = false;
        }
    }

    Some(ProbeReturn {
        sanitized_for,
        derived_trust: all_derived,
    })
}

/// Compute exact return-taint summaries for all non-void methods of a single class
/// (without recursing into nested classes).
fn summarize_single_class(
    scanner: &SecurityScanner,
    source: &str,
    file: &Path,
    lines: &LineTable<'_>,
    class_node: &SyntaxNode,
    seed_summaries: &SummaryScope,
) -> Vec<(String, MethodSummary)> {
    let Some(class_name) = extract_class_name(class_node) else {
        return Vec::new();
    };
    let field_types = extract_field_types(class_node);
    let mut local_seed = seed_summaries.clone();
    let mut results = Vec::new();

    for child in class_node.children() {
        let Some(method) = MethodDecl::cast(child.clone()) else {
            continue;
        };
        if is_void_method(&child) {
            continue;
        }
        let Some(method_name) = method.name().map(|t| t.text().to_string()) else {
            continue;
        };
        let Some(body) = child
            .children()
            .find(|c| c.kind() == SyntaxKind::BLOCK_STMT)
        else {
            continue;
        };
        if !has_value_return(&body) {
            continue;
        }
        let params = extract_method_params(&child);
        if params.len() > MAX_SUMMARIZED_PARAMS {
            continue;
        }

        // Probe 0: clean arguments (detects methods that read from sources directly, e.g. request.getParameter)
        let always_probe = probe_method_returns_tainted(
            scanner,
            source,
            file,
            lines,
            &body,
            &field_types,
            &params,
            None,
            &local_seed,
        );

        let (behavior, sanitized_for, derived_trust) = if let Some(probe) = always_probe {
            (
                TaintBehavior::AlwaysTainted,
                probe.sanitized_for,
                probe.derived_trust,
            )
        } else {
            let mut propagating_args = Vec::new();
            let mut combined_sanitized = VulnTypes::all_vulns();
            let mut all_derived = true;
            for (idx, (_, param_ty)) in params.iter().enumerate() {
                if is_framework_context_type(param_ty.as_deref()) {
                    continue;
                }
                if let Some(probe) = probe_method_returns_tainted(
                    scanner,
                    source,
                    file,
                    lines,
                    &body,
                    &field_types,
                    &params,
                    Some(idx),
                    &local_seed,
                ) {
                    propagating_args.push(idx);
                    combined_sanitized &= probe.sanitized_for;
                    if !probe.derived_trust {
                        all_derived = false;
                    }
                }
            }
            match propagating_args.len() {
                0 => (TaintBehavior::AlwaysClean, VulnTypes::empty(), false),
                1 => (
                    TaintBehavior::PropagatesArg {
                        arg_index: propagating_args[0],
                    },
                    combined_sanitized,
                    all_derived,
                ),
                _ => (
                    TaintBehavior::CombinesArgs {
                        arg_indices: propagating_args,
                    },
                    combined_sanitized,
                    all_derived,
                ),
            }
        };

        let summary = MethodSummary {
            method_name: method_name.clone(),
            class_name: Some(class_name.clone()),
            taint_behavior: behavior,
            exact: true,
            sanitized_for,
            derived_trust,
        };
        local_seed.insert(class_name.clone(), summary.clone());
        results.push((class_name.clone(), summary));
    }

    results
}

/// Summarize all nested classes (bottom-up) and the enclosing class itself.
/// Used per-file right before Pass 2 so inner helper classes (e.g. `new Test().doSomething(...)`)
/// have exact summaries without colliding across files.
pub(super) fn summarize_class_and_nested(
    scanner: &SecurityScanner,
    source: &str,
    file: &Path,
    lines: &LineTable<'_>,
    class_node: &SyntaxNode,
    base_summaries: &SummaryScope,
) -> Vec<(String, MethodSummary)> {
    let mut accumulated = base_summaries.clone();
    let mut out = Vec::new();

    // Summarize nested classes first (bottom-up)
    for child in class_node.children() {
        if child.kind() == SyntaxKind::CLASS_DECL {
            let nested =
                summarize_class_and_nested(scanner, source, file, lines, &child, &accumulated);
            for (cls, sum) in nested {
                accumulated.insert(cls.clone(), sum.clone());
                out.push((cls, sum));
            }
        }
    }

    // Summarize this class's own non-void methods
    let own = summarize_single_class(scanner, source, file, lines, class_node, &accumulated);
    out.extend(own);
    out
}

/// Summarize top-level non-void helper classes across a workspace directory in parallel.
///
/// Only top-level classes whose simple name is unique across the scanned files are registered,
/// avoiding cross-file name collisions. Inner/nested classes are summarized per-file instead.
pub(super) fn summarize_workspace_top_level_classes(
    scanner: &SecurityScanner,
    files: &[PathBuf],
) -> SummaryMap {
    let java_files: Vec<&PathBuf> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "java"))
        .collect();

    let seed = scanner.workspace_summary_scope();
    let per_file: Vec<Vec<(String, MethodSummary)>> = java_files
        .par_iter()
        .filter_map(|path| {
            let source = std::fs::read_to_string(path).ok()?;
            // Fast pre-filter: skip files without any `return ` statement (e.g., pure void servlets)
            if !source.contains("return ") {
                return None;
            }
            let tokens: Vec<_> = Lexer::new(&source).collect();
            let (green, _errors) = Parser::parse(tokens);
            let root = SyntaxNode::new_root(green);
            let source_file = SourceFile::cast(root)?;

            let lines = LineTable::new(&source);
            let mut file_summaries = Vec::new();
            for type_decl in source_file.types() {
                if let TypeDecl::Class(class_decl) = type_decl {
                    // Only summarize top-level classes here; nested classes are summarized per-file
                    let sums = summarize_single_class(
                        scanner,
                        &source,
                        path,
                        &lines,
                        class_decl.syntax(),
                        &seed,
                    );
                    file_summaries.extend(sums);
                }
            }
            if file_summaries.is_empty() {
                None
            } else {
                Some(file_summaries)
            }
        })
        .collect();

    // Detect ambiguous top-level class names across multiple files and exclude collisions
    let mut class_file_counts: HashMap<String, usize> = HashMap::new();
    for entries in &per_file {
        let unique_classes: HashSet<&str> = entries.iter().map(|(c, _)| c.as_str()).collect();
        for cls in unique_classes {
            *class_file_counts.entry(cls.to_string()).or_insert(0) += 1;
        }
    }

    let mut out = SummaryMap::new();
    for entries in per_file {
        for (cls, summary) in entries {
            if class_file_counts.get(&cls).copied().unwrap_or(0) == 1 {
                out.insert((cls, summary.method_name.clone()), summary);
            }
        }
    }
    out
}
