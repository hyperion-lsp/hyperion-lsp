// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Semantic CST- and scope-aware Kotlin extract refactorings.
//!
//! Provides native Kotlin `Extract Variable` and `Extract Function` code actions
//! backed by `hyperion-kotlin` CST boundary validation, local/parameter type
//! inference, live-in parameter inference, single live-out return detection,
//! `suspend` context preservation, and control-flow safety checks.

use std::collections::{HashMap, HashSet};

use hyperion_kotlin::{SyntaxKind as K, SyntaxNode, SyntaxToken};
use rowan::{NodeOrToken, TextSize};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, Range, TextEdit as LspTextEdit, Url, WorkspaceEdit,
};

use super::extractors::generate_variable_name_from_expr;
use crate::navigation_util::{offset_to_position, position_to_offset};

fn parse_kotlin(source: &str) -> SyntaxNode {
    let tree = hyperion_kotlin::parse(source);
    SyntaxNode::new_root(tree.green_node)
}

/// Semantic `Extract Variable` code action for a Kotlin selection.
pub fn extract_kotlin_variable(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let (sel_start, sel_end) = trimmed_selection_offsets(source_text, range)?;
    let selected_text = source_text.get(sel_start..sel_end)?;
    if selected_text.len() < 2 {
        return None;
    }

    let root = parse_kotlin(source_text);
    let expr = find_exact_expression(&root, sel_start, sel_end)?;

    // Do not extract the LHS of an assignment or a bare top-level statement expression.
    if is_assignment_lhs(&expr) || is_standalone_statement_expr(&expr) {
        return None;
    }

    // Must sit inside a statement that is a direct child of a `BLOCK` or `LAMBDA_EXPR`.
    let enclosing_stmt = enclosing_block_statement(&expr)?;
    let (stmt_start, _) = trimmed_node_bounds(&enclosing_stmt)?;

    let enclosing_fn = enclosing_function(&expr);
    let used_names = collect_declared_names(enclosing_fn.as_ref().unwrap_or(&root));

    let raw_name = generate_variable_name_from_expr(selected_text);
    let base_name = if is_kotlin_keyword(&raw_name) {
        "value".to_owned()
    } else {
        raw_name
    };
    let var_name = unique_identifier(&base_name, &used_names);

    let line_start = source_text[..stmt_start]
        .rfind('\n')
        .map_or(0, |pos| pos + 1);
    let prefix_on_line = &source_text[line_start..stmt_start];

    let (insert_offset, var_declaration) = if prefix_on_line.chars().all(|c| c == ' ' || c == '\t')
    {
        (
            line_start,
            format!("{prefix_on_line}val {var_name} = {selected_text}\n"),
        )
    } else {
        (stmt_start, format!("val {var_name} = {selected_text}; "))
    };

    let insert_pos = offset_to_position(source_text, insert_offset);
    let replace_range = Range {
        start: offset_to_position(source_text, sel_start),
        end: offset_to_position(source_text, sel_end),
    };

    let edits = vec![
        LspTextEdit {
            range: Range {
                start: insert_pos,
                end: insert_pos,
            },
            new_text: var_declaration,
        },
        LspTextEdit {
            range: replace_range,
            new_text: var_name.clone(),
        },
    ];

    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);

    Some(CodeAction {
        title: format!("Extract to variable '{var_name}'"),
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    })
}

/// Semantic `Extract Function` code action for a Kotlin statement sequence or expression.
pub fn extract_kotlin_function(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let (sel_start, sel_end) = trimmed_selection_offsets(source_text, range)?;
    let selected_text = source_text.get(sel_start..sel_end)?;
    if selected_text.len() < 2 {
        return None;
    }

    let root = parse_kotlin(source_text);

    if let Some((block, stmts)) = find_exact_statement_slice(&root, sel_start, sel_end) {
        return extract_statements_as_function(
            &root,
            &block,
            &stmts,
            sel_start,
            sel_end,
            uri,
            source_text,
        );
    }

    if let Some(expr) = find_exact_expression(&root, sel_start, sel_end) {
        return extract_expression_as_function(&root, &expr, sel_start, sel_end, uri, source_text);
    }

    None
}

fn extract_expression_as_function(
    root: &SyntaxNode,
    expr: &SyntaxNode,
    sel_start: usize,
    sel_end: usize,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    if is_assignment_lhs(expr) {
        return None;
    }

    let enclosing_fn = enclosing_function(expr)?;
    let is_suspend = function_is_suspend(&enclosing_fn);
    let outer_locals = collect_outer_locals(&enclosing_fn, sel_start);
    let (reads, writes) = collect_identifier_reads_and_writes(std::slice::from_ref(expr));

    // Kotlin parameters are immutable `val`s; reject if selection mutates an outer local.
    if writes
        .iter()
        .any(|name| outer_locals.iter().any(|(k, _)| k == name))
    {
        return None;
    }

    let params = build_live_in_params(&reads, &outer_locals);
    let scope_types = collect_visible_types(&enclosing_fn, sel_start);
    let return_type = infer_expr_type(expr, &scope_types);

    let container = enclosing_fn.parent().unwrap_or_else(|| root.clone());
    let fn_name = unique_function_name(&container, "extractedFunction");
    let fn_indent = line_indentation(source_text, usize::from(enclosing_fn.text_range().start()));
    let insert_offset = usize::from(enclosing_fn.text_range().end());

    let suspend_kw = if is_suspend { "suspend " } else { "" };
    let params_str = format_kotlin_params(&params);
    let args_str = format_kotlin_args(&params);
    let expr_text = source_text.get(sel_start..sel_end)?;
    let return_suffix = return_type
        .as_deref()
        .filter(|t| *t != "Unit")
        .map_or_else(String::new, |t| format!(": {t}"));

    let new_fn = if expr_text.contains('\n') {
        format!(
            "\n\n{fn_indent}private {suspend_kw}fun {fn_name}({params_str}){return_suffix} {{\n{fn_indent}    return {expr_text}\n{fn_indent}}}"
        )
    } else {
        format!(
            "\n\n{fn_indent}private {suspend_kw}fun {fn_name}({params_str}){return_suffix} = {expr_text}"
        )
    };
    let call_expr = format!("{fn_name}({args_str})");

    let edits = vec![
        LspTextEdit {
            range: Range {
                start: offset_to_position(source_text, sel_start),
                end: offset_to_position(source_text, sel_end),
            },
            new_text: call_expr,
        },
        LspTextEdit {
            range: Range {
                start: offset_to_position(source_text, insert_offset),
                end: offset_to_position(source_text, insert_offset),
            },
            new_text: new_fn,
        },
    ];

    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);

    Some(CodeAction {
        title: format!("Extract to function '{fn_name}'"),
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    })
}

fn extract_statements_as_function(
    root: &SyntaxNode,
    block: &SyntaxNode,
    stmts: &[SyntaxNode],
    sel_start: usize,
    sel_end: usize,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    if stmts.is_empty() {
        return None;
    }

    let enclosing_fn = enclosing_function(block)?;
    let is_suspend = function_is_suspend(&enclosing_fn);

    // Reject escaping `break`/`continue`, or non-trailing `return` statements.
    if has_escaping_loop_jump(stmts) {
        return None;
    }
    let has_trailing_return = validate_returns(stmts)?;

    let outer_locals = collect_outer_locals(&enclosing_fn, sel_start);
    let (reads, writes) = collect_identifier_reads_and_writes(stmts);
    let declared_inside = collect_declared_locals_in_nodes(stmts, &outer_locals);

    // Reject mutation of outer local variables.
    if writes.iter().any(|name| {
        outer_locals.iter().any(|(k, _)| k == name) && !declared_inside.contains_key(name)
    }) {
        return None;
    }

    // Check which variables declared inside the selection are used after `sel_end`.
    let after_reads_writes = collect_uses_after(&enclosing_fn, sel_end);
    let live_out: Vec<(&String, &(String, bool))> = declared_inside
        .iter()
        .filter(|(name, _)| {
            after_reads_writes.0.contains(*name) || after_reads_writes.1.contains(*name)
        })
        .collect();

    if live_out.len() > 1 || (has_trailing_return && !live_out.is_empty()) {
        return None;
    }

    let params = build_live_in_params(&reads, &outer_locals);
    let container = enclosing_fn.parent().unwrap_or_else(|| root.clone());
    let fn_name = unique_function_name(&container, "extractedFunction");
    let fn_indent = line_indentation(source_text, usize::from(enclosing_fn.text_range().start()));
    let body_indent = format!("{fn_indent}    ");
    let insert_offset = usize::from(enclosing_fn.text_range().end());

    let suspend_kw = if is_suspend { "suspend " } else { "" };
    let params_str = format_kotlin_params(&params);
    let args_str = format_kotlin_args(&params);

    let reindented_body = reindent_block_snippet(source_text, sel_start, sel_end, &body_indent);

    let (return_suffix, extra_return_line, call_replacement) =
        if let Some((out_name, (out_type, _is_var))) = live_out.first() {
            let mutated_after = after_reads_writes.1.contains(*out_name);
            let kw = if mutated_after { "var" } else { "val" };
            let ret_ty = if out_type == "Unit" {
                String::new()
            } else {
                format!(": {out_type}")
            };
            (
                ret_ty,
                format!("\n{body_indent}return {out_name}"),
                format!("{kw} {out_name} = {fn_name}({args_str})"),
            )
        } else if has_trailing_return {
            let ret_ty = function_declared_return_type(&enclosing_fn)
                .filter(|t| t != "Unit")
                .map_or_else(String::new, |t| format!(": {t}"));
            (
                ret_ty,
                String::new(),
                format!("return {fn_name}({args_str})"),
            )
        } else {
            (
                String::new(),
                String::new(),
                format!("{fn_name}({args_str})"),
            )
        };

    let new_fn = format!(
        "\n\n{fn_indent}private {suspend_kw}fun {fn_name}({params_str}){return_suffix} {{\n{reindented_body}{extra_return_line}\n{fn_indent}}}"
    );

    let edits = vec![
        LspTextEdit {
            range: Range {
                start: offset_to_position(source_text, sel_start),
                end: offset_to_position(source_text, sel_end),
            },
            new_text: call_replacement,
        },
        LspTextEdit {
            range: Range {
                start: offset_to_position(source_text, insert_offset),
                end: offset_to_position(source_text, insert_offset),
            },
            new_text: new_fn,
        },
    ];

    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);

    Some(CodeAction {
        title: format!("Extract to function '{fn_name}'"),
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    })
}

// ---------------------------------------------------------------------------
// Selection & CST Helpers
// ---------------------------------------------------------------------------

fn trimmed_selection_offsets(source: &str, range: &Range) -> Option<(usize, usize)> {
    let start = position_to_offset(source, range.start).ok()? as usize;
    let end = position_to_offset(source, range.end).ok()? as usize;
    if start >= end || end > source.len() {
        return None;
    }
    let slice = source.get(start..end)?;
    let leading = slice.len() - slice.trim_start().len();
    let trailing = slice.len() - slice.trim_end().len();
    let trimmed_start = start + leading;
    let trimmed_end = end.saturating_sub(trailing);
    (trimmed_start < trimmed_end).then_some((trimmed_start, trimmed_end))
}

fn trimmed_node_bounds(node: &SyntaxNode) -> Option<(usize, usize)> {
    let mut tokens = node.descendants_with_tokens().filter_map(|el| match el {
        NodeOrToken::Token(tok) if !tok.kind().is_trivia() => Some(tok.text_range()),
        _ => None,
    });
    let first = tokens.next()?;
    let last = tokens.last().unwrap_or(first);
    Some((usize::from(first.start()), usize::from(last.end())))
}

const fn is_extractable_expr_kind(kind: K) -> bool {
    matches!(
        kind,
        K::BINARY_EXPR
            | K::UNARY_EXPR
            | K::CALL_EXPR
            | K::MEMBER_ACCESS_EXPR
            | K::SAFE_ACCESS_EXPR
            | K::ARRAY_ACCESS_EXPR
            | K::PAREN_EXPR
            | K::IF_EXPR
            | K::WHEN_EXPR
            | K::AS_EXPR
            | K::LITERAL_EXPR
            | K::LAMBDA_EXPR
            | K::TRY_EXPR
    )
}

fn find_exact_expression(
    root: &SyntaxNode,
    sel_start: usize,
    sel_end: usize,
) -> Option<SyntaxNode> {
    let mut best: Option<SyntaxNode> = None;
    for node in root.descendants() {
        if !is_extractable_expr_kind(node.kind()) {
            continue;
        }
        let Some((ns, ne)) = trimmed_node_bounds(&node) else {
            continue;
        };
        if ns == sel_start && ne == sel_end {
            // Prefer the outermost matching expression (e.g., `CALL_EXPR` over inner node
            // if both have the same bounds, though `EXPR_STMT` is excluded above).
            if best.is_none() {
                best = Some(node);
            }
        }
    }
    best
}

fn find_exact_statement_slice(
    root: &SyntaxNode,
    sel_start: usize,
    sel_end: usize,
) -> Option<(SyntaxNode, Vec<SyntaxNode>)> {
    for block in root.descendants().filter(|n| n.kind() == K::BLOCK) {
        let block_start = usize::from(block.text_range().start());
        let block_end = usize::from(block.text_range().end());
        if sel_start < block_start || sel_end > block_end {
            continue;
        }
        let children: Vec<SyntaxNode> = block.children().collect();
        let mut selected = Vec::new();
        for child in children {
            let Some((cs, ce)) = trimmed_node_bounds(&child) else {
                continue;
            };
            if cs >= sel_start && ce <= sel_end {
                selected.push(child);
            } else if ce > sel_start && cs < sel_end {
                // Partial overlap with a direct child of this block — keep descending
                // in case the selection sits inside a nested block.
                selected.clear();
                break;
            }
        }
        if !selected.is_empty() {
            let (first_start, _) = trimmed_node_bounds(selected.first()?)?;
            let (_, last_end) = trimmed_node_bounds(selected.last()?)?;
            if first_start == sel_start && last_end == sel_end {
                // Do not treat a single expression directly inside a non-statement context
                // as a statement slice unless it is genuinely a statement child of `BLOCK`.
                return Some((block, selected));
            }
        }
    }
    None
}

fn is_assignment_lhs(expr: &SyntaxNode) -> bool {
    let Some(parent) = expr.parent() else {
        return false;
    };
    if parent.kind() != K::BINARY_EXPR {
        return false;
    }
    let significant: Vec<_> = parent
        .children_with_tokens()
        .filter(|el| !el.kind().is_trivia())
        .collect();
    let is_first = matches!(
        significant.first(),
        Some(NodeOrToken::Node(n)) if n.text_range() == expr.text_range()
    );
    let is_assign = matches!(
        significant.get(1),
        Some(NodeOrToken::Token(tok))
            if matches!(
                tok.kind(),
                K::EQ | K::PLUSEQ | K::MINUSEQ | K::STAREQ | K::SLASHEQ | K::PERCENTEQ
            )
    );
    is_first && is_assign
}

fn is_standalone_statement_expr(expr: &SyntaxNode) -> bool {
    let Some(parent) = expr.parent() else {
        return false;
    };
    if parent.kind() == K::EXPR_STMT {
        return true;
    }
    if parent.kind() == K::BLOCK {
        // Inside a `BLOCK`, a direct child expression is a statement (unless it's the
        // value expression of an expression-oriented block like a lambda — still, extracting
        // the entire statement of a block into a variable is better handled as a no-op
        // unless inside `val`/`return`/call/etc.).
        return true;
    }
    false
}

fn enclosing_block_statement(node: &SyntaxNode) -> Option<SyntaxNode> {
    let mut current = node.clone();
    while let Some(parent) = current.parent() {
        if matches!(parent.kind(), K::BLOCK | K::LAMBDA_EXPR) {
            return Some(current);
        }
        current = parent;
    }
    None
}

fn enclosing_function(node: &SyntaxNode) -> Option<SyntaxNode> {
    let mut current = Some(node.clone());
    while let Some(n) = current {
        if n.kind() == K::FUNCTION_DECL {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

fn function_is_suspend(func: &SyntaxNode) -> bool {
    let has_suspend = |node: &SyntaxNode| {
        node.descendants_with_tokens().any(|el| {
            matches!(
                el,
                NodeOrToken::Token(tok) if tok.kind() == K::SUSPEND_KW
            )
        })
    };
    if func
        .children()
        .any(|c| c.kind() == K::MODIFIERS && has_suspend(&c))
    {
        return true;
    }
    let Some(parent) = func.parent() else {
        return false;
    };
    let mut preceding = false;
    for sibling in parent.children() {
        if sibling.kind() == K::MODIFIERS {
            preceding = has_suspend(&sibling);
        } else if sibling == *func {
            return preceding;
        } else {
            preceding = false;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Control-Flow & Dataflow Analysis
// ---------------------------------------------------------------------------

fn has_escaping_loop_jump(stmts: &[SyntaxNode]) -> bool {
    for stmt in stmts {
        for node in stmt.descendants() {
            if matches!(node.kind(), K::BREAK_EXPR | K::CONTINUE_EXPR) {
                // Check if there is a loop ancestor *within* `stmt`.
                let mut cur = node.parent();
                let mut enclosed_by_inner_loop = false;
                while let Some(anc) = cur {
                    if matches!(anc.kind(), K::FOR_EXPR | K::WHILE_EXPR | K::DO_WHILE_EXPR) {
                        enclosed_by_inner_loop = true;
                        break;
                    }
                    if anc == *stmt {
                        break;
                    }
                    cur = anc.parent();
                }
                if !enclosed_by_inner_loop {
                    return true;
                }
            }
        }
    }
    false
}

/// Returns `Some(true)` if the selection ends with a top-level `RETURN_EXPR` and has no
/// other returns; `Some(false)` if there are no returns; `None` if returns make extraction
/// unsafe (e.g., an early return inside an `if` branch).
fn validate_returns(stmts: &[SyntaxNode]) -> Option<bool> {
    let mut return_nodes = Vec::new();
    for stmt in stmts {
        for node in stmt.descendants() {
            if node.kind() == K::RETURN_EXPR {
                // Ignore returns inside nested lambdas or local functions.
                let inside_nested_callable = node
                    .ancestors()
                    .take_while(|a| a != stmt)
                    .any(|a| matches!(a.kind(), K::LAMBDA_EXPR | K::FUNCTION_DECL));
                if !inside_nested_callable {
                    return_nodes.push(node);
                }
            }
        }
    }
    if return_nodes.is_empty() {
        return Some(false);
    }
    let last = stmts.last()?;
    if return_nodes.len() == 1 && return_nodes[0] == *last {
        return Some(true);
    }
    None
}

/// Collects outer local variables & parameters visible before `sel_start`,
/// preserving declaration order with their inferred type.
fn collect_outer_locals(func: &SyntaxNode, sel_start: usize) -> Vec<(String, String)> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut scope_types: HashMap<String, String> = HashMap::new();

    // 1. Function parameters
    if let Some(param_list) = func.children().find(|c| c.kind() == K::PARAMETER_LIST) {
        for param in param_list.children().filter(|c| c.kind() == K::PARAMETER) {
            if let Some(name) = parameter_name(&param) {
                let ty = explicit_type_text(&param).unwrap_or_else(|| "Any".to_owned());
                if seen.insert(name.clone()) {
                    scope_types.insert(name.clone(), ty.clone());
                    ordered.push((name, ty));
                }
            }
        }
    }

    // 2. Local `PROPERTY_DECL`s declared strictly before `sel_start`
    for node in func.descendants() {
        if node.kind() != K::PROPERTY_DECL {
            continue;
        }
        if usize::from(node.text_range().end()) > sel_start {
            continue;
        }
        if let Some(name) = property_name(&node) {
            let ty = explicit_type_text(&node)
                .or_else(|| infer_property_init_type(&node, &scope_types))
                .unwrap_or_else(|| "Any".to_owned());
            scope_types.insert(name.clone(), ty.clone());
            if seen.insert(name.clone()) {
                ordered.push((name, ty));
            }
        }
    }

    ordered
}

fn collect_visible_types(func: &SyntaxNode, sel_start: usize) -> HashMap<String, String> {
    collect_outer_locals(func, sel_start).into_iter().collect()
}

fn collect_declared_locals_in_nodes(
    stmts: &[SyntaxNode],
    outer_locals: &[(String, String)],
) -> HashMap<String, (String, bool)> {
    let mut scope_types: HashMap<String, String> = outer_locals.iter().cloned().collect();
    let mut declared = HashMap::new();
    for stmt in stmts {
        if stmt.kind() != K::PROPERTY_DECL {
            continue;
        }
        let Some(name) = property_name(stmt) else {
            continue;
        };
        let is_var = stmt
            .children_with_tokens()
            .any(|el| matches!(el, NodeOrToken::Token(t) if t.kind() == K::VAR_KW));
        let ty = explicit_type_text(stmt)
            .or_else(|| infer_property_init_type(stmt, &scope_types))
            .unwrap_or_else(|| "Any".to_owned());
        scope_types.insert(name.clone(), ty.clone());
        declared.insert(name, (ty, is_var));
    }
    declared
}

/// Collects `(reads, writes)` identifier sets across `nodes`.
fn collect_identifier_reads_and_writes(nodes: &[SyntaxNode]) -> (Vec<String>, HashSet<String>) {
    let mut reads = Vec::new();
    let mut reads_seen = HashSet::new();
    let mut writes = HashSet::new();

    for root in nodes {
        for el in root.descendants_with_tokens() {
            let NodeOrToken::Token(tok) = el else {
                continue;
            };
            if !matches!(tok.kind(), K::IDENT | K::BACKTICK_IDENT) {
                continue;
            }
            if is_non_value_ident(&tok) {
                continue;
            }
            let name = tok.text().trim_matches('`').to_owned();
            if is_write_target(&tok) {
                writes.insert(name);
            } else if reads_seen.insert(name.clone()) {
                reads.push(name);
            }
        }
    }

    (reads, writes)
}

fn collect_uses_after(
    func: &SyntaxNode,
    after_offset: usize,
) -> (HashSet<String>, HashSet<String>) {
    let mut reads = HashSet::new();
    let mut writes = HashSet::new();
    let threshold = TextSize::from(after_offset as u32);

    for el in func.descendants_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        if tok.text_range().start() < threshold {
            continue;
        }
        if !matches!(tok.kind(), K::IDENT | K::BACKTICK_IDENT) {
            continue;
        }
        if is_non_value_ident(&tok) {
            continue;
        }
        let name = tok.text().trim_matches('`').to_owned();
        if is_write_target(&tok) {
            writes.insert(name);
        } else {
            reads.insert(name);
        }
    }

    (reads, writes)
}

fn is_non_value_ident(tok: &SyntaxToken) -> bool {
    // 1. Member selector after `.`, `?.`, or `::`.
    let mut prev = tok.prev_token();
    while let Some(p) = prev {
        if !p.kind().is_trivia() {
            if matches!(p.kind(), K::DOT | K::SAFE_CALL | K::COLONCOLON) {
                return true;
            }
            break;
        }
        prev = p.prev_token();
    }

    // 2. Type reference / annotation / declaration name itself.
    if let Some(parent) = tok.parent() {
        if matches!(
            parent.kind(),
            K::TYPE_REF
                | K::ANNOTATION
                | K::PARAMETER
                | K::TYPE_PARAMETER
                | K::CLASS_DECL
                | K::FUNCTION_DECL
        ) {
            return true;
        }
        if parent.kind() == K::PROPERTY_DECL {
            // Identifier before `:` or `=` is the declared property name, not a read.
            for el in parent.children_with_tokens() {
                match el {
                    NodeOrToken::Token(t) if matches!(t.kind(), K::EQ | K::BY_KW) => break,
                    NodeOrToken::Token(t) if t.text_range() == tok.text_range() => return true,
                    _ => {}
                }
            }
        }
        // Named argument label: `foo(bar = 1)` where `BINARY_EXPR` sits directly inside `CALL_EXPR`.
        if parent.kind() == K::BINARY_EXPR
            && parent.parent().is_some_and(|gp| gp.kind() == K::CALL_EXPR)
        {
            let sig: Vec<_> = parent
                .children_with_tokens()
                .filter(|el| !el.kind().is_trivia())
                .collect();
            if matches!(sig.first(), Some(NodeOrToken::Token(t)) if t.text_range() == tok.text_range())
                && matches!(sig.get(1), Some(NodeOrToken::Token(t)) if t.kind() == K::EQ)
            {
                return true;
            }
        }
    }

    false
}

fn is_write_target(tok: &SyntaxToken) -> bool {
    let Some(parent) = tok.parent() else {
        return false;
    };
    if parent.kind() == K::BINARY_EXPR {
        let sig: Vec<_> = parent
            .children_with_tokens()
            .filter(|el| !el.kind().is_trivia())
            .collect();
        let is_first = matches!(sig.first(), Some(NodeOrToken::Token(t)) if t.text_range() == tok.text_range());
        let is_assign = matches!(
            sig.get(1),
            Some(NodeOrToken::Token(t))
                if matches!(
                    t.kind(),
                    K::EQ | K::PLUSEQ | K::MINUSEQ | K::STAREQ | K::SLASHEQ | K::PERCENTEQ
                )
        );
        if is_first && is_assign {
            return true;
        }
    }
    if parent.kind() == K::UNARY_EXPR {
        return parent.children_with_tokens().any(|el| {
            matches!(el, NodeOrToken::Token(t) if matches!(t.kind(), K::PLUSPLUS | K::MINUSMINUS))
        });
    }
    false
}

fn build_live_in_params(
    reads: &[String],
    outer_locals: &[(String, String)],
) -> Vec<(String, String)> {
    let read_set: HashSet<&str> = reads.iter().map(String::as_str).collect();
    outer_locals
        .iter()
        .filter(|(name, _)| read_set.contains(name.as_str()))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Type Inference Helpers
// ---------------------------------------------------------------------------

fn infer_property_init_type(
    prop: &SyntaxNode,
    scope_types: &HashMap<String, String>,
) -> Option<String> {
    let mut seen_eq = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == K::EQ => seen_eq = true,
            NodeOrToken::Node(node) if seen_eq => return infer_expr_type(&node, scope_types),
            NodeOrToken::Token(tok) if seen_eq && !tok.kind().is_trivia() => {
                return infer_token_type(&tok, scope_types);
            }
            _ => {}
        }
    }
    None
}

fn infer_token_type(tok: &SyntaxToken, scope_types: &HashMap<String, String>) -> Option<String> {
    Some(match tok.kind() {
        K::INT_LITERAL => "Int".to_owned(),
        K::LONG_LITERAL => "Long".to_owned(),
        K::FLOAT_LITERAL => "Float".to_owned(),
        K::DOUBLE_LITERAL => "Double".to_owned(),
        K::STRING_LITERAL | K::RAW_STRING_LITERAL => "String".to_owned(),
        K::CHAR_LITERAL => "Char".to_owned(),
        K::TRUE_KW | K::FALSE_KW => "Boolean".to_owned(),
        K::IDENT | K::BACKTICK_IDENT => {
            let name = tok.text().trim_matches('`');
            return scope_types.get(name).cloned();
        }
        _ => return None,
    })
}

fn infer_expr_type(node: &SyntaxNode, scope_types: &HashMap<String, String>) -> Option<String> {
    match node.kind() {
        K::LITERAL_EXPR => {
            let tok = node.children_with_tokens().find_map(|el| match el {
                NodeOrToken::Token(t) if !t.kind().is_trivia() => Some(t),
                _ => None,
            })?;
            infer_token_type(&tok, scope_types)
        }
        K::PAREN_EXPR => {
            let inner = node.children_with_tokens().find(|el| {
                !el.kind().is_trivia() && !matches!(el.kind(), K::L_PAREN | K::R_PAREN)
            })?;
            match inner {
                NodeOrToken::Node(n) => infer_expr_type(&n, scope_types),
                NodeOrToken::Token(t) => infer_token_type(&t, scope_types),
            }
        }
        K::BINARY_EXPR => {
            let sig: Vec<_> = node
                .children_with_tokens()
                .filter(|el| !el.kind().is_trivia())
                .collect();
            if sig.len() < 3 {
                return None;
            }
            let op = match &sig[1] {
                NodeOrToken::Token(t) => t.kind(),
                _ => return None,
            };
            match op {
                K::EQEQ
                | K::BANGEQ
                | K::EQEQEQ
                | K::BANGEQEQ
                | K::LT
                | K::GT
                | K::LTEQ
                | K::GTEQ
                | K::AMPAMP
                | K::PIPEPIPE
                | K::IS_KW
                | K::NOT_IS
                | K::IN_KW
                | K::NOT_IN => Some("Boolean".to_owned()),
                K::PLUS | K::MINUS | K::STAR | K::SLASH | K::PERCENT => {
                    let lhs = infer_element_type(&sig[0], scope_types);
                    let rhs = infer_element_type(&sig[2], scope_types);
                    promote_binary_type(op, lhs.as_deref(), rhs.as_deref())
                }
                K::ELVIS => infer_element_type(&sig[2], scope_types).or_else(|| {
                    infer_element_type(&sig[0], scope_types)
                        .map(|t| t.trim_end_matches('?').to_owned())
                }),
                _ => None,
            }
        }
        K::UNARY_EXPR => {
            let sig: Vec<_> = node
                .children_with_tokens()
                .filter(|el| !el.kind().is_trivia())
                .collect();
            if sig
                .iter()
                .any(|el| matches!(el, NodeOrToken::Token(t) if t.kind() == K::BANG))
            {
                return Some("Boolean".to_owned());
            }
            if sig
                .iter()
                .any(|el| matches!(el, NodeOrToken::Token(t) if t.kind() == K::NOT_NULL))
            {
                return infer_element_type(sig.first()?, scope_types)
                    .map(|t| t.trim_end_matches('?').to_owned());
            }
            sig.iter()
                .find_map(|el| infer_element_type(el, scope_types))
        }
        K::AS_EXPR => {
            let type_node = node.children().find(|c| c.kind() == K::TYPE_REF)?;
            let base = type_node.text().to_string().trim().to_owned();
            let is_safe = node
                .children_with_tokens()
                .any(|el| matches!(el, NodeOrToken::Token(t) if t.kind() == K::SAFE_CAST));
            if is_safe && !base.ends_with('?') {
                Some(format!("{base}?"))
            } else {
                Some(base)
            }
        }
        K::CALL_EXPR => {
            // Constructor call (`Foo(...)`) or common stdlib factory (`listOf`, `mapOf`, ...).
            let callee = node
                .children_with_tokens()
                .find(|el| !el.kind().is_trivia())?;
            if let NodeOrToken::Token(tok) = callee {
                let name = tok.text().trim_matches('`');
                if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    return Some(name.to_owned());
                }
                return match name {
                    "listOf" | "emptyList" => Some("List<Any>".to_owned()),
                    "mutableListOf" => Some("MutableList<Any>".to_owned()),
                    "setOf" | "emptySet" => Some("Set<Any>".to_owned()),
                    "mutableSetOf" => Some("MutableSet<Any>".to_owned()),
                    "mapOf" | "emptyMap" => Some("Map<Any, Any>".to_owned()),
                    "mutableMapOf" => Some("MutableMap<Any, Any>".to_owned()),
                    _ => None,
                };
            }
            None
        }
        _ => None,
    }
}

fn infer_element_type(
    el: &NodeOrToken<SyntaxNode, SyntaxToken>,
    scope_types: &HashMap<String, String>,
) -> Option<String> {
    match el {
        NodeOrToken::Node(n) => infer_expr_type(n, scope_types),
        NodeOrToken::Token(t) => infer_token_type(t, scope_types),
    }
}

fn promote_binary_type(op: K, lhs: Option<&str>, rhs: Option<&str>) -> Option<String> {
    if op == K::PLUS && (lhs == Some("String") || rhs == Some("String")) {
        return Some("String".to_owned());
    }
    for candidate in ["Double", "Float", "Long", "Int"] {
        if lhs == Some(candidate) || rhs == Some(candidate) {
            return Some(candidate.to_owned());
        }
    }
    lhs.or(rhs).map(str::to_owned)
}

fn function_declared_return_type(func: &SyntaxNode) -> Option<String> {
    let mut after_params = false;
    let mut seen_colon = false;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Node(n) if n.kind() == K::PARAMETER_LIST => after_params = true,
            NodeOrToken::Token(t) if after_params && t.kind() == K::COLON => seen_colon = true,
            NodeOrToken::Token(t) if after_params && t.kind() == K::EQ => break,
            NodeOrToken::Node(n) if after_params && n.kind() == K::BLOCK => break,
            NodeOrToken::Node(n)
                if seen_colon && matches!(n.kind(), K::TYPE_REF | K::FUNCTION_TYPE) =>
            {
                let text = n.text().to_string().trim().to_owned();
                return (!text.is_empty()).then_some(text);
            }
            _ => {}
        }
    }
    None
}

fn explicit_type_text(decl: &SyntaxNode) -> Option<String> {
    let mut seen_colon = false;
    for el in decl.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == K::COLON => seen_colon = true,
            NodeOrToken::Token(t) if matches!(t.kind(), K::EQ | K::BY_KW) => break,
            NodeOrToken::Node(n)
                if seen_colon && matches!(n.kind(), K::TYPE_REF | K::FUNCTION_TYPE) =>
            {
                let text = n.text().to_string().trim().to_owned();
                return (!text.is_empty()).then_some(text);
            }
            _ => {}
        }
    }
    None
}

fn parameter_name(param: &SyntaxNode) -> Option<String> {
    for el in param.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == K::COLON => break,
            NodeOrToken::Token(t) if matches!(t.kind(), K::IDENT | K::BACKTICK_IDENT) => {
                return Some(t.text().trim_matches('`').to_owned());
            }
            _ => {}
        }
    }
    None
}

fn property_name(prop: &SyntaxNode) -> Option<String> {
    let mut seen_kw = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if matches!(t.kind(), K::VAL_KW | K::VAR_KW) => seen_kw = true,
            NodeOrToken::Token(t) if matches!(t.kind(), K::COLON | K::EQ | K::BY_KW) => break,
            NodeOrToken::Token(t)
                if seen_kw && matches!(t.kind(), K::IDENT | K::BACKTICK_IDENT) =>
            {
                return Some(t.text().trim_matches('`').to_owned());
            }
            _ => {}
        }
    }
    None
}

fn function_name(func: &SyntaxNode) -> Option<String> {
    let mut name = None;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Node(n) if n.kind() == K::PARAMETER_LIST => break,
            NodeOrToken::Token(t) if matches!(t.kind(), K::IDENT | K::BACKTICK_IDENT) => {
                name = Some(t.text().trim_matches('`').to_owned());
            }
            _ => {}
        }
    }
    name
}

// ---------------------------------------------------------------------------
// Naming & Formatting Helpers
// ---------------------------------------------------------------------------

fn collect_declared_names(scope: &SyntaxNode) -> HashSet<String> {
    let mut names = HashSet::new();
    for node in scope.descendants() {
        match node.kind() {
            K::PROPERTY_DECL => {
                if let Some(name) = property_name(&node) {
                    names.insert(name);
                }
            }
            K::PARAMETER => {
                if let Some(name) = parameter_name(&node) {
                    names.insert(name);
                }
            }
            _ => {}
        }
    }
    names
}

fn unique_identifier(base: &str, used: &HashSet<String>) -> String {
    if !used.contains(base) {
        return base.to_owned();
    }
    let mut i = 2;
    loop {
        let candidate = format!("{base}{i}");
        if !used.contains(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

fn unique_function_name(container: &SyntaxNode, base: &str) -> String {
    let used: HashSet<String> = container
        .children()
        .filter(|c| c.kind() == K::FUNCTION_DECL)
        .filter_map(|f| function_name(&f))
        .collect();
    unique_identifier(base, &used)
}

fn format_kotlin_params(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(name, ty)| format!("{name}: {ty}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_kotlin_args(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn line_indentation(source: &str, offset: usize) -> String {
    let clamped = offset.min(source.len());
    let line_start = source[..clamped].rfind('\n').map_or(0, |p| p + 1);
    source[line_start..clamped]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn reindent_block_snippet(
    source: &str,
    sel_start: usize,
    sel_end: usize,
    target_indent: &str,
) -> String {
    let line_start = source[..sel_start].rfind('\n').map_or(0, |p| p + 1);
    let first_indent: String = source[line_start..sel_start]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let snippet = &source[sel_start..sel_end];

    snippet
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            if line.trim().is_empty() {
                String::new()
            } else if idx == 0 {
                format!("{target_indent}{line}")
            } else {
                let stripped = line
                    .strip_prefix(&first_indent)
                    .unwrap_or(line.trim_start());
                format!("{target_indent}{stripped}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_kotlin_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "break"
            | "class"
            | "continue"
            | "do"
            | "else"
            | "false"
            | "for"
            | "fun"
            | "if"
            | "in"
            | "interface"
            | "is"
            | "null"
            | "object"
            | "package"
            | "return"
            | "super"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typealias"
            | "typeof"
            | "val"
            | "var"
            | "when"
            | "while"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Position;

    fn apply_edits(source: &str, edits: &[LspTextEdit]) -> String {
        let mut sorted: Vec<&LspTextEdit> = edits.iter().collect();
        sorted.sort_by(|a, b| {
            b.range
                .start
                .line
                .cmp(&a.range.start.line)
                .then_with(|| b.range.start.character.cmp(&a.range.start.character))
        });
        let mut out = source.to_owned();
        for edit in sorted {
            let start = position_to_offset(&out, edit.range.start).unwrap() as usize;
            let end = position_to_offset(&out, edit.range.end).unwrap() as usize;
            out.replace_range(start..end, &edit.new_text);
        }
        out
    }

    fn range_of(source: &str, needle: &str) -> Range {
        let start = source.find(needle).expect("needle in source");
        let end = start + needle.len();
        Range {
            start: offset_to_position(source, start),
            end: offset_to_position(source, end),
        }
    }

    #[test]
    fn extract_kotlin_variable_from_expression() {
        let source = "fun calc(a: Int, b: Int): Int {\n    return a * 2 + b\n}\n";
        let uri = Url::parse("file:///Calc.kt").unwrap();
        let range = range_of(source, "a * 2");

        let action = extract_kotlin_variable(&range, &uri, source).expect("extract variable");
        assert_eq!(action.kind, Some(CodeActionKind::REFACTOR_EXTRACT));
        let edits = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .and_then(|c| c.get(&uri))
            .expect("edits");
        let updated = apply_edits(source, edits);
        assert!(
            updated.contains("    val "),
            "expected val decl:\n{updated}"
        );
        assert!(
            updated.contains("= a * 2\n"),
            "expected initializer:\n{updated}"
        );
        assert!(
            updated.contains("return "),
            "expected return preserved:\n{updated}"
        );
        assert!(
            hyperion_kotlin::parse(&updated).errors.is_empty(),
            "refactored Kotlin must parse cleanly:\n{updated}"
        );
    }

    #[test]
    fn extract_kotlin_function_from_expression_infers_params_and_return() {
        let source = "class Calc {\n    fun total(price: Int, tax: Int): Int {\n        return price + tax\n    }\n}\n";
        let uri = Url::parse("file:///Calc.kt").unwrap();
        let range = range_of(source, "price + tax");

        let action = extract_kotlin_function(&range, &uri, source).expect("extract function");
        let edits = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .and_then(|c| c.get(&uri))
            .expect("edits");
        let updated = apply_edits(source, edits);
        assert!(
            updated.contains("return extractedFunction(price, tax)"),
            "expected call site:\n{updated}"
        );
        assert!(
            updated
                .contains("private fun extractedFunction(price: Int, tax: Int): Int = price + tax"),
            "expected extracted function:\n{updated}"
        );
        assert!(
            hyperion_kotlin::parse(&updated).errors.is_empty(),
            "refactored Kotlin must parse cleanly:\n{updated}"
        );
    }

    #[test]
    fn extract_kotlin_function_preserves_suspend_and_live_out() {
        let source = "suspend fun load(userId: String): String {\n    val prefix = \"user-\"\n    val key = prefix + userId\n    return key\n}\n";
        let uri = Url::parse("file:///Loader.kt").unwrap();
        let snippet = "val prefix = \"user-\"\n    val key = prefix + userId";
        let range = range_of(source, snippet);

        let action = extract_kotlin_function(&range, &uri, source).expect("extract function");
        let edits = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .and_then(|c| c.get(&uri))
            .expect("edits");
        let updated = apply_edits(source, edits);
        assert!(
            updated.contains("val key = extractedFunction(userId)"),
            "expected live-out call:\n{updated}"
        );
        assert!(
            updated.contains("private suspend fun extractedFunction(userId: String): String"),
            "expected suspend preserved and return type inferred:\n{updated}"
        );
        assert!(
            updated.contains("return key"),
            "expected live-out return:\n{updated}"
        );
        assert!(
            hyperion_kotlin::parse(&updated).errors.is_empty(),
            "refactored Kotlin must parse cleanly:\n{updated}"
        );
    }

    #[test]
    fn extract_kotlin_function_rejects_escaping_break() {
        let source =
            "fun loop(n: Int) {\n    for (i in 0..n) {\n        if (i == 3) break\n    }\n}\n";
        let uri = Url::parse("file:///Loop.kt").unwrap();
        let range = range_of(source, "if (i == 3) break");
        assert!(extract_kotlin_function(&range, &uri, source).is_none());
    }

    #[test]
    fn extract_kotlin_variable_rejects_empty_cursor_range() {
        let source = "fun f() { val x = 1 + 2 }\n";
        let uri = Url::parse("file:///F.kt").unwrap();
        let range = Range::new(Position::new(0, 18), Position::new(0, 18));
        assert!(extract_kotlin_variable(&range, &uri, source).is_none());
    }
}
