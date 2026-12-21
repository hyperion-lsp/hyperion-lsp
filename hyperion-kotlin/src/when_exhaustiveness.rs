// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Exhaustiveness checking for Kotlin when expressions on sealed classes
//!
//! # Overview
//!
//! When a `when` expression is used on a sealed class/interface, Kotlin requires
//! that all subclasses are covered by branches. This module implements checking
//! for that requirement.
//!
//! # Example
//!
//! ```kotlin
//! sealed class Result {
//!     data class Success(val data: String) : Result()
//!     data class Error(val msg: String) : Result()
//! }
//!
//! fun handle(r: Result) = when (r) {
//!     is Result.Success -> "ok"
//!     is Result.Error -> "fail"
//!     // No else needed - exhaustive!
//! }
//! ```
//!
//! If a branch is missing, this module will report the missing subclasses.

use crate::{SyntaxKind, SyntaxNode};
use rowan::{NodeOrToken, TextRange};
use std::collections::HashSet;

/// Result of checking a when expression for exhaustiveness
#[derive(Debug, Clone)]
pub struct ExhaustivenessCheckResult {
    /// The range of the when expression
    pub when_range: TextRange,
    /// Whether the when expression is exhaustive
    pub is_exhaustive: bool,
    /// The sealed type being matched (if known)
    pub sealed_type: Option<String>,
    /// Missing subclasses (empty if exhaustive)
    pub missing_branches: Vec<String>,
    /// Whether an else branch is present
    pub has_else_branch: bool,
}

/// Extract information about a when expression for exhaustiveness checking
///
/// This extracts:
/// 1. The subject expression (what's being matched)
/// 2. The covered branches (is Type checks)
/// 3. Whether there's an else branch
pub struct WhenExpressionInfo {
    /// The range of the when expression
    pub range: TextRange,
    /// The subject variable name (if simple identifier)
    pub subject_name: Option<String>,
    /// Type checks covered by branches (from "is Type" patterns)
    pub covered_types: HashSet<String>,
    /// Whether there's an else branch (makes it automatically exhaustive)
    pub has_else_branch: bool,
}

/// Extract when expression info from a WHEN_EXPR node
pub fn extract_when_info(when_node: &SyntaxNode) -> Option<WhenExpressionInfo> {
    if when_node.kind() != SyntaxKind::WHEN_EXPR {
        return None;
    }

    let range = when_node.text_range();
    let mut subject_name = None;
    let mut covered_types = HashSet::new();
    let mut has_else_branch = false;
    let mut in_subject = false;

    // Find subject
    for child in when_node.children_with_tokens() {
        if let NodeOrToken::Token(token) = child {
            match token.kind() {
                SyntaxKind::L_PAREN => in_subject = true,
                SyntaxKind::R_PAREN => in_subject = false,
                SyntaxKind::IDENT if in_subject && subject_name.is_none() => {
                    subject_name = Some(token.text().to_string());
                }
                _ => {}
            }
        }
    }

    // Scan tokens directly inside the top-level `when { ... }` body (brace_depth == 1)
    // so parser quirks with WHEN_ENTRY boundaries are handled reliably while nested
    // blocks (e.g. an `if ... else` inside a branch body) never pollute the branches.
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut on_condition_side = true;
    let mut path_parts: Vec<String> = Vec::new();
    let mut saw_non_path_cond_token = false;

    let flush_pattern =
        |parts: &mut Vec<String>, non_path: &mut bool, covered: &mut HashSet<String>| {
            if !*non_path && !parts.is_empty() {
                covered.insert(parts.join("."));
            }
            parts.clear();
            *non_path = false;
        };

    for token_or_node in when_node.descendants_with_tokens() {
        let NodeOrToken::Token(token) = token_or_node else {
            continue;
        };

        if brace_depth == 0 {
            if token.kind() == SyntaxKind::L_BRACE {
                brace_depth = 1;
                on_condition_side = true;
            }
            continue;
        }

        match token.kind() {
            SyntaxKind::L_BRACE => {
                brace_depth += 1;
                continue;
            }
            SyntaxKind::R_BRACE => {
                if brace_depth == 1 {
                    if on_condition_side {
                        flush_pattern(
                            &mut path_parts,
                            &mut saw_non_path_cond_token,
                            &mut covered_types,
                        );
                    }
                    break;
                }
                brace_depth -= 1;
                // Closing a block body at depth 1 ends the branch body.
                if brace_depth == 1 && !on_condition_side {
                    on_condition_side = true;
                }
                continue;
            }
            _ if brace_depth > 1 => continue,
            SyntaxKind::L_PAREN => {
                paren_depth += 1;
                if on_condition_side {
                    saw_non_path_cond_token = true;
                }
                continue;
            }
            SyntaxKind::R_PAREN => {
                paren_depth = paren_depth.saturating_sub(1);
                continue;
            }
            _ if paren_depth > 0 => continue,
            SyntaxKind::WHITESPACE => {
                // A newline (or semicolon) after a non-block branch expression starts
                // the next branch condition.
                if !on_condition_side && token.text().contains('\n') {
                    on_condition_side = true;
                    path_parts.clear();
                    saw_non_path_cond_token = false;
                }
                continue;
            }
            SyntaxKind::SEMICOLON => {
                if !on_condition_side {
                    on_condition_side = true;
                    path_parts.clear();
                    saw_non_path_cond_token = false;
                }
                continue;
            }
            SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT => continue,
            _ => {}
        }

        if !on_condition_side {
            continue;
        }

        match token.kind() {
            SyntaxKind::ELSE_KW => {
                flush_pattern(
                    &mut path_parts,
                    &mut saw_non_path_cond_token,
                    &mut covered_types,
                );
                has_else_branch = true;
            }
            SyntaxKind::IS_KW => {
                flush_pattern(
                    &mut path_parts,
                    &mut saw_non_path_cond_token,
                    &mut covered_types,
                );
            }
            SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT => {
                path_parts.push(token.text().trim_matches('`').to_string());
            }
            SyntaxKind::DOT => {
                // Keep collecting qualified names like `Result.Success` or `Color.RED`.
            }
            SyntaxKind::COMMA => {
                // Multiple conditions on one branch: `is A, is B -> ...` or `RED, GREEN -> ...`.
                flush_pattern(
                    &mut path_parts,
                    &mut saw_non_path_cond_token,
                    &mut covered_types,
                );
            }
            SyntaxKind::ARROW => {
                flush_pattern(
                    &mut path_parts,
                    &mut saw_non_path_cond_token,
                    &mut covered_types,
                );
                on_condition_side = false;
            }
            SyntaxKind::L_ANGLE
            | SyntaxKind::R_ANGLE
            | SyntaxKind::LT
            | SyntaxKind::GT
            | SyntaxKind::STAR => {
                // Generic type arguments like `is Result.Success<*>` don't invalidate the path.
            }
            _ => {
                saw_non_path_cond_token = true;
            }
        }
    }

    Some(WhenExpressionInfo {
        range,
        subject_name,
        covered_types,
        has_else_branch,
    })
}

/// Check exhaustiveness of a when expression against sealed class subclasses
///
/// # Arguments
/// * `when_info` - Information extracted from the when expression
/// * `sealed_subclasses` - All subclasses of the sealed type
/// * `sealed_type_simple_name` - Simple name of the sealed type (for qualified name matching)
///
/// # Returns
/// The check result indicating whether the expression is exhaustive
pub fn check_exhaustiveness(
    when_info: &WhenExpressionInfo,
    sealed_subclasses: &[String],
    sealed_type_simple_name: &str,
) -> ExhaustivenessCheckResult {
    check_exhaustiveness_with_nested(when_info, sealed_subclasses, sealed_type_simple_name, &|_| {
        Vec::new()
    })
}

/// Like [`check_exhaustiveness`], for hierarchies with more than one level.
///
/// `nested_subclasses` maps a subclass (as it appears in `sealed_subclasses` or in an earlier
/// answer) to the subclasses or enum entries it is itself made of, or to nothing when it is a
/// plain class. A subclass that no branch names is still covered when every one of those is
/// covered, so a `when` over leaves of an intermediate sealed type needs no branch for the
/// intermediate type (Kotlin spec, "Exhaustive when expressions"). Missing branches are reported
/// as the uncovered leaves.
pub fn check_exhaustiveness_with_nested(
    when_info: &WhenExpressionInfo,
    sealed_subclasses: &[String],
    sealed_type_simple_name: &str,
    nested_subclasses: &dyn Fn(&str) -> Vec<String>,
) -> ExhaustivenessCheckResult {
    // If there's an else branch, it's always exhaustive
    if when_info.has_else_branch {
        return ExhaustivenessCheckResult {
            when_range: when_info.range,
            is_exhaustive: true,
            sealed_type: Some(sealed_type_simple_name.to_string()),
            missing_branches: vec![],
            has_else_branch: true,
        };
    }

    let mut missing = Vec::new();
    let mut visiting = Vec::new();
    for subclass_fqn in sealed_subclasses {
        collect_missing(
            when_info,
            subclass_fqn,
            sealed_type_simple_name,
            nested_subclasses,
            &mut visiting,
            &mut missing,
        );
    }

    ExhaustivenessCheckResult {
        when_range: when_info.range,
        is_exhaustive: missing.is_empty(),
        sealed_type: Some(sealed_type_simple_name.to_string()),
        missing_branches: missing,
        has_else_branch: false,
    }
}

/// Appends to `missing` what is left uncovered of `subclass_fqn`: nothing when a branch names it,
/// its uncovered parts when it has subclasses of its own, otherwise the subclass itself.
fn collect_missing(
    when_info: &WhenExpressionInfo,
    subclass_fqn: &str,
    sealed_type_simple_name: &str,
    nested_subclasses: &dyn Fn(&str) -> Vec<String>,
    visiting: &mut Vec<String>,
    missing: &mut Vec<String>,
) {
    // Extract simple name from FQN
    let subclass_simple = subclass_fqn.split('.').next_back().unwrap_or(subclass_fqn);

    // Check various ways the branch might be specified:
    // 1. Just the simple name: "Success"
    // 2. Qualified with parent: "Result.Success"
    // 3. Full FQN: "com.example.Result.Success"
    let is_named = when_info.covered_types.contains(subclass_simple)
        || when_info.covered_types.contains(subclass_fqn)
        || when_info.covered_types.iter().any(|t| {
            // Check for Parent.Child pattern
            t.ends_with(subclass_simple)
                && (t == &format!("{sealed_type_simple_name}.{subclass_simple}")
                    || t.ends_with(&format!(".{subclass_simple}")))
        });
    if is_named {
        return;
    }

    // Guards against a malformed hierarchy that lists a type among its own descendants.
    let children = if visiting.iter().any(|v| v == subclass_fqn) {
        Vec::new()
    } else {
        nested_subclasses(subclass_fqn)
    };
    if children.is_empty() {
        missing.push(subclass_simple.to_string());
        return;
    }

    visiting.push(subclass_fqn.to_string());
    for child in &children {
        collect_missing(
            when_info,
            child,
            sealed_type_simple_name,
            nested_subclasses,
            visiting,
            missing,
        );
    }
    visiting.pop();
}

/// Find all WHEN_EXPR nodes in a syntax tree
pub fn find_when_expressions(root: &SyntaxNode) -> Vec<SyntaxNode> {
    let mut result = Vec::new();
    find_when_expressions_recursive(root, &mut result);
    result
}

fn find_when_expressions_recursive(node: &SyntaxNode, result: &mut Vec<SyntaxNode>) {
    if node.kind() == SyntaxKind::WHEN_EXPR {
        result.push(node.clone());
    }

    for child in node.children() {
        find_when_expressions_recursive(&child, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Lexer, Parser};

    fn parse_and_find_when(source: &str) -> Vec<SyntaxNode> {
        let tokens = Lexer::new(source).collect();
        let (green_node, _errors) = Parser::parse(tokens);
        let root = SyntaxNode::new_root(green_node);
        find_when_expressions(&root)
    }

    #[test]
    fn test_find_when_expressions() {
        let source = r#"
fun handle(r: Result) = when (r) {
    is Success -> "ok"
    is Error -> "fail"
}
"#;
        let when_exprs = parse_and_find_when(source);
        assert_eq!(when_exprs.len(), 1);
    }

    #[test]
    fn test_extract_when_info_with_subject() {
        let source = r#"
fun test(result: Result) {
    when (result) {
        is Success -> println("ok")
        is Error -> println("fail")
    }
}
"#;
        let when_exprs = parse_and_find_when(source);
        assert_eq!(when_exprs.len(), 1);

        let info = extract_when_info(&when_exprs[0]).expect("Should extract info");
        assert_eq!(info.subject_name, Some("result".to_string()));
        assert!(info.covered_types.contains("Success"), "Missing Success");
        assert!(info.covered_types.contains("Error"), "Missing Error");
        assert!(!info.has_else_branch);
    }

    #[test]
    fn test_extract_when_info_with_else() {
        let source = r#"
fun test(x: Any) {
    when (x) {
        is Success -> println("ok")
        else -> println("default")
    }
}
"#;
        let when_exprs = parse_and_find_when(source);
        assert_eq!(when_exprs.len(), 1);

        let info = extract_when_info(&when_exprs[0]).expect("Should extract info");
        assert!(info.has_else_branch);
    }

    #[test]
    fn test_exhaustiveness_check_complete() {
        let when_info = WhenExpressionInfo {
            range: TextRange::new(0.into(), 100.into()),
            subject_name: Some("result".to_string()),
            covered_types: ["Success", "Error"]
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            has_else_branch: false,
        };

        let sealed_subclasses = vec![
            "com.example.Result.Success".to_string(),
            "com.example.Result.Error".to_string(),
        ];

        let result = check_exhaustiveness(&when_info, &sealed_subclasses, "Result");
        assert!(result.is_exhaustive);
        assert!(result.missing_branches.is_empty());
    }

    #[test]
    fn test_exhaustiveness_check_incomplete() {
        let when_info = WhenExpressionInfo {
            range: TextRange::new(0.into(), 100.into()),
            subject_name: Some("result".to_string()),
            covered_types: std::iter::once("Success".to_string()).collect(),
            has_else_branch: false,
        };

        let sealed_subclasses = vec![
            "com.example.Result.Success".to_string(),
            "com.example.Result.Error".to_string(),
        ];

        let result = check_exhaustiveness(&when_info, &sealed_subclasses, "Result");
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_branches, vec!["Error"]);
    }

    #[test]
    fn test_exhaustiveness_with_else_is_always_exhaustive() {
        let when_info = WhenExpressionInfo {
            range: TextRange::new(0.into(), 100.into()),
            subject_name: Some("result".to_string()),
            covered_types: HashSet::new(), // No type checks at all
            has_else_branch: true,
        };

        let sealed_subclasses = vec![
            "com.example.Result.Success".to_string(),
            "com.example.Result.Error".to_string(),
        ];

        let result = check_exhaustiveness(&when_info, &sealed_subclasses, "Result");
        assert!(result.is_exhaustive);
        assert!(result.has_else_branch);
    }

    #[test]
    fn test_qualified_type_matching() {
        let when_info = WhenExpressionInfo {
            range: TextRange::new(0.into(), 100.into()),
            subject_name: Some("result".to_string()),
            covered_types: ["Result.Success", "Result.Error"]
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            has_else_branch: false,
        };

        let sealed_subclasses = vec![
            "com.example.Result.Success".to_string(),
            "com.example.Result.Error".to_string(),
        ];

        let result = check_exhaustiveness(&when_info, &sealed_subclasses, "Result");
        assert!(result.is_exhaustive);
    }

    fn info_covering(types: &[&str]) -> WhenExpressionInfo {
        WhenExpressionInfo {
            range: TextRange::new(0.into(), 100.into()),
            subject_name: Some("e".to_string()),
            covered_types: types.iter().map(ToString::to_string).collect(),
            has_else_branch: false,
        }
    }

    /// `Expr` is made of `Num` and the sealed `Neg`, which is made of `A` and `B`.
    fn expr_children(name: &str) -> Vec<String> {
        match name {
            "Neg" => vec!["A".to_string(), "B".to_string()],
            _ => Vec::new(),
        }
    }

    #[test]
    fn leaves_of_an_intermediate_sealed_type_cover_it() {
        let direct = vec!["Num".to_string(), "Neg".to_string()];
        let result = check_exhaustiveness_with_nested(
            &info_covering(&["Expr.Num", "Expr.Neg.A", "Expr.Neg.B"]),
            &direct,
            "Expr",
            &expr_children,
        );
        assert!(result.is_exhaustive, "{:?}", result.missing_branches);
    }

    #[test]
    fn a_missing_leaf_of_an_intermediate_type_is_reported_as_that_leaf() {
        let direct = vec!["Num".to_string(), "Neg".to_string()];
        let result = check_exhaustiveness_with_nested(
            &info_covering(&["Expr.Num", "Expr.Neg.A"]),
            &direct,
            "Expr",
            &expr_children,
        );
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_branches, vec!["B"]);
    }

    #[test]
    fn naming_the_intermediate_type_still_covers_it() {
        let direct = vec!["Num".to_string(), "Neg".to_string()];
        let result = check_exhaustiveness_with_nested(
            &info_covering(&["Num", "Neg"]),
            &direct,
            "Expr",
            &expr_children,
        );
        assert!(result.is_exhaustive);
    }

    #[test]
    fn a_hierarchy_that_lists_a_type_among_its_own_descendants_terminates() {
        let direct = vec!["X".to_string()];
        let result = check_exhaustiveness_with_nested(
            &info_covering(&[]),
            &direct,
            "R",
            &|name| vec![if name == "X" { "Y" } else { "X" }.to_string()],
        );
        assert!(!result.is_exhaustive);
    }
}
