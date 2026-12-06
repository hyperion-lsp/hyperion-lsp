// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Conservative non-nullability analysis for Kotlin inspections.
//!
//! Used by `KT-UNNECESSARY-SAFE-CALL` and `KT-UNNECESSARY-NOT-NULL-ASSERTION`.
//! Follows the zero-false-positive invariant of the Kotlin inspection registry:
//! only expressions whose non-nullability is locally provable from syntax and
//! unambiguous in-file declarations return `Some(type_description)`.

use std::collections::HashSet;

use hyperion_kotlin::{SyntaxKind, SyntaxNode, SyntaxToken};
use rowan::{NodeOrToken, TextRange};

use super::{identifier_text, is_identifier_kind, KotlinInspectionContext};

/// If the receiver element (node or token immediately preceding `?.` or `!!`) is
/// provably non-null, returns a human-readable type name for diagnostics.
pub(crate) fn proven_non_null_type(
    ctx: &KotlinInspectionContext<'_>,
    receiver: &NodeOrToken<SyntaxNode, SyntaxToken>,
    usage_offset: rowan::TextSize,
) -> Option<String> {
    match receiver {
        NodeOrToken::Token(tok) => proven_non_null_token(ctx, tok, usage_offset),
        NodeOrToken::Node(node) => proven_non_null_node(ctx, node, usage_offset),
    }
}

fn proven_non_null_token(
    ctx: &KotlinInspectionContext<'_>,
    token: &SyntaxToken,
    usage_offset: rowan::TextSize,
) -> Option<String> {
    if let Some(lit_type) = non_null_literal_type(token.kind()) {
        return Some(lit_type.to_owned());
    }

    match token.kind() {
        SyntaxKind::THIS_KW => {
            if is_definitely_non_null_this(token) {
                Some("this".to_owned())
            } else {
                None
            }
        }
        SyntaxKind::SUPER_KW => Some("super".to_owned()),
        k if is_identifier_kind(k) => {
            let name = identifier_text(token);
            proven_non_null_identifier(ctx, token, &name, usage_offset)
        }
        _ => None,
    }
}

fn proven_non_null_node(
    ctx: &KotlinInspectionContext<'_>,
    node: &SyntaxNode,
    usage_offset: rowan::TextSize,
) -> Option<String> {
    match node.kind() {
        SyntaxKind::LITERAL_EXPR => {
            let mut significant = node.children_with_tokens().filter_map(|el| match el {
                NodeOrToken::Token(tok) if !tok.kind().is_trivia() => Some(tok),
                _ => None,
            });
            let first = significant.next()?;
            if significant.next().is_some() {
                return None;
            }
            non_null_literal_type(first.kind()).map(str::to_owned)
        }
        SyntaxKind::PAREN_EXPR => {
            // Unwrap `(expr)` and check the single inner expression.
            let inner: Vec<_> = node
                .children_with_tokens()
                .filter(|el| {
                    !el.kind().is_trivia()
                        && !matches!(el.kind(), SyntaxKind::L_PAREN | SyntaxKind::R_PAREN)
                })
                .collect();
            if inner.len() != 1 {
                return None;
            }
            proven_non_null_type(ctx, &inner[0], usage_offset)
        }
        SyntaxKind::UNARY_EXPR => {
            // `expr!!` is already asserted non-null.
            let last = last_significant_element(node)?;
            if matches!(last, NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::NOT_NULL) {
                return Some("non-null value".to_owned());
            }
            None
        }
        SyntaxKind::BINARY_EXPR => {
            // `a ?: nonNullFallback` is provably non-null when the RHS is provably non-null.
            let significant: Vec<_> = node
                .children_with_tokens()
                .filter(|el| !el.kind().is_trivia())
                .collect();
            if significant.len() == 3
                && matches!(&significant[1], NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::ELVIS)
            {
                return proven_non_null_type(ctx, &significant[2], usage_offset);
            }
            None
        }
        // Safe calls, safe casts, calls, member accesses, array accesses, when/if expressions:
        // deliberately return None without full type resolution to guarantee zero false positives.
        _ => None,
    }
}

/// Returns the non-null Kotlin type name for a non-null literal token.
/// `NULL_KW` deliberately returns `None`.
pub(crate) const fn non_null_literal_type(kind: SyntaxKind) -> Option<&'static str> {
    Some(match kind {
        SyntaxKind::INT_LITERAL => "Int",
        SyntaxKind::LONG_LITERAL => "Long",
        SyntaxKind::FLOAT_LITERAL => "Float",
        SyntaxKind::DOUBLE_LITERAL => "Double",
        SyntaxKind::STRING_LITERAL | SyntaxKind::RAW_STRING_LITERAL => "String",
        SyntaxKind::CHAR_LITERAL => "Char",
        SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW => "Boolean",
        _ => return None,
    })
}

/// `this` is provably non-null when it occurs inside a class/object/interface member
/// and NOT inside a lambda (which may have a nullable receiver) or an extension
/// function/property (whose receiver may be nullable, e.g. `fun String?.foo()`).
fn is_definitely_non_null_this(token: &SyntaxToken) -> bool {
    let mut inside_type_decl = false;
    let mut current = token.parent();
    while let Some(node) = current {
        match node.kind() {
            SyntaxKind::LAMBDA_EXPR => return false,
            SyntaxKind::FUNCTION_DECL => {
                if function_has_receiver(&node) {
                    return false;
                }
            }
            SyntaxKind::PROPERTY_DECL => {
                if property_has_receiver(&node) {
                    return false;
                }
            }
            SyntaxKind::CLASS_DECL | SyntaxKind::OBJECT_DECL | SyntaxKind::INTERFACE_DECL => {
                inside_type_decl = true;
                break;
            }
            _ => {}
        }
        current = node.parent();
    }
    inside_type_decl
}

fn function_has_receiver(func: &SyntaxNode) -> bool {
    // Between `fun` and `PARAMETER_LIST`, an extension function has a `.` or `?.` token
    // (e.g. `fun String.foo()` or `fun String?.foo()`).
    let mut seen_fun = false;
    for el in func.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::FUN_KW => seen_fun = true,
            NodeOrToken::Node(n) if n.kind() == SyntaxKind::PARAMETER_LIST => break,
            NodeOrToken::Token(tok)
                if seen_fun && matches!(tok.kind(), SyntaxKind::DOT | SyntaxKind::SAFE_CALL) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn property_has_receiver(prop: &SyntaxNode) -> bool {
    let mut seen_kw = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok)
                if matches!(tok.kind(), SyntaxKind::VAL_KW | SyntaxKind::VAR_KW) =>
            {
                seen_kw = true;
            }
            NodeOrToken::Token(tok)
                if matches!(
                    tok.kind(),
                    SyntaxKind::COLON | SyntaxKind::EQ | SyntaxKind::BY_KW
                ) =>
            {
                break;
            }
            NodeOrToken::Token(tok)
                if seen_kw && matches!(tok.kind(), SyntaxKind::DOT | SyntaxKind::SAFE_CALL) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn proven_non_null_identifier(
    ctx: &KotlinInspectionContext<'_>,
    token: &SyntaxToken,
    name: &str,
    usage_offset: rowan::TextSize,
) -> Option<String> {
    // Never reason about shadowed or re-declared names.
    if ctx.is_ambiguously_declared(name) {
        return None;
    }

    let unsafe_type_names = collect_potentially_nullable_type_names(ctx.root());

    // Walk enclosing scopes outward looking for the unique declaration of `name`.
    let mut current = token.parent();
    while let Some(scope) = current {
        match scope.kind() {
            SyntaxKind::BLOCK | SyntaxKind::LAMBDA_EXPR => {
                if let Some(ty) =
                    find_property_type_in_scope(&scope, name, usage_offset, &unsafe_type_names)
                {
                    return Some(ty);
                }
            }
            SyntaxKind::FUNCTION_DECL => {
                if let Some(ty) = find_param_type_in_decl(&scope, name, &unsafe_type_names) {
                    return Some(ty);
                }
            }
            SyntaxKind::CLASS_DECL | SyntaxKind::OBJECT_DECL | SyntaxKind::INTERFACE_DECL => {
                if let Some(ty) = find_param_type_in_decl(&scope, name, &unsafe_type_names) {
                    return Some(ty);
                }
                if let Some(body) = scope
                    .children()
                    .find(|c| c.kind() == SyntaxKind::CLASS_BODY)
                {
                    if let Some(ty) = find_member_property_type(&body, name, &unsafe_type_names) {
                        return Some(ty);
                    }
                }
            }
            SyntaxKind::SOURCE_FILE => {
                if let Some(ty) = find_member_property_type(&scope, name, &unsafe_type_names) {
                    return Some(ty);
                }
            }
            _ => {}
        }
        current = scope.parent();
    }

    None
}

/// Collects type names in the file that could resolve to a nullable type even
/// without a trailing `?`: all `TYPE_PARAMETER` names (whose default upper bound
/// is `Any?`) and all `TYPEALIAS_DECL` names (which may alias a nullable type).
fn collect_potentially_nullable_type_names(root: &SyntaxNode) -> HashSet<String> {
    let mut names = HashSet::new();
    for node in root.descendants() {
        if matches!(
            node.kind(),
            SyntaxKind::TYPE_PARAMETER | SyntaxKind::TYPEALIAS_DECL
        ) {
            if let Some(name) = first_direct_ident(&node) {
                names.insert(name);
            }
        }
    }
    names
}

fn find_param_type_in_decl(
    decl: &SyntaxNode,
    name: &str,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    let param_list = decl
        .children()
        .find(|c| c.kind() == SyntaxKind::PARAMETER_LIST)?;
    for param in param_list
        .children()
        .filter(|c| c.kind() == SyntaxKind::PARAMETER)
    {
        if parameter_name(&param).as_deref() != Some(name) {
            continue;
        }
        return explicit_non_null_type(&param, unsafe_type_names);
    }
    None
}

fn find_property_type_in_scope(
    scope: &SyntaxNode,
    name: &str,
    usage_offset: rowan::TextSize,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    for child in scope.children() {
        if child.kind() != SyntaxKind::PROPERTY_DECL {
            continue;
        }
        // Only consider declarations that appear before the usage.
        if child.text_range().start() >= usage_offset {
            continue;
        }
        if property_name(&child).as_deref() != Some(name) {
            continue;
        }
        return property_non_null_type(&child, unsafe_type_names);
    }
    None
}

fn find_member_property_type(
    container: &SyntaxNode,
    name: &str,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    for child in container.children() {
        if child.kind() != SyntaxKind::PROPERTY_DECL {
            continue;
        }
        if property_name(&child).as_deref() != Some(name) {
            continue;
        }
        return property_non_null_type(&child, unsafe_type_names);
    }
    None
}

fn property_non_null_type(
    prop: &SyntaxNode,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    // Skip delegated properties (`by ...`) unless explicitly typed.
    if let Some(ty) = explicit_non_null_type(prop, unsafe_type_names) {
        return Some(ty);
    }
    // If an explicit type annotation IS present (and was rejected above as nullable/unsafe),
    // do not fall back to the initializer (`val x: String? = "hi"` is nullable!).
    if has_explicit_type_annotation(prop) {
        return None;
    }
    // Otherwise, check for a non-null literal initializer (`val x = "hi"`).
    literal_initializer_type(prop).map(str::to_owned)
}

fn has_explicit_type_annotation(node: &SyntaxNode) -> bool {
    for el in node.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::COLON => return true,
            NodeOrToken::Token(tok) if matches!(tok.kind(), SyntaxKind::EQ | SyntaxKind::BY_KW) => {
                return false;
            }
            _ => {}
        }
    }
    false
}

fn explicit_non_null_type(
    decl: &SyntaxNode,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    let mut seen_colon = false;
    for el in decl.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::COLON => seen_colon = true,
            NodeOrToken::Token(tok) if matches!(tok.kind(), SyntaxKind::EQ | SyntaxKind::BY_KW) => {
                break;
            }
            NodeOrToken::Node(type_node)
                if seen_colon
                    && matches!(
                        type_node.kind(),
                        SyntaxKind::TYPE_REF | SyntaxKind::FUNCTION_TYPE
                    ) =>
            {
                return validate_non_null_type_node(&type_node, unsafe_type_names);
            }
            _ => {}
        }
    }
    None
}

fn validate_non_null_type_node(
    type_node: &SyntaxNode,
    unsafe_type_names: &HashSet<String>,
) -> Option<String> {
    let text = type_node.text().to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return None;
    }
    // Direct QUESTION token means top-level nullable (e.g. `String?`, `(() -> Unit)?`).
    if type_node.children_with_tokens().any(|el| {
        matches!(
            el,
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::QUESTION
        )
    }) {
        return None;
    }

    if type_node.kind() == SyntaxKind::FUNCTION_TYPE {
        return Some(trimmed.to_owned());
    }

    // Extract the leading type name before any `<`.
    let head = trimmed.split('<').next().unwrap_or(trimmed).trim();
    if head.is_empty() {
        return None;
    }
    // Skip single-uppercase-letter type names (commonly generic type parameters from
    // outer/superclass scopes whose upper bound defaults to `Any?`).
    if head.len() == 1 && head.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    // Skip any type parameter or typealias declared in the file.
    if unsafe_type_names.contains(head) {
        return None;
    }

    Some(trimmed.to_owned())
}

fn literal_initializer_type(prop: &SyntaxNode) -> Option<&'static str> {
    let mut seen_eq = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::EQ => seen_eq = true,
            NodeOrToken::Node(node) if seen_eq => {
                if node.kind() != SyntaxKind::LITERAL_EXPR {
                    return None;
                }
                let mut tokens = node.children_with_tokens().filter_map(|child| match child {
                    NodeOrToken::Token(tok) if !tok.kind().is_trivia() => Some(tok),
                    _ => None,
                });
                let only = tokens.next()?;
                if tokens.next().is_some() {
                    return None;
                }
                return non_null_literal_type(only.kind());
            }
            NodeOrToken::Token(tok) if seen_eq && !tok.kind().is_trivia() => {
                return non_null_literal_type(tok.kind());
            }
            _ => {}
        }
    }
    None
}

fn parameter_name(param: &SyntaxNode) -> Option<String> {
    for el in param.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::COLON => break,
            NodeOrToken::Token(tok) if is_identifier_kind(tok.kind()) => {
                return Some(identifier_text(&tok));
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
            NodeOrToken::Token(tok)
                if matches!(tok.kind(), SyntaxKind::VAL_KW | SyntaxKind::VAR_KW) =>
            {
                seen_kw = true;
            }
            NodeOrToken::Token(tok)
                if matches!(
                    tok.kind(),
                    SyntaxKind::COLON | SyntaxKind::EQ | SyntaxKind::BY_KW
                ) =>
            {
                break;
            }
            NodeOrToken::Token(tok) if seen_kw && is_identifier_kind(tok.kind()) => {
                return Some(identifier_text(&tok));
            }
            _ => {}
        }
    }
    None
}

fn first_direct_ident(node: &SyntaxNode) -> Option<String> {
    node.children_with_tokens().find_map(|el| match el {
        NodeOrToken::Token(tok) if is_identifier_kind(tok.kind()) => Some(identifier_text(&tok)),
        _ => None,
    })
}

fn last_significant_element(node: &SyntaxNode) -> Option<NodeOrToken<SyntaxNode, SyntaxToken>> {
    node.children_with_tokens()
        .filter(|el| !el.kind().is_trivia())
        .last()
}

/// Finds the first significant child before a given operator token in `parent`.
pub(crate) fn receiver_before_operator(
    parent: &SyntaxNode,
    operator_range: TextRange,
) -> Option<NodeOrToken<SyntaxNode, SyntaxToken>> {
    let mut prev = None;
    for el in parent.children_with_tokens() {
        if el.kind().is_trivia() {
            continue;
        }
        if el.text_range() == operator_range {
            return prev;
        }
        prev = Some(el);
    }
    None
}
