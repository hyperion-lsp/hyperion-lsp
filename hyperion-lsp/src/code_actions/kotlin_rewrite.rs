// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Kotlin Structural Rewrite Refactorings (`refactor.rewrite`)
//!
//! CST-driven bidirectional structural rewrites for Kotlin files:
//! - **Replace 'if' with 'when'** ↔ **Replace 'when' with 'if'**
//! - **Replace 'if' with safe call / Elvis** ↔ **Replace Elvis / safe call with 'if'**
//! - **Convert concatenation to string template** ↔ **Convert string template to concatenation**
//! - **Move lambda argument out of parentheses** ↔ **Move lambda argument into parentheses**

use std::collections::HashMap;

use hyperion_kotlin::{SyntaxKind as K, SyntaxNode};
use rowan::{NodeOrToken, TextRange, TextSize};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Range, TextEdit, Url, WorkspaceEdit,
};

use crate::navigation_util::{offset_to_position, position_to_offset};

/// Compute Kotlin structural rewrite code actions at `range`.
pub fn kotlin_rewrite_actions(
    range: &Range,
    uri: &Url,
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let Ok(offset) = position_to_offset(source_text, range.start) else {
        return Vec::new();
    };
    let parsed = hyperion_kotlin::parse(source_text);
    let root = SyntaxNode::new_root(parsed.green_node);

    let mut actions = Vec::new();

    if let Some(action) = if_to_when(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = when_to_if(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = if_to_safe_elvis(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = elvis_to_if(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = concat_to_template(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = template_to_concat(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = move_lambda_out_of_parens(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = move_lambda_into_parens(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }

    actions
}

fn make_rewrite_action(
    title: impl Into<String>,
    uri: &Url,
    source_text: &str,
    span: TextRange,
    new_text: String,
) -> CodeAction {
    let edit = TextEdit {
        range: Range {
            start: offset_to_position(source_text, usize::from(span.start())),
            end: offset_to_position(source_text, usize::from(span.end())),
        },
        new_text,
    };
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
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
        is_preferred: None,
        disabled: None,
        data: None,
    }
}

fn enclosing_node_of_kind(root: &SyntaxNode, offset: u32, kind: K) -> Option<SyntaxNode> {
    let size = TextSize::from(offset);
    let token = root
        .token_at_offset(size)
        .right_biased()
        .or_else(|| root.token_at_offset(size).left_biased())?;
    token.parent_ancestors().find(|n| n.kind() == kind)
}

fn line_indent_at(source_text: &str, byte_offset: usize) -> &str {
    let line_start = source_text[..byte_offset].rfind('\n').map_or(0, |p| p + 1);
    let prefix = &source_text[line_start..byte_offset];
    let ws_len = prefix
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    &prefix[..ws_len]
}

fn slice_of(source_text: &str, range: TextRange) -> &str {
    let start = usize::from(range.start()).min(source_text.len());
    let end = usize::from(range.end()).min(source_text.len());
    &source_text[start..end]
}

// ---------------------------------------------------------------------------
// 1. `if` <-> `when`
// ---------------------------------------------------------------------------

struct IfParts {
    condition: String,
    then_text: String,
    else_node: Option<SyntaxNode>,
    else_text: Option<String>,
}

fn extract_if_parts(if_node: &SyntaxNode, source_text: &str) -> Option<IfParts> {
    let mut l_paren: Option<TextRange> = None;
    let mut r_paren: Option<TextRange> = None;
    let mut else_kw: Option<TextRange> = None;
    let mut depth = 0usize;

    for el in if_node.children_with_tokens() {
        if let NodeOrToken::Token(tok) = el {
            match tok.kind() {
                K::L_PAREN if l_paren.is_none() => {
                    l_paren = Some(tok.text_range());
                    depth = 1;
                }
                K::L_PAREN if r_paren.is_none() => depth += 1,
                K::R_PAREN if l_paren.is_some() && r_paren.is_none() => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        r_paren = Some(tok.text_range());
                    }
                }
                K::ELSE_KW if r_paren.is_some() && else_kw.is_none() => {
                    else_kw = Some(tok.text_range());
                }
                _ => {}
            }
        }
    }

    let l_paren = l_paren?;
    let r_paren = r_paren?;
    let cond_start = usize::from(l_paren.end());
    let cond_end = usize::from(r_paren.start());
    if cond_end <= cond_start {
        return None;
    }
    let condition = source_text[cond_start..cond_end].trim().to_owned();
    if condition.is_empty() {
        return None;
    }

    let then_start = usize::from(r_paren.end());
    let then_end = else_kw.map_or_else(
        || usize::from(if_node.text_range().end()),
        |r| usize::from(r.start()),
    );
    if then_end <= then_start {
        return None;
    }
    let then_text = source_text[then_start..then_end].trim().to_owned();
    if then_text.is_empty() {
        return None;
    }

    let (else_node, else_text) = if let Some(else_r) = else_kw {
        let e_start = usize::from(else_r.end());
        let e_end = usize::from(if_node.text_range().end());
        let nested_if = if_node
            .children()
            .find(|c| c.kind() == K::IF_EXPR && usize::from(c.text_range().start()) >= e_start);
        let text = source_text[e_start..e_end].trim().to_owned();
        (nested_if, (!text.is_empty()).then_some(text))
    } else {
        (None, None)
    };

    Some(IfParts {
        condition,
        then_text,
        else_node,
        else_text,
    })
}

fn outermost_if_chain(node: SyntaxNode) -> SyntaxNode {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == K::IF_EXPR {
            // Only climb if `cur` is the `else` branch of `parent`.
            let cur_start = cur.text_range().start();
            let after_else = parent
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .any(|t| t.kind() == K::ELSE_KW && t.text_range().end() <= cur_start);
            if after_else {
                cur = parent;
                continue;
            }
        }
        break;
    }
    cur
}

fn split_equality_condition(cond: &str) -> Option<(&str, &str)> {
    // Match simple `subject == rhs` without top-level `&&` or `||`.
    let bytes = cond.as_bytes();
    let mut depth = 0usize;
    let mut eq_pos = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'&' if depth == 0 && bytes.get(i + 1) == Some(&b'&') => return None,
            b'|' if depth == 0 && bytes.get(i + 1) == Some(&b'|') => return None,
            b'=' if depth == 0
                && bytes.get(i + 1) == Some(&b'=')
                && bytes.get(i + 2) != Some(&b'=')
                && (i == 0 || !matches!(bytes[i - 1], b'!' | b'<' | b'>' | b'=')) =>
            {
                if eq_pos.is_some() {
                    return None;
                }
                eq_pos = Some(i);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    let pos = eq_pos?;
    let lhs = cond[..pos].trim();
    let rhs = cond[pos + 2..].trim();
    if is_simple_subject(lhs) && !rhs.is_empty() {
        Some((lhs, rhs))
    } else {
        None
    }
}

fn is_simple_subject(expr: &str) -> bool {
    !expr.is_empty()
        && expr
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
}

fn if_to_when(root: &SyntaxNode, offset: u32, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let if_node = outermost_if_chain(enclosing_node_of_kind(root, offset, K::IF_EXPR)?);
    let mut branches: Vec<(String, String)> = Vec::new();
    let mut else_branch: Option<String> = None;

    let mut current = Some(if_node.clone());
    while let Some(node) = current {
        let parts = extract_if_parts(&node, source_text)?;
        branches.push((parts.condition, parts.then_text));
        if let Some(next_if) = parts.else_node {
            current = Some(next_if);
        } else {
            else_branch = parts.else_text;
            current = None;
        }
    }

    if branches.is_empty() {
        return None;
    }

    let indent = line_indent_at(source_text, usize::from(if_node.text_range().start()));
    let inner_indent = format!("{indent}    ");

    // Detect if all conditions compare the same subject with `==`.
    let common_subject = branches
        .first()
        .and_then(|(c, _)| split_equality_condition(c))
        .map(|(lhs, _)| lhs.to_owned())
        .filter(|subj| {
            branches
                .iter()
                .all(|(c, _)| split_equality_condition(c).is_some_and(|(lhs, _)| lhs == subj))
        });

    let mut out = String::new();
    if let Some(ref subj) = common_subject {
        out.push_str(&format!("when ({subj}) {{\n"));
        for (cond, body) in &branches {
            let rhs = split_equality_condition(cond).map_or(cond.as_str(), |(_, r)| r);
            out.push_str(&format!("{inner_indent}{rhs} -> {body}\n"));
        }
    } else {
        out.push_str("when {\n");
        for (cond, body) in &branches {
            out.push_str(&format!("{inner_indent}{cond} -> {body}\n"));
        }
    }
    if let Some(else_body) = else_branch {
        out.push_str(&format!("{inner_indent}else -> {else_body}\n"));
    }
    out.push_str(&format!("{indent}}}"));

    Some(make_rewrite_action(
        "Replace 'if' with 'when'",
        uri,
        source_text,
        if_node.text_range(),
        out,
    ))
}

fn when_to_if(root: &SyntaxNode, offset: u32, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let when_node = enclosing_node_of_kind(root, offset, K::WHEN_EXPR)?;

    // Extract optional subject between `(` and `)` before `{`.
    let mut l_paren: Option<TextRange> = None;
    let mut r_paren: Option<TextRange> = None;
    let mut depth = 0usize;
    for el in when_node.children_with_tokens() {
        if let NodeOrToken::Token(tok) = el {
            match tok.kind() {
                K::L_BRACE => break,
                K::L_PAREN if l_paren.is_none() => {
                    l_paren = Some(tok.text_range());
                    depth = 1;
                }
                K::L_PAREN if r_paren.is_none() => depth += 1,
                K::R_PAREN if l_paren.is_some() && r_paren.is_none() => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        r_paren = Some(tok.text_range());
                    }
                }
                _ => {}
            }
        }
    }
    let subject = match (l_paren, r_paren) {
        (Some(l), Some(r)) if r.start() > l.end() => {
            let text = source_text[usize::from(l.end())..usize::from(r.start())].trim();
            // Do not rewrite `when (val x = expr)` since that introduces a scoped binding.
            if text.starts_with("val ") || text.starts_with("var ") {
                return None;
            }
            (!text.is_empty()).then(|| text.to_owned())
        }
        _ => None,
    };

    let entries: Vec<SyntaxNode> = when_node
        .children()
        .filter(|c| c.kind() == K::WHEN_ENTRY)
        .collect();
    if entries.is_empty() {
        return None;
    }

    let mut cond_branches: Vec<(String, String)> = Vec::new();
    let mut else_body: Option<String> = None;

    for entry in &entries {
        let arrow = entry
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .find(|t| t.kind() == K::ARROW)?;
        let lhs = source_text
            [usize::from(entry.text_range().start())..usize::from(arrow.text_range().start())]
            .trim();
        let rhs = source_text
            [usize::from(arrow.text_range().end())..usize::from(entry.text_range().end())]
            .trim();
        if lhs.is_empty() || rhs.is_empty() {
            return None;
        }
        if lhs == "else" {
            else_body = Some(rhs.to_owned());
        } else {
            let cond = if let Some(ref subj) = subject {
                let parts = split_top_level_commas(lhs);
                parts
                    .into_iter()
                    .map(|p| format_subject_condition(subj, p.trim()))
                    .collect::<Vec<_>>()
                    .join(" || ")
            } else {
                lhs.to_owned()
            };
            cond_branches.push((cond, rhs.to_owned()));
        }
    }

    if cond_branches.is_empty() {
        return None;
    }

    let mut out = String::new();
    for (idx, (cond, body)) in cond_branches.iter().enumerate() {
        if idx == 0 {
            out.push_str(&format!("if ({cond}) {body}"));
        } else {
            out.push_str(&format!(" else if ({cond}) {body}"));
        }
    }
    if let Some(eb) = else_body {
        out.push_str(&format!(" else {eb}"));
    }

    Some(make_rewrite_action(
        "Replace 'when' with 'if'",
        uri,
        source_text,
        when_node.text_range(),
        out,
    ))
}

fn format_subject_condition(subject: &str, pattern: &str) -> String {
    if pattern.starts_with("is ")
        || pattern.starts_with("!is ")
        || pattern.starts_with("in ")
        || pattern.starts_with("!in ")
    {
        format!("{subject} {pattern}")
    } else {
        format!("{subject} == {pattern}")
    }
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in input.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

// ---------------------------------------------------------------------------
// 2. `if (x != null)` <-> safe call `?.` / Elvis `?:`
// ---------------------------------------------------------------------------

fn strip_single_stmt_braces(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let inner = inner.trim();
        if inner.contains('\n') || inner.contains(';') {
            return None;
        }
        Some(inner)
    } else {
        Some(trimmed)
    }
}

fn parse_null_check(cond: &str) -> Option<(&str, bool)> {
    // Returns `(var_name, is_not_null)`.
    if let Some((lhs, rhs)) = cond.split_once("!=") {
        let (l, r) = (lhs.trim(), rhs.trim());
        if r == "null" && is_simple_subject(l) {
            return Some((l, true));
        }
        if l == "null" && is_simple_subject(r) {
            return Some((r, true));
        }
    } else if let Some((lhs, rhs)) = cond.split_once("==") {
        let (l, r) = (lhs.trim(), rhs.trim());
        if r == "null" && is_simple_subject(l) {
            return Some((l, false));
        }
        if l == "null" && is_simple_subject(r) {
            return Some((r, false));
        }
    }
    None
}

fn if_to_safe_elvis(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let if_node = enclosing_node_of_kind(root, offset, K::IF_EXPR)?;
    let parts = extract_if_parts(&if_node, source_text)?;
    if parts.else_node.is_some() {
        return None;
    }
    let (var, is_not_null) = parse_null_check(&parts.condition)?;
    let then_expr = strip_single_stmt_braces(&parts.then_text)?;
    let else_expr = match parts.else_text.as_deref() {
        Some(e) => Some(strip_single_stmt_braces(e)?),
        None => None,
    };

    let (non_null_expr, fallback_expr) = if is_not_null {
        (then_expr, else_expr)
    } else {
        (else_expr?, Some(then_expr))
    };

    let prefix_dot = format!("{var}.");
    let replacement = if non_null_expr == var {
        let fb = fallback_expr?;
        format!("{var} ?: {fb}")
    } else {
        let rest = non_null_expr.strip_prefix(&prefix_dot)?;
        match fallback_expr {
            Some(fb) if fb != "null" => format!("{var}?.{rest} ?: {fb}"),
            _ => format!("{var}?.{rest}"),
        }
    };

    let title = if replacement.contains("?:") {
        "Replace 'if' with Elvis expression"
    } else {
        "Replace 'if' with safe call"
    };
    Some(make_rewrite_action(
        title,
        uri,
        source_text,
        if_node.text_range(),
        replacement,
    ))
}

fn elvis_to_if(root: &SyntaxNode, offset: u32, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let bin = enclosing_node_of_kind(root, offset, K::BINARY_EXPR)?;
    let elvis_tok = bin
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == K::ELVIS)?;
    let lhs = source_text
        [usize::from(bin.text_range().start())..usize::from(elvis_tok.text_range().start())]
        .trim();
    let rhs = source_text
        [usize::from(elvis_tok.text_range().end())..usize::from(bin.text_range().end())]
        .trim();
    if lhs.is_empty() || rhs.is_empty() {
        return None;
    }

    let replacement = if let Some((recv, rest)) = lhs.split_once("?.") {
        let recv = recv.trim();
        if !is_simple_subject(recv) {
            return None;
        }
        format!("if ({recv} != null) {recv}.{rest} else {rhs}")
    } else if is_simple_subject(lhs) {
        format!("if ({lhs} != null) {lhs} else {rhs}")
    } else {
        return None;
    };

    Some(make_rewrite_action(
        "Replace Elvis expression with 'if'",
        uri,
        source_text,
        bin.text_range(),
        replacement,
    ))
}

// ---------------------------------------------------------------------------
// 3. String concatenation <-> String template
// ---------------------------------------------------------------------------

fn is_plus_binary(node: &SyntaxNode) -> bool {
    node.kind() == K::BINARY_EXPR
        && node
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .any(|t| t.kind() == K::PLUS)
}

fn flatten_plus_operands(
    node: &SyntaxNode,
    source_text: &str,
    out: &mut Vec<(String, bool)>,
) -> bool {
    let Some(plus_tok) = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind() == K::PLUS)
    else {
        return false;
    };
    let plus_start = plus_tok.text_range().start();
    let plus_end = plus_tok.text_range().end();

    let lhs_node = node.children().find(|c| c.text_range().end() <= plus_start);
    let rhs_node = node.children().find(|c| c.text_range().start() >= plus_end);

    if let Some(lhs) = lhs_node {
        if is_plus_binary(&lhs) {
            if !flatten_plus_operands(&lhs, source_text, out) {
                return false;
            }
        } else {
            let text = slice_of(source_text, lhs.text_range()).trim().to_owned();
            let is_str = is_double_quoted_string(&text);
            out.push((text, is_str));
        }
    } else {
        let text = source_text[usize::from(node.text_range().start())..usize::from(plus_start)]
            .trim()
            .to_owned();
        if text.is_empty() {
            return false;
        }
        let is_str = is_double_quoted_string(&text);
        out.push((text, is_str));
    }

    if let Some(rhs) = rhs_node {
        if is_plus_binary(&rhs) {
            if !flatten_plus_operands(&rhs, source_text, out) {
                return false;
            }
        } else {
            let text = slice_of(source_text, rhs.text_range()).trim().to_owned();
            let is_str = is_double_quoted_string(&text);
            out.push((text, is_str));
        }
    } else {
        let text = source_text[usize::from(plus_end)..usize::from(node.text_range().end())]
            .trim()
            .to_owned();
        if text.is_empty() {
            return false;
        }
        let is_str = is_double_quoted_string(&text);
        out.push((text, is_str));
    }

    true
}

fn is_double_quoted_string(text: &str) -> bool {
    text.len() >= 2 && text.starts_with('"') && text.ends_with('"') && !text.starts_with("\"\"\"")
}

fn is_bare_ident(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn concat_to_template(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let mut bin = enclosing_node_of_kind(root, offset, K::BINARY_EXPR)?;
    while !is_plus_binary(&bin) {
        bin = bin.parent().filter(|p| p.kind() == K::BINARY_EXPR)?;
    }
    while let Some(parent) = bin.parent() {
        if is_plus_binary(&parent) {
            bin = parent;
        } else {
            break;
        }
    }

    let mut operands = Vec::new();
    if !flatten_plus_operands(&bin, source_text, &mut operands) || operands.len() < 2 {
        return None;
    }
    // Must contain at least one double-quoted string literal so we don't rewrite `a + b` arithmetic.
    if !operands.iter().any(|(_, is_str)| *is_str) {
        return None;
    }

    let mut template = String::from('"');
    for (idx, (text, is_str)) in operands.iter().enumerate() {
        if *is_str {
            template.push_str(&text[1..text.len() - 1]);
        } else {
            let next_starts_ident = operands.get(idx + 1).is_some_and(|(next_text, next_str)| {
                *next_str
                    && next_text[1..next_text.len() - 1]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
            });
            if is_bare_ident(text) && !next_starts_ident {
                template.push('$');
                template.push_str(text);
            } else {
                template.push_str("${");
                template.push_str(text);
                template.push('}');
            }
        }
    }
    template.push('"');

    Some(make_rewrite_action(
        "Convert concatenation to string template",
        uri,
        source_text,
        bin.text_range(),
        template,
    ))
}

fn template_to_concat(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let size = TextSize::from(offset);
    let tok = root
        .token_at_offset(size)
        .right_biased()
        .or_else(|| root.token_at_offset(size).left_biased())?;
    if tok.kind() != K::STRING_LITERAL {
        return None;
    }
    let raw = tok.text();
    if !is_double_quoted_string(raw) {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    let parts = split_template_parts(inner)?;
    if !parts.iter().any(|(_, is_expr)| *is_expr) {
        return None;
    }

    let mut segments: Vec<String> = Vec::new();
    for (piece, is_expr) in parts {
        if is_expr {
            segments.push(piece);
        } else if !piece.is_empty() {
            segments.push(format!("\"{piece}\""));
        }
    }
    if segments.len() < 2 {
        return None;
    }

    Some(make_rewrite_action(
        "Convert string template to concatenation",
        uri,
        source_text,
        tok.text_range(),
        segments.join(" + "),
    ))
}

fn split_template_parts(inner: &str) -> Option<Vec<(String, bool)>> {
    let mut parts = Vec::new();
    let mut literal = String::new();
    let bytes = inner.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            literal.push('\\');
            literal.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            if bytes.get(i + 1) == Some(&b'{') {
                if !literal.is_empty() {
                    parts.push((std::mem::take(&mut literal), false));
                }
                let start = i + 2;
                let mut depth = 1usize;
                let mut j = start;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth != 0 {
                    return None;
                }
                let expr = inner[start..j - 1].trim();
                if expr.is_empty() {
                    return None;
                }
                parts.push((expr.to_owned(), true));
                i = j;
                continue;
            }
            if let Some(ch) = inner[i + 1..].chars().next() {
                if ch.is_alphabetic() || ch == '_' {
                    if !literal.is_empty() {
                        parts.push((std::mem::take(&mut literal), false));
                    }
                    let start = i + 1;
                    let mut end = start;
                    for c in inner[start..].chars() {
                        if c.is_alphanumeric() || c == '_' {
                            end += c.len_utf8();
                        } else {
                            break;
                        }
                    }
                    parts.push((inner[start..end].to_owned(), true));
                    i = end;
                    continue;
                }
            }
        }
        let ch = inner[i..].chars().next()?;
        literal.push(ch);
        i += ch.len_utf8();
    }

    if !literal.is_empty() {
        parts.push((literal, false));
    }
    Some(parts)
}

// ---------------------------------------------------------------------------
// 4. Move trailing lambda out of / into parentheses
// ---------------------------------------------------------------------------

fn find_call_parens(call: &SyntaxNode) -> Option<(TextRange, TextRange)> {
    let mut l_paren = None;
    let mut depth = 0usize;
    for el in call.children_with_tokens() {
        if let NodeOrToken::Token(tok) = el {
            match tok.kind() {
                K::L_PAREN if l_paren.is_none() => {
                    l_paren = Some(tok.text_range());
                    depth = 1;
                }
                K::L_PAREN => depth += 1,
                K::R_PAREN if l_paren.is_some() => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((l_paren?, tok.text_range()));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn move_lambda_out_of_parens(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let call = enclosing_node_of_kind(root, offset, K::CALL_EXPR)?;
    let (l_paren, r_paren) = find_call_parens(&call)?;

    // Must not already have a trailing lambda outside parens.
    let has_trailing = call
        .children()
        .any(|c| c.kind() == K::LAMBDA_EXPR && c.text_range().start() >= r_paren.end());
    if has_trailing {
        return None;
    }

    let inner_lambdas: Vec<SyntaxNode> = call
        .children()
        .filter(|c| {
            c.kind() == K::LAMBDA_EXPR
                && c.text_range().start() >= l_paren.end()
                && c.text_range().end() <= r_paren.start()
        })
        .collect();
    let last_lambda = inner_lambdas.last()?;

    // Ensure nothing non-whitespace follows `last_lambda` before `)`.
    let after_lambda = source_text
        [usize::from(last_lambda.text_range().end())..usize::from(r_paren.start())]
        .trim();
    if !after_lambda.is_empty() {
        return None;
    }

    let before_lambda = source_text
        [usize::from(l_paren.end())..usize::from(last_lambda.text_range().start())]
        .trim();
    // Skip named lambda argument like `foo(block = { ... })`.
    if before_lambda.ends_with('=') {
        return None;
    }

    let lambda_text = slice_of(source_text, last_lambda.text_range()).trim();
    let callee_text = source_text
        [usize::from(call.text_range().start())..usize::from(l_paren.start())]
        .trim_end();

    let replacement = if before_lambda.is_empty() {
        format!("{callee_text} {lambda_text}")
    } else {
        let prefix_args = before_lambda.strip_suffix(',')?;
        format!("{callee_text}({}) {lambda_text}", prefix_args.trim_end())
    };

    Some(make_rewrite_action(
        "Move lambda argument out of parentheses",
        uri,
        source_text,
        call.text_range(),
        replacement,
    ))
}

fn move_lambda_into_parens(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let call = enclosing_node_of_kind(root, offset, K::CALL_EXPR)?;
    let trailing = call
        .children()
        .filter(|c| c.kind() == K::LAMBDA_EXPR)
        .last()?;

    let parens = find_call_parens(&call);
    if let Some((_, r_paren)) = parens {
        if trailing.text_range().start() < r_paren.end() {
            return None;
        }
    }

    let lambda_text = slice_of(source_text, trailing.text_range()).trim();
    let replacement = if let Some((l_paren, r_paren)) = parens {
        let callee =
            &source_text[usize::from(call.text_range().start())..usize::from(l_paren.start())];
        let existing_args =
            source_text[usize::from(l_paren.end())..usize::from(r_paren.start())].trim();
        if existing_args.is_empty() {
            format!("{callee}({lambda_text})")
        } else {
            format!("{callee}({existing_args}, {lambda_text})")
        }
    } else {
        let callee = source_text
            [usize::from(call.text_range().start())..usize::from(trailing.text_range().start())]
            .trim_end();
        format!("{callee}({lambda_text})")
    };

    Some(make_rewrite_action(
        "Move lambda argument into parentheses",
        uri,
        source_text,
        call.text_range(),
        replacement,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_single_edit(source: &str, action: &CodeAction) -> String {
        let edit = action
            .edit
            .as_ref()
            .and_then(|w| w.changes.as_ref())
            .and_then(|c| c.values().next())
            .and_then(|v| v.first())
            .expect("single text edit");
        let start = position_to_offset(source, edit.range.start).expect("start offset") as usize;
        let end = position_to_offset(source, edit.range.end).expect("end offset") as usize;
        format!("{}{}{}", &source[..start], edit.new_text, &source[end..])
    }

    fn find_action(source: &str, needle: &str, title: &str) -> CodeAction {
        let off = source.find(needle).expect("needle");
        let pos = offset_to_position(source, off);
        let range = Range {
            start: pos,
            end: pos,
        };
        let uri = Url::parse("file:///Test.kt").expect("uri");
        kotlin_rewrite_actions(&range, &uri, source)
            .into_iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) => Some(ca),
                CodeActionOrCommand::Command(_) => None,
            })
            .find(|ca| ca.title == title)
            .unwrap_or_else(|| panic!("action '{title}' not found in:\n{source}"))
    }

    #[test]
    fn rewrites_if_to_when_with_common_subject_and_back() {
        let src = "fun f(x: Int): String {\n    return if (x == 1) \"one\" else if (x == 2) \"two\" else \"other\"\n}\n";
        let action = find_action(src, "if (x == 1)", "Replace 'if' with 'when'");
        let when_src = apply_single_edit(src, &action);
        assert!(when_src.contains("when (x) {"), "got:\n{when_src}");
        assert!(when_src.contains("1 -> \"one\""), "got:\n{when_src}");
        assert!(when_src.contains("2 -> \"two\""), "got:\n{when_src}");
        assert!(when_src.contains("else -> \"other\""), "got:\n{when_src}");

        let back_action = find_action(&when_src, "when (x)", "Replace 'when' with 'if'");
        let roundtrip = apply_single_edit(&when_src, &back_action);
        assert!(
            roundtrip.contains("if (x == 1) \"one\" else if (x == 2) \"two\" else \"other\""),
            "got:\n{roundtrip}"
        );
    }

    #[test]
    fn rewrites_null_check_if_to_safe_elvis_and_back() {
        let src = "fun f(x: String?): Int {\n    return if (x != null) x.length else 0\n}\n";
        let action = find_action(src, "if (x != null)", "Replace 'if' with Elvis expression");
        let elvis_src = apply_single_edit(src, &action);
        assert!(
            elvis_src.contains("return x?.length ?: 0"),
            "got:\n{elvis_src}"
        );

        let back = find_action(&elvis_src, "?:", "Replace Elvis expression with 'if'");
        let roundtrip = apply_single_edit(&elvis_src, &back);
        assert!(
            roundtrip.contains("return if (x != null) x.length else 0"),
            "got:\n{roundtrip}"
        );
    }

    #[test]
    fn rewrites_string_concat_to_template_and_back() {
        let src =
            "fun greet(name: String, age: Int) = \"Hello, \" + name + \" (\" + (age + 1) + \")\"\n";
        let action = find_action(src, "+ name", "Convert concatenation to string template");
        let tpl = apply_single_edit(src, &action);
        assert!(
            tpl.contains("\"Hello, $name (${(age + 1)})\""),
            "got:\n{tpl}"
        );

        let back = find_action(&tpl, "$name", "Convert string template to concatenation");
        let concat = apply_single_edit(&tpl, &back);
        assert!(
            concat.contains("\"Hello, \" + name + \" (\" + (age + 1) + \")\""),
            "got:\n{concat}"
        );
    }

    #[test]
    fn moves_trailing_lambda_out_of_and_into_parentheses() {
        let src = "fun f(xs: List<Int>) = xs.filter({ it > 0 })\n";
        let out_action = find_action(src, "filter", "Move lambda argument out of parentheses");
        let outside = apply_single_edit(src, &out_action);
        assert_eq!(outside, "fun f(xs: List<Int>) = xs.filter { it > 0 }\n");

        let in_action = find_action(&outside, "filter", "Move lambda argument into parentheses");
        let inside = apply_single_edit(&outside, &in_action);
        assert_eq!(inside, "fun f(xs: List<Int>) = xs.filter({ it > 0 })\n");

        let multi = "fun f(xs: List<Int>) = xs.fold(0, { a, b -> a + b })\n";
        let multi_out = find_action(multi, "fold", "Move lambda argument out of parentheses");
        let multi_outside = apply_single_edit(multi, &multi_out);
        assert_eq!(
            multi_outside,
            "fun f(xs: List<Int>) = xs.fold(0) { a, b -> a + b }\n"
        );
        let multi_in = find_action(
            &multi_outside,
            "fold",
            "Move lambda argument into parentheses",
        );
        let multi_inside = apply_single_edit(&multi_outside, &multi_in);
        assert_eq!(
            multi_inside,
            "fun f(xs: List<Int>) = xs.fold(0, { a, b -> a + b })\n"
        );
    }
}
