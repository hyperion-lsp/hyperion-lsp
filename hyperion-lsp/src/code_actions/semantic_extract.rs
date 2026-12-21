// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Semantic CST- and scope-aware Java extract refactorings.
//!
//! Backs `Extract Variable` and `Extract Method` code actions with real
//! `hyperion-parser` CST boundary validation, local/parameter/field type
//! lookup, live-in parameter inference, single live-out return detection,
//! `static` context preservation, and control-flow safety checks.

use std::collections::{HashMap, HashSet};

use hyperion_parser::lexer::Lexer;
use hyperion_parser::modifiers::declaration_modifiers;
use hyperion_parser::parser::Parser;
use hyperion_parser::syntax::{
    AstNode, LocalVarDecl, MethodDecl, Param, SyntaxKind, SyntaxNode, Type,
};
use rowan::{NodeOrToken, TextRange, TextSize};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, Range, TextEdit as LspTextEdit, Url, WorkspaceEdit,
};

use super::extractors::generate_variable_name_from_expr;
use super::utils::{declarators, declared_type_text, position_to_offset};
use crate::position_utils::offset_to_position;

pub(super) fn parse_java(source: &str) -> SyntaxNode {
    let tokens: Vec<_> = Lexer::new(source).collect();
    let (green, _errors) = Parser::parse(tokens);
    SyntaxNode::new_root(green)
}

/// Semantic `Extract Variable` code action for a Java selection.
pub fn extract_variable_semantic(
    range: &Range,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let (sel_start, sel_end) = trimmed_selection_offsets(source_text, range)?;
    let selected_text = source_text.get(sel_start..sel_end)?;
    if selected_text.len() < 3 {
        return None;
    }

    let root = parse_java(source_text);
    let expr = find_exact_expression(&root, sel_start, sel_end)?;

    // Do not extract the LHS of an assignment or a standalone expression statement.
    if is_assignment_lhs(&expr) {
        return None;
    }
    if expr
        .parent()
        .is_some_and(|p| p.kind() == SyntaxKind::EXPR_STMT)
    {
        return None;
    }

    // Must sit inside a statement that is a direct child of a `BLOCK_STMT`.
    let enclosing_stmt = enclosing_block_statement(&expr)?;
    // The declaration goes before that statement, so the expression must be
    // evaluated there exactly once.
    if !is_evaluated_once_with_statement(&expr, &enclosing_stmt) {
        return None;
    }
    let (stmt_start, _) = trimmed_node_bounds(&enclosing_stmt)?;

    let enclosing_member = enclosing_executable_member(&expr);
    let enclosing_type = enclosing_type_decl(&expr);
    let scope_types = collect_visible_types(
        enclosing_type.as_ref(),
        enclosing_member.as_ref(),
        sel_start,
    );
    let used_names = collect_member_var_names(enclosing_member.as_ref());

    let base_name = generate_variable_name_from_expr(selected_text);
    let var_name = unique_identifier(&base_name, &used_names);
    let inferred_type =
        infer_cst_expr_type(&expr, &scope_types).unwrap_or_else(|| "var".to_owned());

    let line_start = source_text[..stmt_start]
        .rfind('\n')
        .map_or(0, |pos| pos + 1);
    let prefix_on_line = &source_text[line_start..stmt_start];

    let (insert_offset, var_declaration) = if prefix_on_line.chars().all(|c| c == ' ' || c == '\t')
    {
        (
            line_start,
            format!("{prefix_on_line}{inferred_type} {var_name} = {selected_text};\n"),
        )
    } else {
        (
            stmt_start,
            format!("{inferred_type} {var_name} = {selected_text}; "),
        )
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

/// Semantic `Extract Method` code action for a Java statement sequence or expression.
pub fn extract_method_semantic(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let (sel_start, sel_end) = trimmed_selection_offsets(source_text, range)?;
    let selected_text = source_text.get(sel_start..sel_end)?;
    if selected_text.len() < 3 {
        return None;
    }

    let root = parse_java(source_text);

    // First try statement-sequence extraction; if the selection is a single expression,
    // fall back to expression extraction.
    if let Some((block, stmts)) = find_exact_statement_slice(&root, sel_start, sel_end) {
        return extract_statements_as_method(&block, &stmts, sel_start, sel_end, uri, source_text);
    }

    if let Some(expr) = find_exact_expression(&root, sel_start, sel_end) {
        return extract_expression_as_method(&expr, sel_start, sel_end, uri, source_text);
    }

    None
}

/// What the extracted method must repeat from the method it is cut out of.
struct ExtractedSignature {
    /// `<T extends Comparable<T>> `, or empty.
    type_params: String,
    /// ` throws IOException`, or empty.
    throws: String,
}

/// The `throws` clause and type parameters the new method needs, or `None`
/// when the selection cannot be moved without an analysis this code lacks.
///
/// * A member of an anonymous class or enum constant body is not a member of
///   the enclosing declared type, where the new method would be inserted.
/// * Inside a `try` with a `catch`, the selection may throw an exception that
///   handler catches; a method that does not declare it would not compile.
///   Elsewhere the exceptions the selection can throw are exactly those the
///   enclosing method declares, so its `throws` clause is repeated.
/// * A type variable of the method is only in scope in the method.
fn extracted_signature(
    member: &SyntaxNode,
    type_node: &SyntaxNode,
    selection: &[SyntaxNode],
    used_types: &str,
) -> Option<ExtractedSignature> {
    if member.parent().as_ref() != Some(type_node) {
        return None;
    }
    let first = selection.first()?;
    let inside_handler = first
        .ancestors()
        .take_while(|ancestor| ancestor != member)
        .any(|ancestor| {
            matches!(
                ancestor.kind(),
                SyntaxKind::TRY_STMT | SyntaxKind::TRY_WITH_RESOURCES_STMT
            ) && ancestor
                .children()
                .any(|child| child.kind() == SyntaxKind::CATCH_CLAUSE)
        });
    if inside_handler {
        return None;
    }
    let throws = member
        .children()
        .find(|child| child.kind() == SyntaxKind::THROWS_CLAUSE)
        .map(|clause| format!(" {}", clause.text().to_string().trim()))
        .unwrap_or_default();

    let method_type_params = type_parameter_names(member);
    let mut type_params = String::new();
    if !method_type_params.is_empty() {
        let mut words: HashSet<String> = used_types
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(str::to_owned)
            .collect();
        for node in selection {
            for token in node
                .descendants_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .filter(|token| token.kind().is_identifier())
            {
                words.insert(token.text().to_owned());
            }
        }
        if method_type_params.iter().any(|name| words.contains(name)) {
            if member.kind() != SyntaxKind::METHOD_DECL {
                return None;
            }
            let list = member
                .children()
                .find(|child| child.kind() == SyntaxKind::TYPE_PARAM_LIST)?;
            type_params = format!("{} ", list.text().to_string().trim());
        }
    }
    Some(ExtractedSignature {
        type_params,
        throws,
    })
}

fn extract_expression_as_method(
    expr: &SyntaxNode,
    sel_start: usize,
    sel_end: usize,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    if is_assignment_lhs(expr) {
        return None;
    }

    let enclosing_member = enclosing_executable_member(expr)?;
    let enclosing_type = enclosing_type_decl(&enclosing_member)?;
    let is_static = member_is_static(&enclosing_member);

    let scope_types =
        collect_visible_types(Some(&enclosing_type), Some(&enclosing_member), sel_start);
    let return_type = infer_cst_expr_type(expr, &scope_types)?;
    if return_type == "var" || return_type == "void" {
        return None;
    }

    let outer_locals = collect_outer_locals(&enclosing_member, sel_start, &scope_types);
    let (reads, writes) = collect_identifier_reads_and_writes(std::slice::from_ref(expr));

    // Do not extract expressions that mutate an outer local variable.
    if writes.iter().any(|name| outer_locals.contains_key(name)) {
        return None;
    }

    let params = resolve_live_in_params(&reads, &outer_locals)?;
    let used_types = format!("{return_type} {}", format_params(&params));
    let signature = extracted_signature(
        &enclosing_member,
        &enclosing_type,
        std::slice::from_ref(expr),
        &used_types,
    )?;
    let method_name = unique_method_name(&enclosing_type, "extractedMethod");
    let insert_offset = enclosing_type_closing_brace(&enclosing_type)?;
    let method_indent = member_indentation(source_text, &enclosing_member);
    let static_kw = if is_static { "static " } else { "" };
    let params_str = format_params(&params);
    let args_str = format_args(&params);
    let expr_text = source_text.get(sel_start..sel_end)?;
    let ExtractedSignature {
        type_params,
        throws,
    } = signature;

    let new_method = format!(
        "\n{method_indent}private {static_kw}{type_params}{return_type} {method_name}({params_str}){throws} {{\n{method_indent}    return {expr_text};\n{method_indent}}}\n"
    );
    let call_expr = format!("{method_name}({args_str})");

    let insert_pos = offset_to_position(source_text, insert_offset);
    let replace_range = Range {
        start: offset_to_position(source_text, sel_start),
        end: offset_to_position(source_text, sel_end),
    };

    let mut changes = HashMap::new();
    changes.insert(
        uri.clone(),
        vec![
            LspTextEdit {
                range: Range {
                    start: insert_pos,
                    end: insert_pos,
                },
                new_text: new_method,
            },
            LspTextEdit {
                range: replace_range,
                new_text: call_expr,
            },
        ],
    );

    Some(CodeAction {
        title: format!("Extract method '{method_name}'"),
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

fn extract_statements_as_method(
    _block: &SyntaxNode,
    stmts: &[SyntaxNode],
    sel_start: usize,
    sel_end: usize,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let first_stmt = stmts.first()?;
    let enclosing_member = enclosing_executable_member(first_stmt)?;
    let enclosing_type = enclosing_type_decl(&enclosing_member)?;
    let is_static = member_is_static(&enclosing_member);

    // Control-flow safety: reject break/continue targeting an enclosing loop/switch outside selection.
    if has_escaping_branch(stmts) {
        return None;
    }

    let has_return = stmts.iter().any(contains_direct_return);
    let has_code_after = has_statements_after_in_member(&enclosing_member, sel_end);
    if has_return && has_code_after {
        return None;
    }

    let scope_types =
        collect_visible_types(Some(&enclosing_type), Some(&enclosing_member), sel_start);
    let outer_locals = collect_outer_locals(&enclosing_member, sel_start, &scope_types);
    let declared_inside = collect_declared_locals_in_nodes(stmts, &scope_types);
    let declared_inside_names: HashSet<&str> = declared_inside
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();

    let (reads, writes) = collect_identifier_reads_and_writes(stmts);

    // Live-in: outer locals referenced (read or written) inside the selection.
    let mut live_in_names = Vec::new();
    let mut seen_in = HashSet::new();
    for name in reads.iter().chain(writes.iter()) {
        if outer_locals.contains_key(name)
            && !declared_inside_names.contains(name.as_str())
            && seen_in.insert(name.clone())
        {
            live_in_names.push(name.clone());
        }
    }
    let params = resolve_live_in_params(&live_in_names, &outer_locals)?;

    // Live-out: variables declared inside or outer locals mutated inside that are read after sel_end.
    let referenced_after = collect_identifiers_after(&enclosing_member, sel_end);
    // A selection inside a loop runs again after it: whatever it assigns can
    // be read by the next iteration even if nothing after it mentions the name.
    let inside_loop = first_stmt
        .ancestors()
        .take_while(|ancestor| ancestor != &enclosing_member)
        .any(|ancestor| {
            matches!(
                ancestor.kind(),
                SyntaxKind::FOR_STMT
                    | SyntaxKind::FOREACH_STMT
                    | SyntaxKind::WHILE_STMT
                    | SyntaxKind::DO_WHILE_STMT
            )
        });
    let inside_try = first_stmt
        .ancestors()
        .take_while(|ancestor| ancestor != &enclosing_member)
        .any(|ancestor| {
            matches!(
                ancestor.kind(),
                SyntaxKind::TRY_STMT | SyntaxKind::TRY_WITH_RESOURCES_STMT
            )
        });
    let mut live_out: Vec<(String, String, bool)> = Vec::new();
    let mut seen_out = HashSet::new();

    for (name, ty) in &declared_inside {
        if referenced_after.contains(name) && seen_out.insert(name.clone()) {
            live_out.push((name.clone(), ty.clone(), true));
        }
    }
    for name in &writes {
        if outer_locals.contains_key(name) && !declared_inside_names.contains(name.as_str()) {
            // The call passes the variable by value, which javac only accepts
            // when it is definitely assigned there (JLS 16).
            if !declared_locals_are_initialized_before(&enclosing_member, name, sel_start) {
                return None;
            }
            // An exception thrown half way would skip the assignment of the
            // returned value, which a handler of the enclosing try could see.
            if inside_try {
                return None;
            }
            if (referenced_after.contains(name) || inside_loop) && seen_out.insert(name.clone()) {
                let ty = outer_locals.get(name)?.clone();
                live_out.push((name.clone(), ty, false));
            }
        }
    }

    // Java cannot return multiple variables.
    if live_out.len() > 1 {
        return None;
    }
    if has_return && !live_out.is_empty() {
        return None;
    }

    let method_name = unique_method_name(&enclosing_type, "extractedMethod");
    let insert_offset = enclosing_type_closing_brace(&enclosing_type)?;
    let method_indent = member_indentation(source_text, &enclosing_member);
    let static_kw = if is_static { "static " } else { "" };
    let params_str = format_params(&params);
    let args_str = format_args(&params);

    let selected_text = source_text.get(sel_start..sel_end)?;
    let body_indent = format!("{method_indent}    ");
    let reindented_body = reindent_block(source_text, sel_start, selected_text, &body_indent);

    let (return_type, extra_return_line, replacement_call) = if has_return {
        let enclosing_ret = enclosing_method_return_type(&enclosing_member)?;
        let call = if enclosing_ret == "void" {
            format!("{method_name}({args_str});")
        } else {
            format!("return {method_name}({args_str});")
        };
        (enclosing_ret, None, call)
    } else if let Some((var_name, var_type, was_declared_inside)) = live_out.first() {
        if var_type == "var" {
            return None;
        }
        let call = if *was_declared_inside {
            format!("{var_type} {var_name} = {method_name}({args_str});")
        } else {
            format!("{var_name} = {method_name}({args_str});")
        };
        (
            var_type.clone(),
            Some(format!("\n{body_indent}return {var_name};")),
            call,
        )
    } else {
        (
            "void".to_owned(),
            None,
            format!("{method_name}({args_str});"),
        )
    };

    let trailing_return = extra_return_line.unwrap_or_default();
    let used_types = format!("{return_type} {params_str}");
    let ExtractedSignature {
        type_params,
        throws,
    } = extracted_signature(&enclosing_member, &enclosing_type, stmts, &used_types)?;
    let new_method = format!(
        "\n{method_indent}private {static_kw}{type_params}{return_type} {method_name}({params_str}){throws} {{\n{reindented_body}{trailing_return}\n{method_indent}}}\n"
    );

    let insert_pos = offset_to_position(source_text, insert_offset);
    let replace_range = Range {
        start: offset_to_position(source_text, sel_start),
        end: offset_to_position(source_text, sel_end),
    };

    let mut changes = HashMap::new();
    changes.insert(
        uri.clone(),
        vec![
            LspTextEdit {
                range: Range {
                    start: insert_pos,
                    end: insert_pos,
                },
                new_text: new_method,
            },
            LspTextEdit {
                range: replace_range,
                new_text: replacement_call,
            },
        ],
    );

    Some(CodeAction {
        title: format!("Extract method '{method_name}'"),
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
// CST navigation & range helpers
// ---------------------------------------------------------------------------

pub(super) fn trimmed_selection_offsets(source: &str, range: &Range) -> Option<(usize, usize)> {
    let raw_start = position_to_offset(source, range.start).ok()? as usize;
    let raw_end = position_to_offset(source, range.end).ok()? as usize;
    if raw_end <= raw_start || raw_end > source.len() {
        return None;
    }
    let slice = source.get(raw_start..raw_end)?;
    let lead = slice.len() - slice.trim_start().len();
    let trail = slice.len() - slice.trim_end().len();
    let start = raw_start + lead;
    let end = raw_end.saturating_sub(trail);
    (end > start).then_some((start, end))
}

fn trimmed_node_bounds(node: &SyntaxNode) -> Option<(usize, usize)> {
    let mut first: Option<TextSize> = None;
    let mut last: Option<TextSize> = None;
    for tok in node
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
    {
        if tok.kind().is_trivia() {
            continue;
        }
        let r = tok.text_range();
        if first.is_none() {
            first = Some(r.start());
        }
        last = Some(r.end());
    }
    Some((usize::from(first?), usize::from(last?)))
}

pub(super) const fn is_extractable_expr_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::BINARY_EXPR
            | SyntaxKind::UNARY_EXPR
            | SyntaxKind::TERNARY_EXPR
            | SyntaxKind::METHOD_CALL_EXPR
            | SyntaxKind::FIELD_ACCESS_EXPR
            | SyntaxKind::ARRAY_ACCESS_EXPR
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::CAST_EXPR
            | SyntaxKind::INSTANCEOF_EXPR
            | SyntaxKind::PATTERN_INSTANCEOF_EXPR
            | SyntaxKind::PAREN_EXPR
            | SyntaxKind::LITERAL_EXPR
            | SyntaxKind::NAME_EXPR
            | SyntaxKind::SWITCH_EXPR
            | SyntaxKind::LAMBDA_EXPR
    )
}

const fn is_statement_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::LOCAL_VAR_DECL
            | SyntaxKind::EXPR_STMT
            | SyntaxKind::IF_STMT
            | SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::FOREACH_STMT
            | SyntaxKind::SWITCH_STMT
            | SyntaxKind::TRY_STMT
            | SyntaxKind::TRY_WITH_RESOURCES_STMT
            | SyntaxKind::SYNCHRONIZED_STMT
            | SyntaxKind::RETURN_STMT
            | SyntaxKind::THROW_STMT
            | SyntaxKind::BREAK_STMT
            | SyntaxKind::CONTINUE_STMT
            | SyntaxKind::ASSERT_STMT
            | SyntaxKind::LABELED_STMT
            | SyntaxKind::BLOCK_STMT
    )
}

pub(super) fn find_exact_expression(
    root: &SyntaxNode,
    start: usize,
    end: usize,
) -> Option<SyntaxNode> {
    let target = TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32));
    let mut best: Option<SyntaxNode> = None;
    for node in root.descendants() {
        if !node.text_range().contains_range(target) {
            continue;
        }
        if !is_extractable_expr_kind(node.kind()) {
            continue;
        }
        if trimmed_node_bounds(&node) == Some((start, end)) {
            // Prefer the deepest (most specific) expression node matching the exact span.
            best = Some(node);
        }
    }
    best
}

fn find_exact_statement_slice(
    root: &SyntaxNode,
    start: usize,
    end: usize,
) -> Option<(SyntaxNode, Vec<SyntaxNode>)> {
    let target = TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32));
    let mut best_block: Option<SyntaxNode> = None;
    for node in root.descendants() {
        if node.kind() == SyntaxKind::BLOCK_STMT && node.text_range().contains_range(target) {
            best_block = Some(node);
        }
    }
    let block = best_block?;

    let mut selected = Vec::new();
    for child in block.children() {
        if !is_statement_kind(child.kind()) {
            continue;
        }
        let Some((cs, ce)) = trimmed_node_bounds(&child) else {
            continue;
        };
        if ce <= start || cs >= end {
            continue;
        }
        // Selection must not cut through the middle of a statement.
        if cs < start || ce > end {
            return None;
        }
        selected.push(child);
    }

    if selected.is_empty() {
        return None;
    }
    let (first_s, _) = trimmed_node_bounds(selected.first()?)?;
    let (_, last_e) = trimmed_node_bounds(selected.last()?)?;
    if first_s != start || last_e != end {
        return None;
    }
    Some((block, selected))
}

/// True when `expr` is the left-hand side of an assignment.
///
/// The parser opens `ASSIGNMENT_EXPR` after it has parsed the left-hand side,
/// so the node holds only the operator and the right-hand side and the
/// left-hand side is the sibling just before it.
pub(super) fn is_assignment_lhs(expr: &SyntaxNode) -> bool {
    expr.next_sibling()
        .is_some_and(|next| next.kind() == SyntaxKind::ASSIGNMENT_EXPR)
}

/// True when `expr` runs exactly once whenever `stmt` starts, before anything
/// else in `stmt` that could change its value or whether it may run.
///
/// Not so for the right operand of `&&` / `||` (JLS 15.23, 15.24: skipped by
/// the left operand), a branch of `?:` (JLS 15.25), the condition of a loop
/// (JLS 14.12, 14.13, 14.14: evaluated again every iteration), the body of a
/// lambda (JLS 15.27: runs when the lambda is called, with its parameters) or
/// the result of a switch rule.
fn is_evaluated_once_with_statement(expr: &SyntaxNode, stmt: &SyntaxNode) -> bool {
    let mut child = expr.clone();
    while child != *stmt {
        let Some(parent) = child.parent() else {
            return false;
        };
        let is_first_operand = parent.children().next().as_ref() == Some(&child);
        match parent.kind() {
            SyntaxKind::BINARY_EXPR => {
                let short_circuits = parent
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .any(|tok| matches!(tok.kind(), SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE));
                if short_circuits && !is_first_operand {
                    return false;
                }
            }
            SyntaxKind::TERNARY_EXPR if !is_first_operand => return false,
            SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::CASE_CLAUSE
            | SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT => return false,
            _ => {}
        }
        child = parent;
    }
    true
}

fn enclosing_block_statement(node: &SyntaxNode) -> Option<SyntaxNode> {
    let mut current = Some(node.clone());
    while let Some(n) = current {
        if is_statement_kind(n.kind()) {
            if n.parent()
                .is_some_and(|p| p.kind() == SyntaxKind::BLOCK_STMT)
            {
                return Some(n);
            }
            return None;
        }
        if matches!(
            n.kind(),
            SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::FIELD_DECL
                | SyntaxKind::CLASS_DECL
        ) {
            return None;
        }
        current = n.parent();
    }
    None
}

pub(super) fn enclosing_executable_member(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::STATIC_INIT
                | SyntaxKind::INSTANCE_INIT
        )
    })
}

pub(super) fn enclosing_type_decl(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::CLASS_DECL | SyntaxKind::ENUM_DECL | SyntaxKind::RECORD_DECL
        )
    })
}

pub(super) fn member_is_static(member: &SyntaxNode) -> bool {
    if member.kind() == SyntaxKind::STATIC_INIT {
        return true;
    }
    declaration_modifiers(member).has(SyntaxKind::STATIC_KW)
}

fn enclosing_method_return_type(member: &SyntaxNode) -> Option<String> {
    match member.kind() {
        SyntaxKind::METHOD_DECL => {
            let decl = MethodDecl::cast(member.clone())?;
            if let Some(ty) = decl.return_type() {
                Some(ty.syntax().text().to_string().trim().to_owned())
            } else {
                Some("void".to_owned())
            }
        }
        SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::STATIC_INIT | SyntaxKind::INSTANCE_INIT => {
            Some("void".to_owned())
        }
        _ => None,
    }
}

fn enclosing_type_closing_brace(type_node: &SyntaxNode) -> Option<usize> {
    type_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|tok| tok.kind() == SyntaxKind::R_BRACE)
        .last()
        .map(|tok| usize::from(tok.text_range().start()))
}

fn member_indentation(source: &str, member: &SyntaxNode) -> String {
    let start = member
        .prev_sibling()
        .filter(|sib| sib.kind() == SyntaxKind::MODIFIER_LIST)
        .and_then(|sib| trimmed_node_bounds(&sib))
        .or_else(|| trimmed_node_bounds(member))
        .map_or(0, |(s, _)| s);
    let line_start = source[..start].rfind('\n').map_or(0, |p| p + 1);
    let indent: String = source[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    if indent.is_empty() {
        "    ".to_owned()
    } else {
        indent
    }
}

/// Move `selected` (which starts at `sel_start` in `source`) to `target_indent`.
///
/// The selection usually starts mid-line, after its own indentation, so the
/// first line carries none; the other lines lose the indentation of the line
/// the selection starts on.
fn reindent_block(source: &str, sel_start: usize, selected: &str, target_indent: &str) -> String {
    let line_start = source[..sel_start].rfind('\n').map_or(0, |p| p + 1);
    let prefix = &source[line_start..sel_start];
    let continuation_indent = || {
        selected
            .lines()
            .skip(1)
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0)
    };
    let base_indent = if prefix.chars().all(|c| c == ' ' || c == '\t') {
        prefix.len()
    } else {
        continuation_indent()
    };

    selected
        .lines()
        .enumerate()
        .map(|(index, line)| {
            if line.trim().is_empty() {
                return String::new();
            }
            let leading = line.len() - line.trim_start().len();
            let stripped = if index == 0 {
                line.trim_start()
            } else {
                &line[leading.min(base_indent)..]
            };
            format!("{target_indent}{stripped}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Scope, type inference & data-flow helpers
// ---------------------------------------------------------------------------

/// Record the declared return type of every method of `type_node` that a call
/// by name and argument count identifies, under the key `name/arity`
/// (`next/0`), which no variable can have.
///
/// A call is only resolved when nothing else could be meant: the method is the
/// only one of that name and arity, it is not generic, its return type does not
/// use a type parameter of the class, and the class inherits nothing (a
/// superclass or interface may declare an overload that the call selects).
fn record_method_return_types(type_node: &SyntaxNode, types: &mut HashMap<String, String>) {
    let inherits = type_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .any(|token| {
            matches!(
                token.kind(),
                SyntaxKind::EXTENDS_KW | SyntaxKind::IMPLEMENTS_KW
            )
        });
    if inherits {
        return;
    }
    let class_type_params = type_parameter_names(type_node);
    let mut count: HashMap<String, usize> = HashMap::new();
    let mut candidates: Vec<(String, String)> = Vec::new();
    for method in type_node
        .children()
        .filter(|child| child.kind() == SyntaxKind::METHOD_DECL)
    {
        let Some(name) = MethodDecl::cast(method.clone()).and_then(|decl| decl.name()) else {
            continue;
        };
        let arity = method
            .children()
            .find(|child| child.kind() == SyntaxKind::PARAM_LIST)
            .map_or(0, |params| {
                params
                    .children()
                    .filter(|child| child.kind() == SyntaxKind::PARAM)
                    .count()
            });
        let key = format!("{}/{arity}", name.text());
        *count.entry(key.clone()).or_default() += 1;
        let Some(return_type) = declared_type_text(&method) else {
            continue;
        };
        let generic = method
            .children()
            .any(|child| child.kind() == SyntaxKind::TYPE_PARAM_LIST);
        let uses_class_type_param = return_type
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| class_type_params.iter().any(|param| param == word));
        if return_type != "void" && !generic && !uses_class_type_param {
            candidates.push((key, return_type));
        }
    }
    for (key, return_type) in candidates {
        if count.get(&key) == Some(&1) {
            types.insert(key, return_type);
        }
    }
}

/// The names of the type parameters a class or method declares.
pub(super) fn type_parameter_names(declaration: &SyntaxNode) -> Vec<String> {
    declaration
        .children()
        .find(|child| child.kind() == SyntaxKind::TYPE_PARAM_LIST)
        .map(|list| {
            list.children()
                .filter(|child| child.kind() == SyntaxKind::TYPE_PARAM)
                .filter_map(|param| {
                    param
                        .children_with_tokens()
                        .filter_map(NodeOrToken::into_token)
                        .find(|token| token.kind().is_identifier())
                        .map(|token| token.text().to_owned())
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn collect_visible_types(
    enclosing_type: Option<&SyntaxNode>,
    enclosing_member: Option<&SyntaxNode>,
    before_offset: usize,
) -> HashMap<String, String> {
    let mut types = HashMap::new();

    if let Some(type_node) = enclosing_type {
        record_method_return_types(type_node, &mut types);
        for child in type_node.children() {
            if child.kind() == SyntaxKind::FIELD_DECL {
                if let Some(ty_text) = declared_type_text(&child) {
                    for (name, extra_dimensions) in declarators(&child) {
                        types.insert(
                            name.text().to_owned(),
                            format!("{ty_text}{}", "[]".repeat(extra_dimensions)),
                        );
                    }
                }
            }
        }
    }

    if let Some(member) = enclosing_member {
        for (name, ty) in collect_outer_locals(member, before_offset, &types) {
            types.insert(name, ty);
        }
    }

    types
}

fn collect_outer_locals(
    member: &SyntaxNode,
    before_offset: usize,
    base_types: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut locals = HashMap::new();
    let mut running_scope = base_types.clone();

    for node in member.descendants() {
        let start = usize::from(node.text_range().start());
        if start >= before_offset {
            continue;
        }
        match node.kind() {
            SyntaxKind::PARAM => {
                // A parameter is visible where its method, lambda or catch clause is.
                let scope = node.parent().and_then(|list| list.parent());
                if !scope_contains(scope.as_ref(), before_offset) {
                    continue;
                }
                if let (Some(base), Some((name, extra_dimensions))) = (
                    declared_type_text(&node),
                    declarators(&node).into_iter().next(),
                ) {
                    // `String... xs` is a `String[]` inside the method.
                    let variadic = if node
                        .children_with_tokens()
                        .any(|element| element.kind() == SyntaxKind::ELLIPSIS)
                    {
                        "[]"
                    } else {
                        ""
                    };
                    let ty_text = format!("{base}{variadic}{}", "[]".repeat(extra_dimensions));
                    let name_text = name.text().to_owned();
                    locals.insert(name_text.clone(), ty_text.clone());
                    running_scope.insert(name_text, ty_text);
                }
            }
            SyntaxKind::LOCAL_VAR_DECL => {
                // A local ends with its block: `int i` of an earlier loop is
                // not a variable at the selection.
                if !scope_contains(node.parent().as_ref(), before_offset) {
                    continue;
                }
                extract_local_var_bindings(&node, &running_scope, &mut locals);
                for (k, v) in &locals {
                    running_scope.insert(k.clone(), v.clone());
                }
            }
            SyntaxKind::FOREACH_STMT => {
                if !scope_contains(Some(&node), before_offset) {
                    continue;
                }
                if let Some(ty_text) = declared_type_text(&node) {
                    if let Some(name) = node
                        .children_with_tokens()
                        .filter_map(NodeOrToken::into_token)
                        .find(|t| t.kind().is_identifier())
                    {
                        locals.insert(name.text().to_owned(), ty_text.clone());
                        running_scope.insert(name.text().to_owned(), ty_text);
                    }
                }
            }
            _ => {}
        }
    }

    locals
}

fn scope_contains(scope: Option<&SyntaxNode>, offset: usize) -> bool {
    scope.is_some_and(|scope| {
        let range = scope.text_range();
        usize::from(range.start()) <= offset && offset <= usize::from(range.end())
    })
}

fn declared_locals_are_initialized_before(
    member: &SyntaxNode,
    name: &str,
    before_offset: usize,
) -> bool {
    let mut initialized = false;
    for node in member.descendants() {
        if usize::from(node.text_range().start()) >= before_offset {
            continue;
        }
        match node.kind() {
            SyntaxKind::PARAM => {
                let scope = node.parent().and_then(|list| list.parent());
                if scope_contains(scope.as_ref(), before_offset)
                    && Param::cast(node)
                        .and_then(|param| param.name())
                        .is_some_and(|param| param.text() == name)
                {
                    initialized = true;
                }
            }
            SyntaxKind::FOREACH_STMT => {
                if scope_contains(Some(&node), before_offset)
                    && node
                        .children_with_tokens()
                        .filter_map(NodeOrToken::into_token)
                        .find(|tok| tok.kind().is_identifier())
                        .is_some_and(|var| var.text() == name)
                {
                    initialized = true;
                }
            }
            SyntaxKind::LOCAL_VAR_DECL => {
                if !scope_contains(node.parent().as_ref(), before_offset) {
                    continue;
                }
                let mut tokens = node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .filter(|tok| !tok.kind().is_trivia())
                    .peekable();
                while let Some(tok) = tokens.next() {
                    if tok.kind().is_identifier() && tok.text() == name {
                        while tokens
                            .next_if(|next| {
                                matches!(next.kind(), SyntaxKind::L_BRACKET | SyntaxKind::R_BRACKET)
                            })
                            .is_some()
                        {}
                        initialized = tokens
                            .peek()
                            .is_some_and(|next| next.kind() == SyntaxKind::EQ);
                    }
                }
            }
            _ => {}
        }
    }
    initialized
}

fn collect_declared_locals_in_nodes(
    nodes: &[SyntaxNode],
    scope_types: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut running = scope_types.clone();

    for root in nodes {
        for node in root.descendants() {
            if node.kind() != SyntaxKind::LOCAL_VAR_DECL {
                continue;
            }
            // Only collect declarations at the top level of the selected statements
            // (a variable declared inside an inner `if`/`for` block cannot be live-out).
            if node.parent().is_some_and(|p| {
                p.kind() == SyntaxKind::BLOCK_STMT && nodes.iter().any(|s| s == &node)
            }) || nodes.iter().any(|s| s == &node)
            {
                let mut found = HashMap::new();
                extract_local_var_bindings(&node, &running, &mut found);
                for (name, ty) in found {
                    running.insert(name.clone(), ty.clone());
                    if seen.insert(name.clone()) {
                        ordered.push((name, ty));
                    }
                }
            }
        }
    }

    ordered
}

fn extract_local_var_bindings(
    node: &SyntaxNode,
    scope_types: &HashMap<String, String>,
    out: &mut HashMap<String, String>,
) {
    let Some(decl) = LocalVarDecl::cast(node.clone()) else {
        return;
    };
    let declared_ty = declared_type_text(node);
    let resolved_ty = match declared_ty.as_deref() {
        Some("var") | None => node
            .children()
            .find(|c| is_extractable_expr_kind(c.kind()))
            .and_then(|init| infer_cst_expr_type(&init, scope_types))
            .unwrap_or_else(|| "var".to_owned()),
        Some(ty) => ty.to_owned(),
    };
    let _ = decl;
    for (name, extra_dimensions) in declarators(node) {
        out.insert(
            name.text().to_owned(),
            format!("{resolved_ty}{}", "[]".repeat(extra_dimensions)),
        );
    }
}

pub(super) fn collect_member_var_names(member: Option<&SyntaxNode>) -> HashSet<String> {
    let mut names = HashSet::new();
    let Some(member) = member else {
        return names;
    };
    for node in member.descendants() {
        match node.kind() {
            SyntaxKind::PARAM => {
                if let Some(name) = Param::cast(node).and_then(|p| p.name()) {
                    names.insert(name.text().to_owned());
                }
            }
            SyntaxKind::LOCAL_VAR_DECL => {
                if let Some(decl) = LocalVarDecl::cast(node) {
                    for name in decl.names() {
                        names.insert(name.text().to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    names
}

pub(super) fn unique_identifier(base: &str, used: &HashSet<String>) -> String {
    if !used.contains(base) {
        return base.to_owned();
    }
    for n in 1..1000 {
        let candidate = format!("{base}{n}");
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    format!("{base}_extracted")
}

fn unique_method_name(type_node: &SyntaxNode, base: &str) -> String {
    let mut existing = HashSet::new();
    for child in type_node.children() {
        if let Some(method) = MethodDecl::cast(child) {
            if let Some(name) = method.name() {
                existing.insert(name.text().to_owned());
            }
        }
    }
    unique_identifier(base, &existing)
}

pub(super) fn infer_cst_expr_type(
    expr: &SyntaxNode,
    scope_types: &HashMap<String, String>,
) -> Option<String> {
    match expr.kind() {
        SyntaxKind::PAREN_EXPR => expr
            .children()
            .find(|c| is_extractable_expr_kind(c.kind()))
            .and_then(|inner| infer_cst_expr_type(&inner, scope_types)),
        SyntaxKind::LITERAL_EXPR => {
            let text = expr.text().to_string();
            let t = text.trim();
            if t.starts_with('"') {
                Some("String".to_owned())
            } else if t.starts_with('\'') {
                Some("char".to_owned())
            } else if t == "true" || t == "false" {
                Some("boolean".to_owned())
            } else if t == "null" {
                None
            } else if t.ends_with(['L', 'l']) {
                Some("long".to_owned())
            } else if t.ends_with(['f', 'F']) {
                Some("float".to_owned())
            } else if t.contains('.') || t.ends_with(['d', 'D']) {
                Some("double".to_owned())
            } else if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                Some("int".to_owned())
            } else {
                None
            }
        }
        SyntaxKind::NAME_EXPR => {
            let text = expr.text().to_string();
            let t = text.trim();
            scope_types.get(t).cloned()
        }
        SyntaxKind::CAST_EXPR | SyntaxKind::NEW_EXPR => expr
            .children()
            .find_map(Type::cast)
            .map(|ty| ty.syntax().text().to_string().trim().to_owned()),
        SyntaxKind::INSTANCEOF_EXPR | SyntaxKind::PATTERN_INSTANCEOF_EXPR => {
            Some("boolean".to_owned())
        }
        SyntaxKind::UNARY_EXPR => {
            let has_bang = expr
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .any(|tok| tok.kind() == SyntaxKind::BANG);
            if has_bang {
                Some("boolean".to_owned())
            } else {
                // JLS 15.15: unary `+ - ~` promote `char`, `short` and `byte` to
                // `int`; `++` and `--` keep the operand's type.
                let promotes = expr
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .any(|tok| {
                        matches!(
                            tok.kind(),
                            SyntaxKind::PLUS | SyntaxKind::MINUS | SyntaxKind::TILDE
                        )
                    });
                let inner = expr
                    .children()
                    .find(|c| is_extractable_expr_kind(c.kind()))
                    .and_then(|inner| infer_cst_expr_type(&inner, scope_types));
                match inner.as_deref() {
                    Some("char" | "short" | "byte") if promotes => Some("int".to_owned()),
                    _ => inner,
                }
            }
        }
        SyntaxKind::BINARY_EXPR => {
            let op = expr
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|tok| {
                    matches!(
                        tok.kind(),
                        SyntaxKind::EQ_EQ
                            | SyntaxKind::BANG_EQ
                            | SyntaxKind::LT
                            | SyntaxKind::LT_EQ
                            | SyntaxKind::GT
                            | SyntaxKind::GT_EQ
                            | SyntaxKind::AMP_AMP
                            | SyntaxKind::PIPE_PIPE
                            | SyntaxKind::PLUS
                            | SyntaxKind::MINUS
                            | SyntaxKind::STAR
                            | SyntaxKind::SLASH
                            | SyntaxKind::PERCENT
                            | SyntaxKind::AMP
                            | SyntaxKind::PIPE
                            | SyntaxKind::CARET
                            | SyntaxKind::SHL
                            | SyntaxKind::SHR
                            | SyntaxKind::USHR
                    )
                })
                .map(|t| t.kind());
            match op {
                Some(
                    SyntaxKind::EQ_EQ
                    | SyntaxKind::BANG_EQ
                    | SyntaxKind::LT
                    | SyntaxKind::LT_EQ
                    | SyntaxKind::GT
                    | SyntaxKind::GT_EQ
                    | SyntaxKind::AMP_AMP
                    | SyntaxKind::PIPE_PIPE,
                ) => Some("boolean".to_owned()),
                _ => {
                    let mut operands = expr
                        .children()
                        .filter(|c| is_extractable_expr_kind(c.kind()));
                    let lhs = operands
                        .next()
                        .and_then(|n| infer_cst_expr_type(&n, scope_types));
                    let rhs = operands
                        .next()
                        .and_then(|n| infer_cst_expr_type(&n, scope_types));
                    // JLS 15.19: a shift has the promoted type of its left operand alone.
                    if matches!(
                        op,
                        Some(SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR)
                    ) {
                        return promote_numeric_type(lhs.as_deref(), None);
                    }
                    if op == Some(SyntaxKind::PLUS)
                        && (lhs.as_deref() == Some("String") || rhs.as_deref() == Some("String"))
                    {
                        return Some("String".to_owned());
                    }
                    // JLS 15.17: with one operand of unknown type the result could be
                    // any wider numeric type, so no type is claimed.
                    if lhs.is_none() || rhs.is_none() {
                        return None;
                    }
                    promote_numeric_type(lhs.as_deref(), rhs.as_deref())
                }
            }
        }
        // JLS 10.7: `array.length` is an int.
        SyntaxKind::FIELD_ACCESS_EXPR => {
            let receiver = expr.children().next()?;
            let is_length = expr
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .any(|tok| tok.kind() == SyntaxKind::IDENT && tok.text() == "length");
            let receiver_type = infer_cst_expr_type(&receiver, scope_types)?;
            (is_length && receiver_type.ends_with("[]")).then(|| "int".to_owned())
        }
        // JLS 15.10.3: indexing removes one dimension.
        SyntaxKind::ARRAY_ACCESS_EXPR => {
            let receiver = expr.children().next()?;
            infer_cst_expr_type(&receiver, scope_types)?
                .strip_suffix("[]")
                .map(str::to_owned)
        }
        SyntaxKind::TERNARY_EXPR => {
            let mut branches = expr
                .children()
                .filter(|c| is_extractable_expr_kind(c.kind()));
            let _cond = branches.next();
            let then_ty = branches
                .next()
                .and_then(|n| infer_cst_expr_type(&n, scope_types));
            let else_ty = branches
                .next()
                .and_then(|n| infer_cst_expr_type(&n, scope_types));
            // JLS 15.25: equal types give that type, two numeric types their
            // promotion; anything else needs boxing rules this does not model.
            match (then_ty, else_ty) {
                (Some(a), Some(b)) if a == b => Some(a),
                (Some(a), Some(b)) => promote_numeric_type(Some(&a), Some(&b))
                    .filter(|_| is_numeric_name(&a) && is_numeric_name(&b)),
                _ => None,
            }
        }
        SyntaxKind::METHOD_CALL_EXPR => {
            if let Some(callee) = expr.children().next().filter(|first| {
                first.kind() == SyntaxKind::NAME_EXPR && is_unqualified_callee(first)
            }) {
                let arity = expr
                    .children()
                    .find(|child| child.kind() == SyntaxKind::ARG_LIST)
                    .map_or(0, |args| args.children().count());
                let key = format!("{}/{arity}", callee.text().to_string().trim());
                return scope_types.get(&key).cloned();
            }
            let text = expr.text().to_string();
            let trimmed = text.trim();
            if trimmed.ends_with(".toString()") {
                Some("String".to_owned())
            } else if trimmed.ends_with(".length()")
                || trimmed.ends_with(".size()")
                || trimmed.ends_with(".hashCode()")
            {
                Some("int".to_owned())
            } else if trimmed.ends_with(".isEmpty()")
                || trimmed.contains(".equals(")
                || trimmed.contains(".startsWith(")
                || trimmed.contains(".endsWith(")
                || trimmed.contains(".contains(")
            {
                Some("boolean".to_owned())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_numeric_name(ty: &str) -> bool {
    matches!(
        ty,
        "double" | "float" | "long" | "int" | "short" | "byte" | "char"
    )
}

fn promote_numeric_type(lhs: Option<&str>, rhs: Option<&str>) -> Option<String> {
    let rank = |t: &str| match t {
        "double" | "Double" => Some((4, "double")),
        "float" | "Float" => Some((3, "float")),
        "long" | "Long" => Some((2, "long")),
        "int" | "Integer" | "short" | "Short" | "byte" | "Byte" | "char" | "Character" => {
            Some((1, "int"))
        }
        _ => None,
    };
    match (lhs.and_then(rank), rhs.and_then(rank)) {
        (Some((r1, t1)), Some((r2, t2))) => Some(if r1 >= r2 { t1 } else { t2 }.to_owned()),
        (Some((_, t)), None) | (None, Some((_, t))) => Some(t.to_owned()),
        (None, None) => None,
    }
}

fn collect_identifier_reads_and_writes(nodes: &[SyntaxNode]) -> (Vec<String>, Vec<String>) {
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    let mut seen_reads = HashSet::new();
    let mut seen_writes = HashSet::new();

    for root in nodes {
        for node in root.descendants() {
            match node.kind() {
                SyntaxKind::ASSIGNMENT_EXPR => {
                    if let Some(lhs) = node
                        .prev_sibling()
                        .filter(|lhs| lhs.kind() == SyntaxKind::NAME_EXPR)
                    {
                        let name = lhs.text().to_string().trim().to_owned();
                        if !name.is_empty() && seen_writes.insert(name.clone()) {
                            writes.push(name.clone());
                        }
                        // Compound assignments (`+=`, `-=`, etc.) also read the LHS.
                        let is_compound = node
                            .children_with_tokens()
                            .filter_map(NodeOrToken::into_token)
                            .any(|tok| {
                                matches!(
                                    tok.kind(),
                                    SyntaxKind::PLUS_EQ
                                        | SyntaxKind::MINUS_EQ
                                        | SyntaxKind::STAR_EQ
                                        | SyntaxKind::SLASH_EQ
                                        | SyntaxKind::PERCENT_EQ
                                        | SyntaxKind::AMP_EQ
                                        | SyntaxKind::PIPE_EQ
                                        | SyntaxKind::CARET_EQ
                                        | SyntaxKind::SHL_EQ
                                        | SyntaxKind::SHR_EQ
                                        | SyntaxKind::USHR_EQ
                                )
                            });
                        if is_compound && seen_reads.insert(name.clone()) {
                            reads.push(name);
                        }
                    }
                }
                SyntaxKind::UNARY_EXPR => {
                    let is_inc_dec = node
                        .children_with_tokens()
                        .filter_map(NodeOrToken::into_token)
                        .any(|tok| {
                            matches!(tok.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
                        });
                    if is_inc_dec {
                        if let Some(target) =
                            node.children().find(|c| c.kind() == SyntaxKind::NAME_EXPR)
                        {
                            let name = target.text().to_string().trim().to_owned();
                            if !name.is_empty() {
                                if seen_writes.insert(name.clone()) {
                                    writes.push(name.clone());
                                }
                                if seen_reads.insert(name.clone()) {
                                    reads.push(name);
                                }
                            }
                        }
                    }
                }
                SyntaxKind::NAME_EXPR => {
                    if is_assignment_lhs(&node) {
                        continue;
                    }
                    // Skip the name of an unqualified call (`foo` in `foo()`). The
                    // first child of `xs.add()` is the receiver `xs`, a variable
                    // that must be passed on: it is followed by a dot.
                    if is_unqualified_callee(&node) {
                        continue;
                    }
                    let name = node.text().to_string().trim().to_owned();
                    if !name.is_empty() && seen_reads.insert(name.clone()) {
                        reads.push(name);
                    }
                }
                _ => {}
            }
        }
    }

    (reads, writes)
}

pub(super) fn is_unqualified_callee(name: &SyntaxNode) -> bool {
    let Some(call) = name
        .parent()
        .filter(|parent| parent.kind() == SyntaxKind::METHOD_CALL_EXPR)
    else {
        return false;
    };
    if call.children().next().as_ref() != Some(name) {
        return false;
    }
    let mut following = name.next_sibling_or_token();
    while let Some(element) = following {
        if !element.kind().is_trivia() {
            return element.kind() != SyntaxKind::DOT;
        }
        following = element.next_sibling_or_token();
    }
    true
}

fn collect_identifiers_after(member: &SyntaxNode, after_offset: usize) -> HashSet<String> {
    let mut ids = HashSet::new();
    for node in member.descendants() {
        if usize::from(node.text_range().start()) < after_offset {
            continue;
        }
        if node.kind() == SyntaxKind::NAME_EXPR {
            let name = node.text().to_string().trim().to_owned();
            if !name.is_empty() {
                ids.insert(name);
            }
        }
    }
    ids
}

fn resolve_live_in_params(
    names: &[String],
    outer_locals: &HashMap<String, String>,
) -> Option<Vec<(String, String)>> {
    let mut params = Vec::new();
    for name in names {
        let Some(ty) = outer_locals.get(name) else {
            continue;
        };
        if ty == "var" {
            return None;
        }
        params.push((ty.clone(), name.clone()));
    }
    Some(params)
}

fn format_params(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(ty, name)| format!("{ty} {name}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_args(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn has_escaping_branch(stmts: &[SyntaxNode]) -> bool {
    for stmt in stmts {
        let stmt_range = stmt.text_range();
        for node in stmt.descendants() {
            if !matches!(
                node.kind(),
                SyntaxKind::BREAK_STMT | SyntaxKind::CONTINUE_STMT
            ) {
                continue;
            }
            let has_inner_target = node.ancestors().skip(1).any(|anc| {
                stmt_range.contains_range(anc.text_range())
                    && matches!(
                        anc.kind(),
                        SyntaxKind::FOR_STMT
                            | SyntaxKind::FOREACH_STMT
                            | SyntaxKind::WHILE_STMT
                            | SyntaxKind::DO_WHILE_STMT
                            | SyntaxKind::SWITCH_STMT
                            | SyntaxKind::SWITCH_EXPR
                    )
            });
            if !has_inner_target {
                return true;
            }
        }
    }
    false
}

fn contains_direct_return(stmt: &SyntaxNode) -> bool {
    for node in stmt.descendants() {
        if node.kind() != SyntaxKind::RETURN_STMT {
            continue;
        }
        let inside_nested_callable = node.ancestors().skip(1).any(|anc| {
            stmt.text_range().contains_range(anc.text_range())
                && matches!(
                    anc.kind(),
                    SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL | SyntaxKind::CLASS_DECL
                )
        });
        if !inside_nested_callable {
            return true;
        }
    }
    false
}

fn has_statements_after_in_member(member: &SyntaxNode, after_offset: usize) -> bool {
    for node in member.descendants() {
        if !is_statement_kind(node.kind()) {
            continue;
        }
        if let Some((start, _)) = trimmed_node_bounds(&node) {
            if start >= after_offset {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_edits(source: &str, action: &CodeAction) -> String {
        let edits = action
            .edit
            .as_ref()
            .unwrap()
            .changes
            .as_ref()
            .unwrap()
            .values()
            .next()
            .unwrap();
        let mut indexed: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                (
                    position_to_offset(source, e.range.start).unwrap() as usize,
                    position_to_offset(source, e.range.end).unwrap() as usize,
                    e.new_text.as_str(),
                )
            })
            .collect();
        indexed.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut out = source.to_owned();
        for (start, end, text) in indexed {
            out.replace_range(start..end, text);
        }
        out
    }

    #[test]
    fn extract_variable_infers_typed_expression_and_avoids_name_collision() {
        let source = "class Foo {\n    void bar(int x) {\n        int extracted = 1;\n        int total = x + 2;\n    }\n}\n";
        let start = source.find("x + 2").unwrap();
        let end = start + "x + 2".len();
        let range = Range::new(
            offset_to_position(source, start),
            offset_to_position(source, end),
        );
        let uri = Url::parse("file:///Foo.java").unwrap();

        let action = extract_variable_semantic(&range, &uri, source).expect("extract variable");
        assert!(
            action.disabled.is_none(),
            "extract variable must be enabled"
        );
        let updated = apply_edits(source, &action);
        assert!(
            updated.contains("int extracted1 = x + 2;"),
            "should infer `int` and avoid colliding with `extracted`, got:\n{updated}"
        );
        assert!(
            updated.contains("int total = extracted1;"),
            "should replace expression with new variable, got:\n{updated}"
        );
    }

    #[test]
    fn extract_method_infers_typed_parameters_static_context_and_single_return() {
        let source = "class Calc {\n    static void run(int base) {\n        int x = base + 1;\n        int y = x * 2;\n        System.out.println(y);\n    }\n}\n";
        let sel = "int x = base + 1;\n        int y = x * 2;";
        let start = source.find(sel).unwrap();
        let end = start + sel.len();
        let range = Range::new(
            offset_to_position(source, start),
            offset_to_position(source, end),
        );
        let uri = Url::parse("file:///Calc.java").unwrap();

        let action = extract_method_semantic(&range, &uri, source).expect("extract method");
        assert!(action.disabled.is_none(), "extract method must be enabled");
        let updated = apply_edits(source, &action);
        assert!(
            updated.contains("int y = extractedMethod(base);"),
            "should capture live-out `y` and pass `base`, got:\n{updated}"
        );
        assert!(
            updated.contains("private static int extractedMethod(int base) {"),
            "should preserve `static`, infer `int` return and `int base` param, got:\n{updated}"
        );
        assert!(
            updated.contains("return y;"),
            "should return live-out variable `y`, got:\n{updated}"
        );
    }

    #[test]
    fn extract_method_rejects_multiple_live_out_variables_and_escaping_break() {
        let multi_out = "class Calc {\n    void run() {\n        int a = 1;\n        int b = 2;\n        System.out.println(a + b);\n    }\n}\n";
        let sel = "int a = 1;\n        int b = 2;";
        let start = multi_out.find(sel).unwrap();
        let end = start + sel.len();
        let uri = Url::parse("file:///Calc.java").unwrap();
        let range = Range::new(
            offset_to_position(multi_out, start),
            offset_to_position(multi_out, end),
        );
        assert!(
            extract_method_semantic(&range, &uri, multi_out).is_none(),
            "must reject extraction when 2 variables are live-out"
        );

        let escaping_break = "class Loop {\n    void run() {\n        for (int i = 0; i < 10; i++) {\n            if (i == 5) break;\n        }\n    }\n}\n";
        let bsel = "if (i == 5) break;";
        let bs = escaping_break.find(bsel).unwrap();
        let be = bs + bsel.len();
        let brange = Range::new(
            offset_to_position(escaping_break, bs),
            offset_to_position(escaping_break, be),
        );
        assert!(
            extract_method_semantic(&brange, &uri, escaping_break).is_none(),
            "must reject extraction containing an escaping break"
        );
    }
}
