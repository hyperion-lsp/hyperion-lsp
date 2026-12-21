// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Modern Java structural rewrite refactorings (`refactor.rewrite`).
//!
//! Cursor-driven, CST-based Java 21 code actions:
//! - Convert expression lambda <-> block lambda
//! - Convert `switch` statement <-> Java 21 `switch` expression
//! - Convert ternary `cond ? a : b` <-> `if / else`
//! - Invert `if` condition (with smart relational / unary negation)

use std::collections::HashMap;
use std::fmt::Write as _;

use hyperion_parser::syntax::{
    AstNode, CaseClause, Expr, IfStmt, LambdaExpr, Stmt, SwitchExpr, SwitchStmt, TernaryExpr,
};
use hyperion_parser::{SyntaxKind, SyntaxNode, SyntaxToken};
use rowan::{NodeOrToken, TextRange, TextSize};
use tower_lsp::lsp_types::{CodeAction, CodeActionKind, Range, TextEdit, Url, WorkspaceEdit};

use crate::navigation_util::{offset_to_position, position_to_offset};

/// Compute Java modern rewrite refactorings available at `range.start`.
pub(crate) fn java_rewrite_actions(range: &Range, uri: &Url, source_text: &str) -> Vec<CodeAction> {
    let Ok(offset) = position_to_offset(source_text, range.start) else {
        return Vec::new();
    };
    let tokens = hyperion_parser::lexer::Lexer::new(source_text).collect();
    let (green, errors) = hyperion_parser::parser::Parser::parse(tokens);
    if !errors.is_empty() {
        return Vec::new();
    }
    let root = SyntaxNode::new_root(green);
    let Some(token) = token_at_cursor(&root, TextSize::from(offset)) else {
        return Vec::new();
    };

    let mut actions = Vec::new();

    if let Some(action) = lambda_conversion_action(&token, uri, source_text) {
        actions.push(action);
    }
    if let Some(action) = switch_stmt_to_expr_action(&token, uri, source_text) {
        actions.push(action);
    }
    if let Some(action) = switch_expr_to_stmt_action(&token, uri, source_text) {
        actions.push(action);
    }
    if let Some(action) = ternary_to_if_action(&token, uri, source_text) {
        actions.push(action);
    }
    if let Some(action) = if_to_ternary_action(&token, uri, source_text) {
        actions.push(action);
    }
    if let Some(action) = invert_if_action(&token, uri, source_text) {
        actions.push(action);
    }

    actions
}

fn token_at_cursor(root: &SyntaxNode, offset: TextSize) -> Option<SyntaxToken> {
    match root.token_at_offset(offset) {
        rowan::TokenAtOffset::None => None,
        rowan::TokenAtOffset::Single(t) => Some(t),
        rowan::TokenAtOffset::Between(left, right) => {
            if right.kind().is_trivia() {
                Some(left)
            } else {
                Some(right)
            }
        }
    }
}

fn rewrite_action(
    uri: &Url,
    title: impl Into<String>,
    source_text: &str,
    replace_range: TextRange,
    new_text: String,
) -> CodeAction {
    let start = offset_to_position(source_text, usize::from(replace_range.start()));
    let end = offset_to_position(source_text, usize::from(replace_range.end()));
    let mut changes = HashMap::new();
    changes.insert(
        uri.clone(),
        vec![TextEdit {
            range: Range::new(start, end),
            new_text,
        }],
    );
    CodeAction {
        title: title.into(),
        kind: Some(CodeActionKind::REFACTOR_REWRITE),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: Some(false),
        disabled: None,
        data: None,
    }
}

fn line_indent_at(source: &str, offset: usize) -> String {
    let line_start = source[..offset].rfind('\n').map_or(0, |pos| pos + 1);
    source[line_start..offset]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn trimmed_node_text(node: &SyntaxNode) -> String {
    node.text().to_string().trim().to_owned()
}

fn node_contains_comment(node: &SyntaxNode) -> bool {
    node.descendants_with_tokens().any(|el| {
        matches!(
            el,
            NodeOrToken::Token(tok)
                if matches!(tok.kind(), SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT)
        )
    })
}

// ---------------------------------------------------------------------------
// 1. Expression lambda <-> Block lambda
// ---------------------------------------------------------------------------

fn lambda_conversion_action(
    token: &SyntaxToken,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let lambda = token.parent_ancestors().find_map(LambdaExpr::cast)?;
    let syntax = lambda.syntax();
    let arrow = syntax
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == SyntaxKind::ARROW)?;

    let body_node = syntax
        .children()
        .find(|child| child.text_range().start() >= arrow.text_range().end())?;

    if body_node.kind() == SyntaxKind::BLOCK_STMT {
        // Block lambda -> Expression lambda (only for single-statement blocks without comments).
        if node_contains_comment(&body_node) {
            return None;
        }
        let stmts: Vec<SyntaxNode> = body_node
            .children()
            .filter(|c| Stmt::cast(c.clone()).is_some())
            .collect();
        let [only_stmt] = stmts.as_slice() else {
            return None;
        };
        let expr_text = match only_stmt.kind() {
            SyntaxKind::RETURN_STMT => {
                let expr = only_stmt.children().find_map(Expr::cast)?;
                trimmed_node_text(expr.syntax())
            }
            SyntaxKind::EXPR_STMT => {
                let expr = only_stmt.children().find_map(Expr::cast)?;
                trimmed_node_text(expr.syntax())
            }
            _ => return None,
        };
        return Some(rewrite_action(
            uri,
            "Convert to expression lambda",
            source_text,
            body_node.text_range(),
            expr_text,
        ));
    }

    // Expression lambda -> Block lambda
    let expr_text = trimmed_node_text(&body_node);
    if expr_text.is_empty() {
        return None;
    }
    let indent = line_indent_at(source_text, usize::from(syntax.text_range().start()));
    let inner_indent = format!("{indent}    ");
    let stmt_line = if lambda_context_is_void(syntax, &body_node) {
        format!("{inner_indent}{expr_text};")
    } else {
        format!("{inner_indent}return {expr_text};")
    };
    let replacement = format!("{{\n{stmt_line}\n{indent}}}");
    Some(rewrite_action(
        uri,
        "Convert to block lambda",
        source_text,
        body_node.text_range(),
        replacement,
    ))
}

fn lambda_context_is_void(lambda_node: &SyntaxNode, body_node: &SyntaxNode) -> bool {
    // `System.out.println(...)` / `System.err.printf(...)` are always void.
    let body_text = trimmed_node_text(body_node);
    if body_text.starts_with("System.out.print") || body_text.starts_with("System.err.print") {
        return true;
    }

    let Some(parent) = lambda_node.parent() else {
        return false;
    };
    if parent.kind() == SyntaxKind::ARG_LIST {
        if let Some(call) = parent.parent() {
            if call.kind() == SyntaxKind::METHOD_CALL_EXPR {
                let callee = call
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .find(|t| t.kind().is_identifier())
                    .map(|t| t.text().to_owned());
                if matches!(
                    callee.as_deref(),
                    Some("forEach" | "forEachOrdered" | "ifPresent" | "peek" | "execute")
                ) {
                    return true;
                }
            }
        }
    }
    if parent.kind() == SyntaxKind::LOCAL_VAR_DECL {
        let decl_text = parent.text().to_string();
        let head = decl_text.split('=').next().unwrap_or("");
        if head.contains("Runnable")
            || head.contains("Consumer")
            || head.contains("BiConsumer")
            || head.contains("IntConsumer")
            || head.contains("LongConsumer")
            || head.contains("DoubleConsumer")
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 2. Switch statement <-> Java 21 switch expression
// ---------------------------------------------------------------------------

enum SwitchGroupKind {
    Return,
    Assign(String),
}

enum ArrowBody {
    Expr(String),
    Throw(String),
    BlockYield { prefix: Vec<String>, expr: String },
}

struct SwitchArrowArm {
    is_default: bool,
    labels: Vec<String>,
    body: ArrowBody,
}

fn switch_stmt_to_expr_action(
    token: &SyntaxToken,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let switch_stmt = token.parent_ancestors().find_map(SwitchStmt::cast)?;
    let selector = switch_stmt.expr()?;
    let cases: Vec<CaseClause> = switch_stmt.cases().collect();
    if cases.is_empty() {
        return None;
    }

    // Only convert traditional colon-style switches (not ones already using `->`).
    if cases.iter().any(|c| case_uses_arrow(c.syntax())) {
        return None;
    }

    let mut arms: Vec<SwitchArrowArm> = Vec::new();
    let mut pending_labels: Vec<String> = Vec::new();
    let mut pending_default = false;
    let mut detected_kind: Option<SwitchGroupKind> = None;

    for (idx, clause) in cases.iter().enumerate() {
        let is_last = idx + 1 == cases.len();
        let (is_default, labels) = extract_colon_case_labels(clause.syntax())?;
        let stmts = case_body_statements(clause.syntax());

        if stmts.is_empty() {
            if is_last {
                // Empty trailing case cannot produce a value.
                return None;
            }
            if is_default {
                pending_default = true;
            } else {
                pending_labels.extend(labels);
            }
            continue;
        }

        if is_default {
            pending_default = true;
        } else {
            pending_labels.extend(labels);
        }

        // Cannot combine `default` with non-null case labels in Java 21.
        if pending_default && !pending_labels.is_empty() {
            return None;
        }

        let (arm_kind, body) = analyze_colon_case_body(&stmts, is_last)?;
        match (&detected_kind, arm_kind) {
            (None, Some(k)) => detected_kind = Some(k),
            (Some(SwitchGroupKind::Return), Some(SwitchGroupKind::Return)) => {}
            (Some(SwitchGroupKind::Assign(a)), Some(SwitchGroupKind::Assign(b))) if *a == b => {}
            (_, None) => {
                // `throw` arm is compatible with either return or assignment switch.
            }
            _ => return None,
        }

        arms.push(SwitchArrowArm {
            is_default: pending_default,
            labels: std::mem::take(&mut pending_labels),
            body,
        });
        pending_default = false;
    }

    if !pending_labels.is_empty() || pending_default || arms.is_empty() {
        return None;
    }
    // JLS 15.28.1: a switch expression must cover every value of the selector.
    // Whether the labels do is only known for `default`; an enum or sealed
    // selector that lists every constant is left as a statement rather than
    // risking `does not cover all possible input values`.
    if !arms.iter().any(|arm| arm.is_default) {
        return None;
    }
    let kind = detected_kind?;

    let indent = line_indent_at(
        source_text,
        usize::from(switch_stmt.syntax().text_range().start()),
    );
    let arm_indent = format!("{indent}    ");
    let block_indent = format!("{arm_indent}    ");
    let selector_text = trimmed_node_text(selector.syntax());

    let prefix = match &kind {
        SwitchGroupKind::Return => "return ".to_owned(),
        SwitchGroupKind::Assign(target) => format!("{target} = "),
    };

    let mut out = format!("{prefix}switch ({selector_text}) {{\n");
    for arm in arms {
        let label = if arm.is_default {
            "default".to_owned()
        } else {
            format!("case {}", arm.labels.join(", "))
        };
        match arm.body {
            ArrowBody::Expr(expr) => {
                let _ = writeln!(out, "{arm_indent}{label} -> {expr};");
            }
            ArrowBody::Throw(throw_stmt) => {
                let _ = writeln!(out, "{arm_indent}{label} -> {throw_stmt}");
            }
            ArrowBody::BlockYield { prefix, expr } => {
                let _ = writeln!(out, "{arm_indent}{label} -> {{");
                for stmt in prefix {
                    let _ = writeln!(out, "{block_indent}{stmt}");
                }
                let _ = writeln!(out, "{block_indent}yield {expr};");
                let _ = writeln!(out, "{arm_indent}}}");
            }
        }
    }
    let _ = write!(out, "{indent}}};");

    Some(rewrite_action(
        uri,
        "Convert to switch expression",
        source_text,
        switch_stmt.syntax().text_range(),
        out,
    ))
}

fn case_uses_arrow(case_node: &SyntaxNode) -> bool {
    case_node.children_with_tokens().any(|el| {
        matches!(
            el,
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::ARROW
        )
    })
}

fn extract_colon_case_labels(case_node: &SyntaxNode) -> Option<(bool, Vec<String>)> {
    let colon = case_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == SyntaxKind::COLON)?;
    extract_case_labels_before(case_node, colon.text_range().start())
}

fn extract_arrow_case_labels(case_node: &SyntaxNode) -> Option<(bool, Vec<String>)> {
    let arrow = case_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == SyntaxKind::ARROW)?;
    extract_case_labels_before(case_node, arrow.text_range().start())
}

fn extract_case_labels_before(
    case_node: &SyntaxNode,
    delimiter_start: TextSize,
) -> Option<(bool, Vec<String>)> {
    let full = case_node.text().to_string();
    let rel_end = usize::from(delimiter_start - case_node.text_range().start());
    let header = full.get(..rel_end)?.trim();
    if header == "default" {
        return Some((true, Vec::new()));
    }
    let rest = header.strip_prefix("case")?.trim();
    if rest.is_empty() {
        return None;
    }
    let labels = split_top_level_commas(rest);
    if labels.is_empty() {
        return None;
    }
    Some((false, labels))
}

fn split_top_level_commas(input: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' | '[' | '<' | '{' => depth += 1,
            ')' | ']' | '>' | '}' => depth -= 1,
            ',' if depth == 0 => {
                let piece = input[start..idx].trim();
                if !piece.is_empty() {
                    result.push(piece.to_owned());
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        result.push(tail.to_owned());
    }
    result
}

fn case_body_statements(case_node: &SyntaxNode) -> Vec<SyntaxNode> {
    let Some(colon) = case_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == SyntaxKind::COLON)
    else {
        return Vec::new();
    };
    let mut stmts: Vec<SyntaxNode> = case_node
        .children()
        .filter(|c| {
            c.text_range().start() >= colon.text_range().end() && Stmt::cast(c.clone()).is_some()
        })
        .collect();
    // Unwrap a single `{ ... }` block statement if a case wraps its statements in braces.
    if stmts.len() == 1 && stmts[0].kind() == SyntaxKind::BLOCK_STMT {
        stmts = stmts[0]
            .children()
            .filter(|c| Stmt::cast(c.clone()).is_some())
            .collect();
    }
    stmts
}

fn analyze_colon_case_body(
    stmts: &[SyntaxNode],
    is_last: bool,
) -> Option<(Option<SwitchGroupKind>, ArrowBody)> {
    let last = stmts.last()?;
    if last.kind() == SyntaxKind::RETURN_STMT {
        let expr = last.children().find_map(Expr::cast)?;
        let expr_text = trimmed_node_text(expr.syntax());
        if stmts.len() == 1 {
            return Some((Some(SwitchGroupKind::Return), ArrowBody::Expr(expr_text)));
        }
        let prefix = stmts[..stmts.len() - 1]
            .iter()
            .map(trimmed_node_text)
            .collect();
        return Some((
            Some(SwitchGroupKind::Return),
            ArrowBody::BlockYield {
                prefix,
                expr: expr_text,
            },
        ));
    }

    if last.kind() == SyntaxKind::THROW_STMT {
        if stmts.len() == 1 {
            return Some((None, ArrowBody::Throw(trimmed_node_text(last))));
        }
        return None;
    }

    // Assignment-switch pattern: `[..., target = expr;, break;]` (or trailing without break).
    let (has_break, effective) = if last.kind() == SyntaxKind::BREAK_STMT {
        if last
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .any(|t| t.kind().is_identifier())
        {
            // Labeled break cannot become a switch expression arm.
            return None;
        }
        (true, &stmts[..stmts.len() - 1])
    } else {
        (false, stmts)
    };

    if !has_break && !is_last {
        // Fall-through after statements cannot be expressed as a single switch expression arm.
        return None;
    }
    let assign_stmt = effective.last()?;
    let (target, rhs) = extract_simple_assignment_stmt(assign_stmt)?;
    if effective.len() == 1 {
        return Some((Some(SwitchGroupKind::Assign(target)), ArrowBody::Expr(rhs)));
    }
    let prefix = effective[..effective.len() - 1]
        .iter()
        .map(trimmed_node_text)
        .collect();
    Some((
        Some(SwitchGroupKind::Assign(target)),
        ArrowBody::BlockYield { prefix, expr: rhs },
    ))
}

fn switch_expr_to_stmt_action(
    token: &SyntaxToken,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let switch_expr = token.parent_ancestors().find_map(SwitchExpr::cast)?;
    let switch_node = switch_expr.syntax();
    let selector = switch_node.children().find_map(Expr::cast)?;
    let cases: Vec<CaseClause> = switch_node
        .children()
        .filter_map(CaseClause::cast)
        .collect();
    if cases.is_empty() || !cases.iter().all(|c| case_uses_arrow(c.syntax())) {
        return None;
    }

    // Determine enclosing statement shape: `return switch`, `target = switch`, or `Type target = switch`.
    let parent = switch_node.parent()?;
    let (replace_node, kind, var_decl_prefix) = match parent.kind() {
        SyntaxKind::RETURN_STMT => (parent, SwitchGroupKind::Return, None),
        SyntaxKind::ASSIGNMENT_EXPR => {
            let expr_stmt = parent.parent()?;
            if expr_stmt.kind() != SyntaxKind::EXPR_STMT {
                return None;
            }
            let (target, _) = extract_simple_assignment_stmt(&expr_stmt)?;
            (expr_stmt, SwitchGroupKind::Assign(target), None)
        }
        SyntaxKind::LOCAL_VAR_DECL => {
            let (type_str, var_name) = extract_single_explicit_var_decl(&parent)?;
            (
                parent,
                SwitchGroupKind::Assign(var_name.clone()),
                Some(format!("{type_str} {var_name};")),
            )
        }
        _ => return None,
    };

    let indent = line_indent_at(source_text, usize::from(replace_node.text_range().start()));
    let case_indent = format!("{indent}    ");
    let body_indent = format!("{case_indent}    ");
    let selector_text = trimmed_node_text(selector.syntax());

    let mut out = String::new();
    if let Some(decl_line) = var_decl_prefix {
        let _ = writeln!(out, "{decl_line}");
        let _ = write!(out, "{indent}");
    }
    let _ = writeln!(out, "switch ({selector_text}) {{");

    for clause in cases {
        let (is_default, labels) = extract_arrow_case_labels(clause.syntax())?;
        if is_default {
            let _ = writeln!(out, "{case_indent}default:");
        } else {
            for label in labels {
                let _ = writeln!(out, "{case_indent}case {label}:");
            }
        }
        let arrow = clause
            .syntax()
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .find(|t| t.kind() == SyntaxKind::ARROW)?;
        let rhs = clause
            .syntax()
            .children()
            .find(|c| c.text_range().start() >= arrow.text_range().end())?;

        match rhs.kind() {
            SyntaxKind::THROW_STMT => {
                let _ = writeln!(out, "{body_indent}{}", trimmed_node_text(&rhs));
            }
            SyntaxKind::BLOCK_STMT => {
                let block_stmts: Vec<SyntaxNode> = rhs
                    .children()
                    .filter(|c| Stmt::cast(c.clone()).is_some())
                    .collect();
                for stmt in block_stmts {
                    if stmt.kind() == SyntaxKind::YIELD_STMT {
                        let yielded = stmt.children().find_map(Expr::cast)?;
                        emit_switch_stmt_result(
                            &mut out,
                            &body_indent,
                            &kind,
                            &trimmed_node_text(yielded.syntax()),
                        );
                    } else {
                        let _ = writeln!(out, "{body_indent}{}", trimmed_node_text(&stmt));
                    }
                }
            }
            _ if Expr::cast(rhs.clone()).is_some() => {
                emit_switch_stmt_result(&mut out, &body_indent, &kind, &trimmed_node_text(&rhs));
            }
            _ => return None,
        }
    }
    let _ = write!(out, "{indent}}}");

    Some(rewrite_action(
        uri,
        "Convert to switch statement",
        source_text,
        replace_node.text_range(),
        out,
    ))
}

fn emit_switch_stmt_result(
    out: &mut String,
    body_indent: &str,
    kind: &SwitchGroupKind,
    expr_text: &str,
) {
    match kind {
        SwitchGroupKind::Return => {
            let _ = writeln!(out, "{body_indent}return {expr_text};");
        }
        SwitchGroupKind::Assign(target) => {
            let _ = writeln!(out, "{body_indent}{target} = {expr_text};");
            let _ = writeln!(out, "{body_indent}break;");
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Ternary `cond ? a : b` <-> `if / else`
// ---------------------------------------------------------------------------

fn ternary_to_if_action(token: &SyntaxToken, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let ternary = token.parent_ancestors().find_map(TernaryExpr::cast)?;
    let cond = trimmed_node_text(ternary.condition()?.syntax());
    let then_expr = trimmed_node_text(ternary.then_expr()?.syntax());
    let else_expr = trimmed_node_text(ternary.else_expr()?.syntax());

    let parent = ternary.syntax().parent()?;
    let (replace_node, decl_line, then_stmt, else_stmt) = match parent.kind() {
        SyntaxKind::RETURN_STMT => (
            parent,
            None,
            format!("return {then_expr};"),
            format!("return {else_expr};"),
        ),
        SyntaxKind::ASSIGNMENT_EXPR => {
            let expr_stmt = parent.parent()?;
            if expr_stmt.kind() != SyntaxKind::EXPR_STMT {
                return None;
            }
            let (target, _) = extract_simple_assignment_stmt(&expr_stmt)?;
            (
                expr_stmt,
                None,
                format!("{target} = {then_expr};"),
                format!("{target} = {else_expr};"),
            )
        }
        SyntaxKind::LOCAL_VAR_DECL => {
            let (type_str, var_name) = extract_single_explicit_var_decl(&parent)?;
            (
                parent,
                Some(format!("{type_str} {var_name};")),
                format!("{var_name} = {then_expr};"),
                format!("{var_name} = {else_expr};"),
            )
        }
        _ => return None,
    };

    let indent = line_indent_at(source_text, usize::from(replace_node.text_range().start()));
    let body_indent = format!("{indent}    ");
    let mut out = String::new();
    if let Some(decl) = decl_line {
        let _ = writeln!(out, "{decl}");
        let _ = write!(out, "{indent}");
    }
    let _ = write!(
        out,
        "if ({cond}) {{\n{body_indent}{then_stmt}\n{indent}}} else {{\n{body_indent}{else_stmt}\n{indent}}}"
    );

    Some(rewrite_action(
        uri,
        "Convert ternary to 'if / else'",
        source_text,
        replace_node.text_range(),
        out,
    ))
}

fn if_to_ternary_action(token: &SyntaxToken, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let if_stmt = token.parent_ancestors().find_map(IfStmt::cast)?;
    let cond = if_stmt.condition()?;
    let then_branch = if_stmt.then_branch()?;
    let else_branch = if_stmt.else_branch()?;
    if else_branch.syntax().kind() == SyntaxKind::IF_STMT {
        return None;
    }

    let then_single = unwrap_single_stmt(then_branch.syntax())?;
    let else_single = unwrap_single_stmt(else_branch.syntax())?;
    let cond_text = trimmed_node_text(cond.syntax());

    let replacement = if then_single.kind() == SyntaxKind::RETURN_STMT
        && else_single.kind() == SyntaxKind::RETURN_STMT
    {
        let then_val = trimmed_node_text(then_single.children().find_map(Expr::cast)?.syntax());
        let else_val = trimmed_node_text(else_single.children().find_map(Expr::cast)?.syntax());
        format!("return {cond_text} ? {then_val} : {else_val};")
    } else if let (Some((lhs_a, rhs_a)), Some((lhs_b, rhs_b))) = (
        extract_simple_assignment_stmt(&then_single),
        extract_simple_assignment_stmt(&else_single),
    ) {
        if lhs_a != lhs_b {
            return None;
        }
        format!("{lhs_a} = {cond_text} ? {rhs_a} : {rhs_b};")
    } else {
        return None;
    };

    Some(rewrite_action(
        uri,
        "Convert 'if / else' to ternary",
        source_text,
        if_stmt.syntax().text_range(),
        replacement,
    ))
}

fn unwrap_single_stmt(stmt: &SyntaxNode) -> Option<SyntaxNode> {
    if stmt.kind() != SyntaxKind::BLOCK_STMT {
        return Some(stmt.clone());
    }
    if node_contains_comment(stmt) {
        return None;
    }
    let inner: Vec<SyntaxNode> = stmt
        .children()
        .filter(|c| Stmt::cast(c.clone()).is_some())
        .collect();
    if inner.len() == 1 {
        Some(inner.into_iter().next().unwrap())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 4. Invert `if` condition
// ---------------------------------------------------------------------------

fn invert_if_action(token: &SyntaxToken, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let if_stmt = token.parent_ancestors().find_map(IfStmt::cast)?;
    let cond = if_stmt.condition()?;
    let then_branch = if_stmt.then_branch()?;
    let else_branch = if_stmt.else_branch()?;
    if else_branch.syntax().kind() == SyntaxKind::IF_STMT {
        return None;
    }

    let negated = negate_java_condition(cond.syntax());
    let then_text = trimmed_node_text(then_branch.syntax());
    let else_text = trimmed_node_text(else_branch.syntax());
    let replacement = format!("if ({negated}) {else_text} else {then_text}");

    Some(rewrite_action(
        uri,
        "Invert 'if' condition",
        source_text,
        if_stmt.syntax().text_range(),
        replacement,
    ))
}

fn negate_java_condition(node: &SyntaxNode) -> String {
    match node.kind() {
        SyntaxKind::PAREN_EXPR => {
            if let Some(inner) = node.children().find_map(Expr::cast) {
                return negate_java_condition(inner.syntax());
            }
            format!("!{}", trimmed_node_text(node))
        }
        SyntaxKind::UNARY_EXPR => {
            let first_op = node
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|t| !t.kind().is_trivia());
            if first_op.is_some_and(|t| t.kind() == SyntaxKind::BANG) {
                if let Some(inner) = node.children().find_map(Expr::cast) {
                    return unwrap_outer_parens(inner.syntax());
                }
            }
            format!("!({})", trimmed_node_text(node))
        }
        SyntaxKind::BINARY_EXPR => {
            let exprs: Vec<Expr> = node.children().filter_map(Expr::cast).collect();
            let op = node
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|t| {
                    matches!(
                        t.kind(),
                        SyntaxKind::EQ_EQ
                            | SyntaxKind::BANG_EQ
                            | SyntaxKind::LT
                            | SyntaxKind::LT_EQ
                            | SyntaxKind::GT
                            | SyntaxKind::GT_EQ
                    )
                });
            if let (Some(op_tok), [lhs, rhs]) = (op, exprs.as_slice()) {
                let flipped = match op_tok.kind() {
                    SyntaxKind::EQ_EQ => "!=",
                    SyntaxKind::BANG_EQ => "==",
                    SyntaxKind::LT => ">=",
                    SyntaxKind::LT_EQ => ">",
                    SyntaxKind::GT => "<=",
                    SyntaxKind::GT_EQ => "<",
                    _ => unreachable!(),
                };
                return format!(
                    "{} {flipped} {}",
                    trimmed_node_text(lhs.syntax()),
                    trimmed_node_text(rhs.syntax())
                );
            }
            format!("!({})", trimmed_node_text(node))
        }
        SyntaxKind::LITERAL_EXPR => match trimmed_node_text(node).as_str() {
            "true" => "false".to_owned(),
            "false" => "true".to_owned(),
            other => format!("!{other}"),
        },
        SyntaxKind::NAME_EXPR
        | SyntaxKind::FIELD_ACCESS_EXPR
        | SyntaxKind::METHOD_CALL_EXPR
        | SyntaxKind::ARRAY_ACCESS_EXPR => format!("!{}", trimmed_node_text(node)),
        _ => format!("!({})", trimmed_node_text(node)),
    }
}

fn unwrap_outer_parens(node: &SyntaxNode) -> String {
    if node.kind() == SyntaxKind::PAREN_EXPR {
        if let Some(inner) = node.children().find_map(Expr::cast) {
            return unwrap_outer_parens(inner.syntax());
        }
    }
    trimmed_node_text(node)
}

// ---------------------------------------------------------------------------
// Shared Java assignment / local-var helpers
// ---------------------------------------------------------------------------

fn extract_simple_assignment_stmt(stmt: &SyntaxNode) -> Option<(String, String)> {
    if stmt.kind() != SyntaxKind::EXPR_STMT {
        return None;
    }
    let assign = stmt
        .children()
        .find(|c| c.kind() == SyntaxKind::ASSIGNMENT_EXPR)?;
    let has_plain_eq = assign
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .any(|t| t.kind() == SyntaxKind::EQ);
    if !has_plain_eq {
        return None;
    }
    let assign_exprs: Vec<Expr> = assign.children().filter_map(Expr::cast).collect();
    match assign_exprs.as_slice() {
        [lhs, rhs] => Some((
            trimmed_node_text(lhs.syntax()),
            trimmed_node_text(rhs.syntax()),
        )),
        // `hyperion-parser` emits the LHS expression as the immediately preceding sibling
        // of `ASSIGNMENT_EXPR` inside `EXPR_STMT`, with `ASSIGNMENT_EXPR` owning `= <rhs>`.
        [rhs] => {
            let lhs = stmt
                .children()
                .take_while(|c| c.text_range().end() <= assign.text_range().start())
                .filter_map(Expr::cast)
                .last()?;
            Some((
                trimmed_node_text(lhs.syntax()),
                trimmed_node_text(rhs.syntax()),
            ))
        }
        _ => None,
    }
}

fn extract_single_explicit_var_decl(local_decl: &SyntaxNode) -> Option<(String, String)> {
    let direct_tokens: Vec<SyntaxToken> = local_decl
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .collect();
    // Skip multi-declarator (`int a = 1, b = 2;`), C-style array brackets (`int a[] = ...`),
    // and `final` locals (splitting `final` without definite-assignment proof risks uncompilable Java).
    if direct_tokens.iter().any(|t| {
        matches!(
            t.kind(),
            SyntaxKind::COMMA | SyntaxKind::L_BRACKET | SyntaxKind::FINAL_KW
        )
    }) {
        return None;
    }
    let eq_tok = direct_tokens.iter().find(|t| t.kind() == SyntaxKind::EQ)?;
    let name_tok = direct_tokens.iter().rfind(|t| {
        t.text_range().end() <= eq_tok.text_range().start() && t.kind().is_identifier()
    })?;
    let raw_head = local_decl.text().to_string();
    let before_name = raw_head
        .get(..usize::from(name_tok.text_range().start() - local_decl.text_range().start()))?
        .trim();
    if before_name.is_empty()
        || before_name == "var"
        || before_name.split_whitespace().any(|w| w == "var")
    {
        return None;
    }
    Some((before_name.to_owned(), name_tok.text().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Position;

    fn apply_rewrite(source: &str, pos: Position, expected_title: &str) -> String {
        let uri = Url::parse("file:///Test.java").unwrap();
        let range = Range::new(pos, pos);
        let actions = java_rewrite_actions(&range, &uri, source);
        let action = actions
            .iter()
            .find(|ca| ca.title == expected_title)
            .unwrap_or_else(|| {
                let titles: Vec<_> = actions.iter().map(|ca| ca.title.as_str()).collect();
                panic!("expected action '{expected_title}', got: {titles:?}");
            });
        assert_eq!(action.kind, Some(CodeActionKind::REFACTOR_REWRITE));
        let edit = &action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        let start = position_to_offset(source, edit.range.start).unwrap() as usize;
        let end = position_to_offset(source, edit.range.end).unwrap() as usize;
        let mut out = source.to_owned();
        out.replace_range(start..end, &edit.new_text);
        out
    }

    #[test]
    fn converts_expression_lambda_to_block_and_back() {
        let expr_src = "\
class Demo {
    void f(java.util.List<Integer> xs) {
        xs.stream().map(x -> x * 2);
    }
}
";
        let block_src = apply_rewrite(expr_src, Position::new(2, 28), "Convert to block lambda");
        assert!(
            block_src.contains("x -> {\n            return x * 2;\n        }"),
            "expected block lambda with return, got:\n{block_src}"
        );

        let roundtrip = apply_rewrite(
            &block_src,
            Position::new(3, 16),
            "Convert to expression lambda",
        );
        assert_eq!(roundtrip, expr_src);

        // Void consumer context omits `return`.
        let void_src = "\
class Demo {
    void f(java.util.List<String> xs) {
        xs.forEach(s -> System.out.println(s));
    }
}
";
        let void_block = apply_rewrite(void_src, Position::new(2, 24), "Convert to block lambda");
        assert!(
            void_block.contains("s -> {\n            System.out.println(s);\n        }"),
            "void consumer block lambda must omit return, got:\n{void_block}"
        );
        assert!(!void_block.contains("return System.out.println"));
    }

    #[test]
    fn converts_switch_statement_to_java21_switch_expression_and_back() {
        let stmt_src = "\
class Demo {
    String label(int code) {
        switch (code) {
            case 1:
            case 2:
                return \"low\";
            case 3:
                return \"mid\";
            default:
                return \"other\";
        }
    }
}
";
        let expr_src = apply_rewrite(
            stmt_src,
            Position::new(2, 10),
            "Convert to switch expression",
        );
        assert!(
            expr_src.contains("return switch (code) {"),
            "expected return switch expression, got:\n{expr_src}"
        );
        assert!(
            expr_src.contains("case 1, 2 -> \"low\";"),
            "expected merged fall-through labels, got:\n{expr_src}"
        );
        assert!(
            expr_src.contains("default -> \"other\";"),
            "expected default arrow arm, got:\n{expr_src}"
        );

        let back_to_stmt = apply_rewrite(
            &expr_src,
            Position::new(2, 18),
            "Convert to switch statement",
        );
        assert!(
            back_to_stmt.contains("switch (code) {"),
            "expected switch statement, got:\n{back_to_stmt}"
        );
        assert!(back_to_stmt.contains("case 1:\n"));
        assert!(back_to_stmt.contains("case 2:\n"));
        assert!(back_to_stmt.contains("return \"low\";"));
        assert!(back_to_stmt.contains("default:\n"));
    }

    #[test]
    fn converts_assignment_and_local_var_switch_roundtrip() {
        let src = "\
class Demo {
    String label(int code) {
        String out;
        switch (code) {
            case 1:
                out = \"one\";
                break;
            default:
                out = \"other\";
                break;
        }
        return out;
    }
}
";
        let expr_src = apply_rewrite(src, Position::new(3, 10), "Convert to switch expression");
        assert!(
            expr_src.contains("out = switch (code) {"),
            "expected assignment switch expression, got:\n{expr_src}"
        );
        assert!(expr_src.contains("case 1 -> \"one\";"));
        assert!(expr_src.contains("default -> \"other\";"));

        let back = apply_rewrite(
            &expr_src,
            Position::new(3, 16),
            "Convert to switch statement",
        );
        assert!(back.contains("out = \"one\";"));
        assert!(back.contains("break;"));

        let decl_switch = "\
class Demo {
    String label(int code) {
        String out = switch (code) {
            case 1 -> \"one\";
            default -> \"other\";
        };
        return out;
    }
}
";
        let expanded = apply_rewrite(
            decl_switch,
            Position::new(2, 24),
            "Convert to switch statement",
        );
        assert!(
            expanded.contains("String out;\n        switch (code) {"),
            "expected local declaration split before switch statement, got:\n{expanded}"
        );
    }

    #[test]
    fn converts_ternary_to_if_else_and_back() {
        let ternary_src = "\
class Demo {
    int abs(int x) {
        return x >= 0 ? x : -x;
    }
}
";
        let if_src = apply_rewrite(
            ternary_src,
            Position::new(2, 20),
            "Convert ternary to 'if / else'",
        );
        assert!(
            if_src.contains("if (x >= 0) {\n            return x;\n        } else {\n            return -x;\n        }"),
            "expected if/else, got:\n{if_src}"
        );

        let back = apply_rewrite(
            &if_src,
            Position::new(2, 10),
            "Convert 'if / else' to ternary",
        );
        assert_eq!(back, ternary_src);

        let decl_ternary = "\
class Demo {
    int abs(int x) {
        int res = x >= 0 ? x : -x;
        return res;
    }
}
";
        let decl_if = apply_rewrite(
            decl_ternary,
            Position::new(2, 22),
            "Convert ternary to 'if / else'",
        );
        assert!(
            decl_if.contains("int res;\n        if (x >= 0) {\n            res = x;\n        } else {\n            res = -x;\n        }"),
            "expected split local var + if/else, got:\n{decl_if}"
        );
        let assign_back = apply_rewrite(
            &decl_if,
            Position::new(3, 10),
            "Convert 'if / else' to ternary",
        );
        assert!(
            assign_back.contains("res = x >= 0 ? x : -x;"),
            "expected assignment ternary, got:\n{assign_back}"
        );
    }

    #[test]
    fn inverts_if_condition_with_smart_negation() {
        let src = "\
class Demo {
    int clamp(int x) {
        if (x < 0) {
            return 0;
        } else {
            return x;
        }
    }
}
";
        let inverted = apply_rewrite(src, Position::new(2, 10), "Invert 'if' condition");
        assert!(
            inverted.contains("if (x >= 0) {"),
            "expected smart relational flip `x < 0` -> `x >= 0`, got:\n{inverted}"
        );
        let first_ret = inverted.find("return x;").expect("return x");
        let second_ret = inverted.find("return 0;").expect("return 0");
        assert!(
            first_ret < second_ret,
            "branches must be swapped, got:\n{inverted}"
        );

        let negated_bang = "\
class Demo {
    int f(boolean ok) {
        if (!ok) {
            return 0;
        } else {
            return 1;
        }
    }
}
";
        let unnegated = apply_rewrite(negated_bang, Position::new(2, 10), "Invert 'if' condition");
        assert!(
            unnegated.contains("if (ok) {"),
            "expected `!ok` simplified to `ok`, got:\n{unnegated}"
        );
    }

    #[test]
    fn converts_multi_statement_switch_with_yield_and_skips_unsafe_var_split() {
        let src = "\
class Demo {
    int compute(int code) {
        switch (code) {
            case 1:
                int doubled = code * 2;
                return doubled;
            default:
                throw new IllegalArgumentException();
        }
    }
}
";
        let expr_src = apply_rewrite(src, Position::new(2, 10), "Convert to switch expression");
        assert!(
            expr_src.contains("case 1 -> {\n                int doubled = code * 2;\n                yield doubled;\n            }"),
            "expected block arm with yield, got:\n{expr_src}"
        );
        assert!(expr_src.contains("default -> throw new IllegalArgumentException();"));

        let back = apply_rewrite(
            &expr_src,
            Position::new(2, 18),
            "Convert to switch statement",
        );
        assert!(
            back.contains("int doubled = code * 2;") && back.contains("return doubled;"),
            "expected yield restored to return, got:\n{back}"
        );

        // `var` and `final` local initializers must NOT offer an unsafe split rewrite.
        let var_src = "\
class Demo {
    int f(boolean ok) {
        var x = ok ? 1 : 2;
        final int y = ok ? 3 : 4;
        return x + y;
    }
}
";
        let uri = Url::parse("file:///Test.java").unwrap();
        let var_actions = java_rewrite_actions(
            &Range::new(Position::new(2, 20), Position::new(2, 20)),
            &uri,
            var_src,
        );
        assert!(
            !var_actions
                .iter()
                .any(|a| a.title == "Convert ternary to 'if / else'"),
            "must not split `var x = ...` into uncompilable `var x;`",
        );
        let final_actions = java_rewrite_actions(
            &Range::new(Position::new(3, 26), Position::new(3, 26)),
            &uri,
            var_src,
        );
        assert!(
            !final_actions
                .iter()
                .any(|a| a.title == "Convert ternary to 'if / else'"),
            "must not split `final int y = ...`",
        );
    }
}
