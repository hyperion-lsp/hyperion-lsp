// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Kotlin Semantic Refactorings (`refactor.inline`, `refactor.rewrite`)
//!
//! CST-driven refactorings for Kotlin files:
//! - **Inline Variable** (`refactor.inline`): inline a local `val` into all in-scope reads
//!   with precedence-aware parenthesization and remove its declaration.
//! - **Inline Function** (`refactor.inline`): inline a `private` or local single-expression
//!   / single-return function into all call sites in the file/scope and remove its declaration.
//! - **Convert to expression body / Convert to block body** (`refactor.rewrite`): toggle
//!   Kotlin functions between `{ return expr }` and `= expr`.

use std::collections::HashMap;

use hyperion_kotlin::{SyntaxKind as K, SyntaxNode, SyntaxToken};
use rowan::{NodeOrToken, TextRange, TextSize};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Range, TextEdit, Url, WorkspaceEdit,
};

use crate::kotlin_calls::is_name_token;
use crate::navigation_util::{offset_to_position, position_to_offset};

/// Compute Kotlin inline and rewrite refactorings at `range`.
pub fn kotlin_refactor_actions(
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

    if let Some(action) = inline_kotlin_variable(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = inline_kotlin_function(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }
    if let Some(action) = convert_function_body(&root, offset, uri, source_text) {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }

    actions
}

// ---------------------------------------------------------------------------
// 1. Inline Variable (`refactor.inline`)
// ---------------------------------------------------------------------------

fn inline_kotlin_variable(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let prop = enclosing_node_of_kind(root, offset, K::PROPERTY_DECL)?;
    let scope = prop
        .parent()
        .filter(|p| matches!(p.kind(), K::BLOCK | K::LAMBDA_EXPR))?;

    // Only inline immutable `val` declarations (never `var`, delegated, or destructured).
    let mut is_val = false;
    let mut name_token: Option<SyntaxToken> = None;
    let mut eq_token: Option<SyntaxToken> = None;
    for el in prop.children_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        match tok.kind() {
            K::VAL_KW => is_val = true,
            K::VAR_KW | K::BY_KW => return None,
            K::L_PAREN if eq_token.is_none() => return None, // destructuring
            K::EQ => {
                eq_token = Some(tok);
                break;
            }
            _ if is_val && name_token.is_none() && is_name_token(tok.kind()) => {
                name_token = Some(tok);
            }
            _ => {}
        }
    }

    let name_token = name_token.filter(|_| is_val)?;
    let eq_token = eq_token?;
    let var_name = name_token.text().trim_matches('`');
    if var_name.is_empty() || var_name == "_" {
        return None;
    }

    // Extract initializer slice (everything trimmed after `=` up to end of `prop`).
    let (init_node_opt, init_range) = property_initializer_span(&prop, &eq_token)?;
    let init_text = source_text
        .get(usize::from(init_range.start())..usize::from(init_range.end()))?
        .trim();
    if init_text.is_empty() || init_text.contains('\n') {
        return None;
    }

    // Refuse if another declaration with the same name exists in the enclosing scope
    // or if the name appears inside a string template (`$name` / `${...name...}`).
    if scope_has_conflicting_binding(&scope, var_name, name_token.text_range()) {
        return None;
    }
    if scope_mentions_in_string_template(&scope, var_name) {
        return None;
    }

    // Collect all bare reads of `var_name` inside `scope` occurring after the declaration.
    let prop_end = prop.text_range().end();
    let reads = collect_bare_reads(&scope, var_name, prop_end, name_token.text_range());
    if reads.is_empty() {
        return None;
    }

    let needs_parens_for_compound = init_node_opt.as_ref().is_some_and(|n| {
        matches!(
            n.kind(),
            K::BINARY_EXPR | K::IF_EXPR | K::WHEN_EXPR | K::AS_EXPR | K::UNARY_EXPR | K::TRY_EXPR
        )
    });

    let mut edits = Vec::with_capacity(reads.len() + 1);
    let (trim_start, trim_end) = trimmed_node_bytes(&prop);
    edits.push(TextEdit {
        range: full_line_delete_range(source_text, trim_start, trim_end),
        new_text: String::new(),
    });

    for read_tok in reads {
        let replacement = if needs_parens_for_compound && token_needs_parens_when_inlined(&read_tok)
        {
            format!("({init_text})")
        } else {
            init_text.to_string()
        };
        let r = read_tok.text_range();
        edits.push(TextEdit {
            range: Range::new(
                offset_to_position(source_text, usize::from(r.start())),
                offset_to_position(source_text, usize::from(r.end())),
            ),
            new_text: replacement,
        });
    }

    Some(build_refactor_action(
        format!("Inline variable '{var_name}'"),
        CodeActionKind::REFACTOR_INLINE,
        uri,
        edits,
    ))
}

fn property_initializer_span(
    prop: &SyntaxNode,
    eq_token: &SyntaxToken,
) -> Option<(Option<SyntaxNode>, TextRange)> {
    let eq_end = eq_token.text_range().end();
    let mut first_start = None;
    let mut last_end = None;
    let mut single_node = None;
    let mut elem_count = 0usize;

    for el in prop.children_with_tokens() {
        if el.text_range().start() < eq_end || el.kind().is_trivia() || el.kind() == K::SEMICOLON {
            continue;
        }
        let r = el.text_range();
        if first_start.is_none() {
            first_start = Some(r.start());
        }
        last_end = Some(r.end());
        elem_count += 1;
        if let NodeOrToken::Node(n) = el {
            single_node = Some(n);
        }
    }

    let start = first_start?;
    let end = last_end?;
    let node = if elem_count == 1 { single_node } else { None };
    Some((node, TextRange::new(start, end)))
}

fn scope_has_conflicting_binding(scope: &SyntaxNode, name: &str, own_range: TextRange) -> bool {
    for node in scope.descendants() {
        match node.kind() {
            K::PROPERTY_DECL => {
                if let Some(tok) = property_name_token(&node) {
                    if tok.text_range() != own_range && tok.text().trim_matches('`') == name {
                        return true;
                    }
                }
            }
            K::PARAMETER | K::FOR_LOOP_VAR | K::LAMBDA_PARAMETERS | K::DESTRUCTURING_DECL => {
                for tok in node
                    .descendants_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    if is_name_token(tok.kind()) && tok.text().trim_matches('`') == name {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn scope_mentions_in_string_template(scope: &SyntaxNode, name: &str) -> bool {
    let dollar_name = format!("${name}");
    for tok in scope
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
    {
        if tok.kind().is_string_literal() {
            let text = tok.text();
            if text.contains(&dollar_name) || (text.contains("${") && text.contains(name)) {
                return true;
            }
        }
    }
    false
}

fn collect_bare_reads(
    scope: &SyntaxNode,
    name: &str,
    after: TextSize,
    decl_range: TextRange,
) -> Vec<SyntaxToken> {
    let mut reads = Vec::new();
    for el in scope.descendants_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        if !is_name_token(tok.kind())
            || tok.text().trim_matches('`') != name
            || tok.text_range() == decl_range
            || tok.text_range().start() < after
        {
            continue;
        }
        if is_bare_value_reference(&tok) {
            reads.push(tok);
        }
    }
    reads
}

fn is_bare_value_reference(tok: &SyntaxToken) -> bool {
    let Some(parent) = tok.parent() else {
        return false;
    };
    if matches!(
        parent.kind(),
        K::TYPE_REF
            | K::NULLABLE_TYPE
            | K::PACKAGE_DECL
            | K::IMPORT_DECL
            | K::ANNOTATION
            | K::PARAMETER
            | K::CLASS_DECL
            | K::OBJECT_DECL
            | K::INTERFACE_DECL
            | K::FUNCTION_DECL
    ) {
        return false;
    }

    // Reject member selectors (`obj.name` or `obj?.name` or `Foo::name`).
    let prev_sig =
        std::iter::successors(tok.prev_sibling_or_token(), |s| s.prev_sibling_or_token())
            .find(|s| !s.kind().is_trivia());
    if prev_sig
        .as_ref()
        .is_some_and(|s| matches!(s.kind(), K::DOT | K::SAFE_CALL | K::COLONCOLON))
    {
        return false;
    }

    // Reject named argument labels (`foo(name = value)`) or assignment targets (`name = value`).
    let next_sig =
        std::iter::successors(tok.next_sibling_or_token(), |s| s.next_sibling_or_token())
            .find(|s| !s.kind().is_trivia());
    if parent.kind() == K::BINARY_EXPR
        && next_sig.as_ref().is_some_and(|s| {
            matches!(
                s.kind(),
                K::EQ | K::PLUSEQ | K::MINUSEQ | K::STAREQ | K::SLASHEQ | K::PERCENTEQ
            )
        })
    {
        return false;
    }

    // Reject function call names (`name(...)`) when `tok` is the direct callee of `CALL_EXPR`.
    if parent.kind() == K::CALL_EXPR
        && next_sig
            .as_ref()
            .is_some_and(|s| matches!(s.kind(), K::L_PAREN | K::L_BRACE))
    {
        return false;
    }

    true
}

fn token_needs_parens_when_inlined(tok: &SyntaxToken) -> bool {
    let Some(parent) = tok.parent() else {
        return false;
    };
    matches!(
        parent.kind(),
        K::BINARY_EXPR
            | K::UNARY_EXPR
            | K::MEMBER_ACCESS_EXPR
            | K::SAFE_ACCESS_EXPR
            | K::ARRAY_ACCESS_EXPR
            | K::AS_EXPR
    )
}

// ---------------------------------------------------------------------------
// 2. Inline Function (`refactor.inline`)
// ---------------------------------------------------------------------------

fn inline_kotlin_function(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let func = enclosing_node_of_kind(root, offset, K::FUNCTION_DECL)?;
    let (fn_name, name_token) = function_name_token(&func)?;

    // Only trigger when cursor is on the function header (before the body block / `=`).
    if let Some(body_start) = function_body_start(&func) {
        if TextSize::from(offset) > body_start {
            return None;
        }
    }

    // Only inline `private` functions or local functions inside a block so all call sites
    // are provably in the current file.
    let is_local = func
        .parent()
        .is_some_and(|p| matches!(p.kind(), K::BLOCK | K::LAMBDA_EXPR));
    let is_private = function_has_modifier(&func, K::PRIVATE_KW);
    if !is_local && !is_private {
        return None;
    }

    // Refuse non-trivial function forms (override, abstract, open, suspend, operator, infix,
    // generic type params, or extension receivers `fun T.foo()`).
    if function_has_any_modifier(
        &func,
        &[
            K::OVERRIDE_KW,
            K::ABSTRACT_KW,
            K::OPEN_KW,
            K::SUSPEND_KW,
            K::OPERATOR_KW,
            K::INFIX_KW,
        ],
    ) || func.children().any(|c| c.kind() == K::TYPE_PARAMETER_LIST)
        || function_has_extension_receiver(&func, &name_token)
    {
        return None;
    }

    let params = extract_simple_function_params(&func)?;
    let (body_expr_node, body_expr_text) = extract_inlineable_function_body(&func, source_text)?;
    if body_expr_text.contains('\n') {
        return None;
    }

    // Refuse recursive calls or inner returns.
    if body_expr_node
        .descendants()
        .any(|d| d.kind() == K::RETURN_EXPR)
    {
        return None;
    }
    if body_expr_node
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .any(|t| is_name_token(t.kind()) && t.text().trim_matches('`') == fn_name)
    {
        return None;
    }

    // Determine search scope for call sites.
    let search_scope = if is_local {
        func.parent()?
    } else {
        root.clone()
    };

    // Find all calls to `fn_name` in `search_scope`.
    let mut call_edits = Vec::new();
    let mut found_call = false;
    let body_is_compound = matches!(
        body_expr_node.kind(),
        K::BINARY_EXPR | K::IF_EXPR | K::WHEN_EXPR | K::AS_EXPR | K::UNARY_EXPR | K::TRY_EXPR
    );

    for call in search_scope
        .descendants()
        .filter(|n| n.kind() == K::CALL_EXPR)
    {
        // Skip anything inside the function itself.
        if call.text_range().start() >= func.text_range().start()
            && call.text_range().end() <= func.text_range().end()
        {
            continue;
        }
        let Some((callee_name, is_member_call)) = call_callee_name(&call) else {
            continue;
        };
        if callee_name != fn_name {
            continue;
        }
        // Refuse if any call site is on an explicit non-`this` receiver (`other.fnName()`),
        // has a trailing lambda, named arguments, or mismatched arity.
        if is_member_call {
            return None;
        }
        let args = extract_positional_call_args(&call, source_text)?;
        if args.len() != params.len() {
            return None;
        }

        let inlined = substitute_params_in_body(&body_expr_node, source_text, &params, &args)?;
        let parent_needs_parens = body_is_compound
            && call.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    K::BINARY_EXPR
                        | K::UNARY_EXPR
                        | K::MEMBER_ACCESS_EXPR
                        | K::SAFE_ACCESS_EXPR
                        | K::ARRAY_ACCESS_EXPR
                        | K::AS_EXPR
                )
            });
        let replacement = if parent_needs_parens {
            format!("({inlined})")
        } else {
            inlined
        };

        let r = call.text_range();
        call_edits.push(TextEdit {
            range: Range::new(
                offset_to_position(source_text, usize::from(r.start())),
                offset_to_position(source_text, usize::from(r.end())),
            ),
            new_text: replacement,
        });
        found_call = true;
    }

    if !found_call {
        return None;
    }

    let (mut trim_start, trim_end) = trimmed_node_bytes(&func);
    if let Some(mods) = preceding_modifiers(&func) {
        let (mods_start, _) = trimmed_node_bytes(&mods);
        if mods_start < trim_start {
            trim_start = mods_start;
        }
    }
    let mut edits = Vec::with_capacity(call_edits.len() + 1);
    edits.push(TextEdit {
        range: full_line_delete_range(source_text, trim_start, trim_end),
        new_text: String::new(),
    });
    edits.extend(call_edits);

    Some(build_refactor_action(
        format!("Inline function '{fn_name}'"),
        CodeActionKind::REFACTOR_INLINE,
        uri,
        edits,
    ))
}

fn extract_simple_function_params(func: &SyntaxNode) -> Option<Vec<String>> {
    let param_list = func.children().find(|c| c.kind() == K::PARAMETER_LIST)?;
    let mut params = Vec::new();
    for param in param_list.children().filter(|c| c.kind() == K::PARAMETER) {
        // Refuse `vararg` or default values (`=`) for conservative correctness.
        let mut name = None;
        for el in param.children_with_tokens() {
            if let NodeOrToken::Token(tok) = el {
                if matches!(tok.kind(), K::VARARG_KW | K::EQ) {
                    return None;
                }
                if name.is_none() && is_name_token(tok.kind()) {
                    name = Some(tok.text().trim_matches('`').to_string());
                }
            }
        }
        params.push(name?);
    }
    Some(params)
}

fn extract_inlineable_function_body(
    func: &SyntaxNode,
    source_text: &str,
) -> Option<(SyntaxNode, String)> {
    // Case 1: Expression body `fun f(...) = expr`
    if let Some((_eq, expr_node, expr_range)) = expression_body_parts(func) {
        let text = source_text
            .get(usize::from(expr_range.start())..usize::from(expr_range.end()))?
            .trim()
            .to_string();
        if text.is_empty() {
            return None;
        }
        return Some((expr_node, text));
    }

    // Case 2: Block body `{ return expr }`
    let block = func.children().find(|c| c.kind() == K::BLOCK)?;
    let stmts: Vec<SyntaxNode> = block.children().collect();
    if stmts.len() != 1 {
        return None;
    }
    let only = &stmts[0];
    if only.kind() == K::RETURN_EXPR {
        let expr_node = only.children().next()?;
        let (start, end) = trimmed_node_bytes(&expr_node);
        let text = source_text.get(start..end)?.trim().to_string();
        if text.is_empty() {
            return None;
        }
        return Some((expr_node, text));
    }
    None
}

fn call_callee_name(call: &SyntaxNode) -> Option<(String, bool)> {
    let first = call
        .children_with_tokens()
        .find(|el| !el.kind().is_trivia())?;
    match first {
        NodeOrToken::Token(tok) if is_name_token(tok.kind()) => {
            Some((tok.text().trim_matches('`').to_string(), false))
        }
        NodeOrToken::Node(node)
            if matches!(node.kind(), K::MEMBER_ACCESS_EXPR | K::SAFE_ACCESS_EXPR) =>
        {
            let member = node
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .filter(|t| is_name_token(t.kind()))
                .last()?;
            Some((member.text().trim_matches('`').to_string(), true))
        }
        _ => None,
    }
}

fn extract_positional_call_args(
    call: &SyntaxNode,
    source_text: &str,
) -> Option<Vec<(String, bool)>> {
    // Reject trailing lambdas.
    if call.children().any(|c| c.kind() == K::LAMBDA_EXPR) {
        return None;
    }
    let mut lparen = None;
    let mut rparen = None;
    for el in call.children_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        match tok.kind() {
            K::L_PAREN if lparen.is_none() => lparen = Some(tok.text_range().end()),
            K::R_PAREN => rparen = Some(tok.text_range().start()),
            _ => {}
        }
    }
    let start = usize::from(lparen?);
    let end = usize::from(rparen?);
    if start > end {
        return None;
    }
    let inner = source_text.get(start..end)?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }

    // Split top-level comma-separated arguments respecting (), [], {}, <>, strings.
    let raw_args = split_top_level_commas(inner)?;
    let mut args = Vec::with_capacity(raw_args.len());
    for raw in raw_args {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Reject named arguments (`param = value`) or spread (`*arr`).
        if trimmed.starts_with('*') || has_top_level_single_eq(trimmed) {
            return None;
        }
        let is_compound = !trimmed
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '\''));
        args.push((trimmed.to_string(), is_compound));
    }
    Some(args)
}

fn substitute_params_in_body(
    body_node: &SyntaxNode,
    source_text: &str,
    params: &[String],
    args: &[(String, bool)],
) -> Option<String> {
    if params.is_empty() {
        let (s, e) = trimmed_node_bytes(body_node);
        return Some(source_text.get(s..e)?.trim().to_string());
    }

    // Refuse if any parameter name appears inside a string template.
    for param in params {
        if scope_mentions_in_string_template(body_node, param) {
            return None;
        }
    }

    let param_map: HashMap<&str, &(String, bool)> = params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.as_str(), a))
        .collect();

    let (body_start, body_end) = trimmed_node_bytes(body_node);
    let body_slice = source_text.get(body_start..body_end)?;

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for el in body_node.descendants_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        if !is_name_token(tok.kind()) {
            continue;
        }
        let name = tok.text().trim_matches('`');
        let Some((arg_text, arg_is_compound)) = param_map.get(name) else {
            continue;
        };
        if !is_bare_value_reference(&tok) {
            continue;
        }
        let rel_start = usize::from(tok.text_range().start()).checked_sub(body_start)?;
        let rel_end = usize::from(tok.text_range().end()).checked_sub(body_start)?;
        let rep = if *arg_is_compound && token_needs_parens_when_inlined(&tok) {
            format!("({arg_text})")
        } else {
            arg_text.clone()
        };
        replacements.push((rel_start, rel_end, rep));
    }

    // Apply replacements from back to front.
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = body_slice.to_string();
    for (s, e, rep) in replacements {
        out.replace_range(s..e, &rep);
    }
    Some(out.trim().to_string())
}

// ---------------------------------------------------------------------------
// 3. Convert to expression body (`=`) / Convert to block body (`{}`)
// ---------------------------------------------------------------------------

fn convert_function_body(
    root: &SyntaxNode,
    offset: u32,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let func = enclosing_node_of_kind(root, offset, K::FUNCTION_DECL)?;

    // Case A: Expression body (`= expr`) -> Convert to block body (`{ ... }`)
    if let Some((eq_tok, _expr_node, expr_range)) = expression_body_parts(&func) {
        let expr_text = source_text
            .get(usize::from(expr_range.start())..usize::from(expr_range.end()))?
            .trim();
        if expr_text.is_empty() {
            return None;
        }

        let func_start = usize::from(func.text_range().start());
        let line_start = source_text[..func_start].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = source_text[line_start..]
            .chars()
            .take_while(|c| matches!(c, ' ' | '\t'))
            .collect();
        let inner_indent = format!("{indent}    ");

        // Replace from any horizontal whitespace before `=` through end of expression.
        let mut replace_start = usize::from(eq_tok.text_range().start());
        let bytes = source_text.as_bytes();
        while replace_start > 0 && matches!(bytes[replace_start - 1], b' ' | b'\t') {
            replace_start -= 1;
        }
        let replace_end = usize::from(expr_range.end());

        let is_unit = function_return_type_is_unit(&func);
        let body_stmt = if is_unit {
            indent_multiline(expr_text, &inner_indent)
        } else {
            format!(
                "{inner_indent}return {}",
                indent_continuation(expr_text, &inner_indent)
            )
        };
        let new_text = format!(" {{\n{body_stmt}\n{indent}}}");

        return Some(build_refactor_action(
            "Convert to block body".to_string(),
            CodeActionKind::REFACTOR_REWRITE,
            uri,
            vec![TextEdit {
                range: Range::new(
                    offset_to_position(source_text, replace_start),
                    offset_to_position(source_text, replace_end),
                ),
                new_text,
            }],
        ));
    }

    // Case B: Block body (`{ return expr }` or single Unit expression `{ expr }`) -> Convert to expression body (`= expr`)
    let block = func.children().find(|c| c.kind() == K::BLOCK)?;
    let stmts: Vec<SyntaxNode> = block.children().collect();
    if stmts.len() != 1 {
        return None;
    }
    let only = &stmts[0];

    let expr_text = match only.kind() {
        K::RETURN_EXPR => {
            let expr = only.children().next()?;
            let (s, e) = trimmed_node_bytes(&expr);
            source_text.get(s..e)?.trim().to_string()
        }
        K::PROPERTY_DECL
        | K::FOR_EXPR
        | K::WHILE_EXPR
        | K::DO_WHILE_EXPR
        | K::THROW_EXPR
        | K::BREAK_EXPR
        | K::CONTINUE_EXPR
        | K::CLASS_DECL
        | K::FUNCTION_DECL => return None,
        _ => {
            // Only convert a non-return single statement if the function returns Unit (or has no explicit return type).
            if function_has_explicit_return_type(&func) && !function_return_type_is_unit(&func) {
                return None;
            }
            let (s, e) = trimmed_node_bytes(only);
            source_text.get(s..e)?.trim().to_string()
        }
    };

    if expr_text.is_empty() {
        return None;
    }

    // Refuse if the expression itself contains a nested `return`.
    if only.kind() != K::RETURN_EXPR && only.descendants().any(|d| d.kind() == K::RETURN_EXPR) {
        return None;
    }

    let mut replace_start = usize::from(block.text_range().start());
    let bytes = source_text.as_bytes();
    while replace_start > 0 && matches!(bytes[replace_start - 1], b' ' | b'\t') {
        replace_start -= 1;
    }
    let replace_end = usize::from(block.text_range().end());

    Some(build_refactor_action(
        "Convert to expression body".to_string(),
        CodeActionKind::REFACTOR_REWRITE,
        uri,
        vec![TextEdit {
            range: Range::new(
                offset_to_position(source_text, replace_start),
                offset_to_position(source_text, replace_end),
            ),
            new_text: format!(" = {expr_text}"),
        }],
    ))
}

// ---------------------------------------------------------------------------
// Shared CST & formatting helpers
// ---------------------------------------------------------------------------

fn build_refactor_action(
    title: String,
    kind: CodeActionKind,
    uri: &Url,
    edits: Vec<TextEdit>,
) -> CodeAction {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    CodeAction {
        title,
        kind: Some(kind),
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

fn enclosing_node_of_kind(root: &SyntaxNode, offset: u32, kind: K) -> Option<SyntaxNode> {
    let clamped = TextSize::from(offset).min(root.text_range().end());
    let at = root.token_at_offset(clamped);
    let token = at.clone().right_biased().or_else(|| at.left_biased())?;
    token.parent()?.ancestors().find(|n| n.kind() == kind)
}

fn property_name_token(prop: &SyntaxNode) -> Option<SyntaxToken> {
    let mut saw_kw = false;
    for el in prop.children_with_tokens() {
        let NodeOrToken::Token(tok) = el else {
            continue;
        };
        match tok.kind() {
            K::VAL_KW | K::VAR_KW => saw_kw = true,
            K::EQ | K::BY_KW => break,
            _ if saw_kw && is_name_token(tok.kind()) => return Some(tok),
            _ => {}
        }
    }
    None
}

fn function_name_token(func: &SyntaxNode) -> Option<(String, SyntaxToken)> {
    let mut saw_fun = false;
    let mut last_ident: Option<SyntaxToken> = None;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) => match tok.kind() {
                K::FUN_KW => saw_fun = true,
                K::L_PAREN if saw_fun => break,
                _ if saw_fun && is_name_token(tok.kind()) => {
                    last_ident = Some(tok);
                }
                _ => {}
            },
            NodeOrToken::Node(n) if saw_fun && n.kind() == K::PARAMETER_LIST => break,
            NodeOrToken::Node(_) => {}
        }
    }
    last_ident.map(|tok| (tok.text().trim_matches('`').to_string(), tok))
}

fn function_body_start(func: &SyntaxNode) -> Option<TextSize> {
    if let Some(block) = func.children().find(|c| c.kind() == K::BLOCK) {
        return Some(block.text_range().start());
    }
    func.children_with_tokens().find_map(|el| match el {
        NodeOrToken::Token(tok) if tok.kind() == K::EQ => Some(tok.text_range().start()),
        _ => None,
    })
}

fn preceding_modifiers(decl: &SyntaxNode) -> Option<SyntaxNode> {
    let prev = decl.prev_sibling()?;
    (prev.kind() == K::MODIFIERS).then_some(prev)
}

fn function_modifier_tokens(func: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    let prev_mod = preceding_modifiers(func);
    func.children()
        .filter(|c| c.kind() == K::MODIFIERS)
        .chain(prev_mod)
        .flat_map(|m| m.descendants_with_tokens())
        .filter_map(NodeOrToken::into_token)
}

fn function_has_modifier(func: &SyntaxNode, modifier: K) -> bool {
    function_modifier_tokens(func).any(|t| t.kind() == modifier)
}

fn function_has_any_modifier(func: &SyntaxNode, modifiers: &[K]) -> bool {
    function_modifier_tokens(func).any(|t| modifiers.contains(&t.kind()))
}

fn function_has_extension_receiver(func: &SyntaxNode, name_token: &SyntaxToken) -> bool {
    let name_start = name_token.text_range().start();
    let mut saw_fun = false;
    for el in func.children_with_tokens() {
        if el.text_range().start() >= name_start {
            break;
        }
        match el {
            NodeOrToken::Token(tok) if tok.kind() == K::FUN_KW => saw_fun = true,
            NodeOrToken::Token(tok) if saw_fun && tok.kind() == K::DOT => return true,
            _ => {}
        }
    }
    false
}

fn expression_body_parts(func: &SyntaxNode) -> Option<(SyntaxToken, SyntaxNode, TextRange)> {
    let eq_tok = func.children_with_tokens().find_map(|el| match el {
        NodeOrToken::Token(tok) if tok.kind() == K::EQ => Some(tok),
        _ => None,
    })?;
    let eq_end = eq_tok.text_range().end();

    let mut first_start = None;
    let mut last_end = None;
    let mut expr_node = None;
    for el in func.children_with_tokens() {
        if el.text_range().start() < eq_end || el.kind().is_trivia() || el.kind() == K::SEMICOLON {
            continue;
        }
        let (el_start, el_end) = match &el {
            NodeOrToken::Node(n) => {
                let (s, e) = trimmed_node_bytes(n);
                (
                    TextSize::from(u32::try_from(s).ok()?),
                    TextSize::from(u32::try_from(e).ok()?),
                )
            }
            NodeOrToken::Token(t) => (t.text_range().start(), t.text_range().end()),
        };
        if first_start.is_none() {
            first_start = Some(el_start);
        }
        last_end = Some(el_end);
        if let NodeOrToken::Node(n) = el {
            if expr_node.is_none() {
                expr_node = Some(n);
            }
        }
    }

    let start = first_start?;
    let end = last_end?;
    // For bare literal/ident expression bodies where the parser doesn't wrap in a child node,
    // fall back to `func` itself as the container when `expr_node` is absent.
    let node = expr_node.unwrap_or_else(|| func.clone());
    Some((eq_tok, node, TextRange::new(start, end)))
}

fn function_has_explicit_return_type(func: &SyntaxNode) -> bool {
    let mut after_params = false;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Node(n) if n.kind() == K::PARAMETER_LIST => after_params = true,
            NodeOrToken::Token(t) if after_params && matches!(t.kind(), K::EQ | K::L_BRACE) => {
                break;
            }
            NodeOrToken::Node(n) if after_params && matches!(n.kind(), K::BLOCK) => break,
            NodeOrToken::Token(t) if after_params && t.kind() == K::COLON => return true,
            _ => {}
        }
    }
    false
}

fn function_return_type_is_unit(func: &SyntaxNode) -> bool {
    let mut after_colon = false;
    let mut after_params = false;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Node(n) if n.kind() == K::PARAMETER_LIST => after_params = true,
            NodeOrToken::Token(t) if after_params && t.kind() == K::COLON => after_colon = true,
            NodeOrToken::Token(t) if after_colon && matches!(t.kind(), K::EQ | K::L_BRACE) => break,
            NodeOrToken::Node(n) if after_colon && n.kind() == K::TYPE_REF => {
                return n.text().to_string().trim() == "Unit";
            }
            NodeOrToken::Token(t) if after_colon && t.kind() == K::IDENT => {
                return t.text() == "Unit";
            }
            _ => {}
        }
    }
    false
}

fn trimmed_node_bytes(node: &SyntaxNode) -> (usize, usize) {
    let start = node
        .children_with_tokens()
        .find(|el| !el.kind().is_trivia())
        .map_or_else(
            || usize::from(node.text_range().start()),
            |el| usize::from(el.text_range().start()),
        );
    let end = node
        .children_with_tokens()
        .filter(|el| !el.kind().is_trivia())
        .last()
        .map_or_else(
            || usize::from(node.text_range().end()),
            |el| usize::from(el.text_range().end()),
        );
    (start, end)
}

fn full_line_delete_range(source_text: &str, start: usize, end: usize) -> Range {
    let bytes = source_text.as_bytes();
    let line_start = source_text[..start].rfind('\n').map_or(0, |idx| idx + 1);
    let only_ws_before = bytes[line_start..start]
        .iter()
        .all(|b| matches!(b, b' ' | b'\t'));

    let mut line_end = end;
    while line_end < bytes.len() && matches!(bytes[line_end], b' ' | b'\t' | b';') {
        line_end += 1;
    }
    let at_eol = line_end >= bytes.len() || matches!(bytes[line_end], b'\n' | b'\r');

    if only_ws_before && at_eol {
        let mut delete_end = line_end;
        if delete_end < bytes.len() && bytes[delete_end] == b'\r' {
            delete_end += 1;
        }
        if delete_end < bytes.len() && bytes[delete_end] == b'\n' {
            delete_end += 1;
        }
        let delete_start = if delete_end == bytes.len() && line_start > 0 {
            if line_start >= 2 && bytes[line_start - 2] == b'\r' && bytes[line_start - 1] == b'\n' {
                line_start - 2
            } else {
                line_start - 1
            }
        } else {
            line_start
        };
        Range::new(
            offset_to_position(source_text, delete_start),
            offset_to_position(source_text, delete_end),
        )
    } else {
        Range::new(
            offset_to_position(source_text, start),
            offset_to_position(source_text, end),
        )
    }
}

fn split_top_level_commas(text: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let mut start = 0usize;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' => paren += 1,
            ')' => paren = paren.checked_sub(1)?,
            '[' => bracket += 1,
            ']' => bracket = bracket.checked_sub(1)?,
            '{' => brace += 1,
            '}' => brace = brace.checked_sub(1)?,
            ',' if paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_string || paren != 0 || bracket != 0 || brace != 0 {
        return None;
    }
    parts.push(&text[start..]);
    Some(parts)
}

fn has_top_level_single_eq(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let prev = i.checked_sub(1).map(|p| bytes[p]);
                let next = bytes.get(i + 1).copied();
                if !matches!(prev, Some(b'=' | b'!' | b'<' | b'>')) && next != Some(b'=') {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn indent_multiline(text: &str, indent: &str) -> String {
    text.lines()
        .map(|l| format!("{indent}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn indent_continuation(text: &str, indent: &str) -> String {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let mut out = first.to_string();
    for line in lines {
        out.push('\n');
        out.push_str(indent);
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_edits(source: &str, edits: &[TextEdit]) -> String {
        let mut indexed: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                let s = position_to_offset(source, e.range.start).unwrap() as usize;
                let en = position_to_offset(source, e.range.end).unwrap() as usize;
                (s, en, e.new_text.as_str())
            })
            .collect();
        indexed.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut out = source.to_string();
        for (s, e, rep) in indexed {
            out.replace_range(s..e, rep);
        }
        out
    }

    fn run_action(source: &str, needle: &str, title_contains: &str) -> String {
        let offset = source.find(needle).expect("needle in source");
        let pos = offset_to_position(source, offset);
        let uri = Url::parse("file:///Test.kt").unwrap();
        let actions = kotlin_refactor_actions(&Range::new(pos, pos), &uri, source);
        let action = actions
            .into_iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title.contains(title_contains) => {
                    Some(ca)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected action containing '{title_contains}'"));
        let edits = action.edit.unwrap().changes.unwrap().remove(&uri).unwrap();
        apply_edits(source, &edits)
    }

    #[test]
    fn inline_variable_parenthesizes_binary_initializer_when_needed() {
        let src =
            "fun calc(a: Int, b: Int): Int {\n    val sum = a + b\n    return sum * 2 + sum\n}\n";
        let result = run_action(src, "sum =", "Inline variable 'sum'");
        assert_eq!(
            result,
            "fun calc(a: Int, b: Int): Int {\n    return (a + b) * 2 + (a + b)\n}\n"
        );
    }

    #[test]
    fn inline_variable_refuses_mutable_var() {
        let src = "fun f(): Int {\n    var x = 1\n    x = 2\n    return x\n}\n";
        let offset = src.find("x = 1").unwrap();
        let pos = offset_to_position(src, offset);
        let uri = Url::parse("file:///Test.kt").unwrap();
        let actions = kotlin_refactor_actions(&Range::new(pos, pos), &uri, src);
        assert!(
            actions.is_empty(),
            "mutable var must not offer inline variable: {actions:?}"
        );
    }

    #[test]
    fn inline_private_function_substitutes_arguments_and_removes_declaration() {
        let src = "private fun double(x: Int): Int = x * 2\n\nfun run(a: Int): Int {\n    return double(a + 1) + double(5)\n}\n";
        let result = run_action(src, "double(x", "Inline function 'double'");
        assert_eq!(
            result,
            "fun run(a: Int): Int {\n    return ((a + 1) * 2) + (5 * 2)\n}\n"
        );
    }

    #[test]
    fn convert_block_body_to_expression_body() {
        let src = "fun add(a: Int, b: Int): Int {\n    return a + b\n}\n";
        let result = run_action(src, "add(", "Convert to expression body");
        assert_eq!(result, "fun add(a: Int, b: Int): Int = a + b\n");
    }

    #[test]
    fn convert_expression_body_to_block_body_with_return_and_unit() {
        let src = "fun add(a: Int, b: Int): Int = a + b\n";
        let result = run_action(src, "add(", "Convert to block body");
        assert_eq!(
            result,
            "fun add(a: Int, b: Int): Int {\n    return a + b\n}\n"
        );

        let unit_src = "fun log(msg: String): Unit = println(msg)\n";
        let unit_result = run_action(unit_src, "log(", "Convert to block body");
        assert_eq!(
            unit_result,
            "fun log(msg: String): Unit {\n    println(msg)\n}\n"
        );
    }
}
