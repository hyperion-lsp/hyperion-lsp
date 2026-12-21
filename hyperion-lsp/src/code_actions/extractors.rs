// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Extract Refactoring Actions
//!
//! This module provides extraction refactoring actions:
//! - Extract Variable: Extract an expression into a local variable
//! - Extract Method: Extract selected code into a new method
//! - Introduce Constant: Extract a value into a class constant
//! - Introduce Field: Extract an expression into a class field
//! - Introduce Parameter: Extract an expression into a method parameter

use hyperion_parser::modifiers::declaration_modifiers;
use hyperion_parser::syntax::{AstNode, MethodDecl, SyntaxKind, SyntaxNode, SyntaxToken};
use hyperion_semantics::db::FileId;
use hyperion_workspace::{DeclarationNamespace, WorkspaceIndex};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, Range, TextEdit as LspTextEdit, Url, WorkspaceEdit,
};
use tracing::debug;

use super::kinds;
use super::refactoring::RefactoringActions;
use super::semantic_extract::{
    collect_member_var_names, collect_visible_types, enclosing_executable_member,
    enclosing_type_decl, find_exact_expression, infer_cst_expr_type, is_assignment_lhs,
    is_unqualified_callee, member_is_static, parse_java, trimmed_selection_offsets,
    type_parameter_names, unique_identifier,
};
use super::utils::{
    declarators, generate_constant_name, generate_field_name, generate_param_name,
    position_to_offset,
};
use crate::navigation_util::extract_package_from_source;
use crate::position_utils::offset_to_position;

/// Generate an "Extract Variable" refactoring action backed by CST & scope analysis.
pub fn extract_variable_action(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    debug!(
        "Generating semantic extract variable action for range {:?}",
        range
    );
    super::semantic_extract::extract_variable_semantic(range, uri, source_text)
}

/// Generate an "Extract Method" refactoring action backed by CST & dataflow analysis.
pub fn extract_method_action(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    debug!(
        "Generating semantic extract method action for range {:?}",
        range
    );
    super::semantic_extract::extract_method_semantic(range, uri, source_text)
}

/// The expression a selection covers, found in the syntax tree.
struct SelectedExpression {
    expr: SyntaxNode,
    text: String,
    start: usize,
    end: usize,
}

fn selected_expression(range: &Range, source_text: &str) -> Option<SelectedExpression> {
    let (start, end) = trimmed_selection_offsets(source_text, range)?;
    let root = parse_java(source_text);
    let expr = find_exact_expression(&root, start, end)?;
    Some(SelectedExpression {
        expr,
        text: source_text.get(start..end)?.to_string(),
        start,
        end,
    })
}

/// A constant expression (JLS 15.29) written with literals only: the same value
/// whenever and wherever it is evaluated, so it can be a `static final`.
fn is_constant_expression(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::LITERAL_EXPR => node.text().to_string().trim() != "null",
        SyntaxKind::PAREN_EXPR | SyntaxKind::BINARY_EXPR | SyntaxKind::TERNARY_EXPR => {
            node.children().all(|child| is_constant_expression(&child))
        }
        SyntaxKind::UNARY_EXPR => {
            let mutates = node
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .any(|token| {
                    matches!(
                        token.kind(),
                        SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                    )
                });
            !mutates && node.children().all(|child| is_constant_expression(&child))
        }
        SyntaxKind::CAST_EXPR => node.children().all(|child| {
            if child.kind() == SyntaxKind::PRIMITIVE_TYPE {
                true
            } else if child.kind() == SyntaxKind::CLASS_TYPE {
                child.text().to_string().trim() == "String"
            } else {
                is_constant_expression(&child)
            }
        }),
        _ => false,
    }
}

fn field_names(type_node: &SyntaxNode) -> HashSet<String> {
    type_node
        .children()
        .filter(|member| member.kind() == SyntaxKind::FIELD_DECL)
        .flat_map(|member| declarators(&member))
        .map(|(name, _)| name.text().to_string())
        .collect()
}

/// The position just after the `{` that opens a type body, and the
/// indentation members of that body use.
fn type_body_start(type_node: &SyntaxNode, source_text: &str) -> Option<(usize, String)> {
    let brace = type_node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind() == SyntaxKind::L_BRACE)?;
    let insert_pos = usize::from(brace.text_range().end());
    let line_start = source_text[..insert_pos].rfind('\n').map_or(0, |p| p + 1);
    let base_indent: String = source_text[line_start..insert_pos]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    Some((insert_pos, format!("{base_indent}    ")))
}

fn identifiers_of(node: &SyntaxNode) -> HashSet<String> {
    node.descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .filter(|token| token.kind().is_identifier())
        .map(|token| token.text().to_string())
        .collect()
}

fn single_file_action(title: String, uri: &Url, edits: Vec<LspTextEdit>) -> CodeAction {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    CodeAction {
        title,
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn replace_edit(source_text: &str, start: usize, end: usize, new_text: String) -> LspTextEdit {
    LspTextEdit {
        range: Range::new(
            offset_to_position(source_text, start),
            offset_to_position(source_text, end),
        ),
        new_text,
    }
}

/// Generate an "Introduce Constant" refactoring action
///
/// Offered for a constant expression (JLS 15.29) of known type. Anything else
/// would be evaluated once at class initialisation instead of where it stands.
pub fn introduce_constant_action(
    range: &Range,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let selected = selected_expression(range, source_text)?;
    if !is_constant_expression(&selected.expr) {
        return None;
    }
    let const_type = infer_cst_expr_type(&selected.expr, &HashMap::new())?;

    // A constant lives in the innermost class (an interface or enum body has
    // other rules for where a field may go).
    let type_node = enclosing_type_decl(&selected.expr)?;
    if !matches!(
        type_node.kind(),
        SyntaxKind::CLASS_DECL | SyntaxKind::RECORD_DECL
    ) {
        return None;
    }
    let (insert_pos, const_indent) = type_body_start(&type_node, source_text)?;

    let const_name = unique_identifier(
        &generate_constant_name(&selected.text),
        &field_names(&type_node),
    );
    let const_decl = format!(
        "\n{const_indent}private static final {const_type} {const_name} = {};\n",
        selected.text
    );

    Some(single_file_action(
        format!("Introduce Constant '{const_name}'"),
        uri,
        vec![
            replace_edit(source_text, insert_pos, insert_pos, const_decl),
            replace_edit(source_text, selected.start, selected.end, const_name),
        ],
    ))
}

/// The type of an expression in a method of `type_node`, or `None` when it
/// cannot be told from the syntax alone. A field or parameter needs a real
/// type, so there is no `var` and no `Object` to fall back on.
fn introduced_type(
    selected: &SelectedExpression,
    member: &SyntaxNode,
    type_node: &SyntaxNode,
) -> Option<String> {
    let scope_types = collect_visible_types(Some(type_node), Some(member), selected.start);
    let ty = infer_cst_expr_type(&selected.expr, &scope_types)?;
    if matches!(ty.as_str(), "var" | "void" | "Object") {
        return None;
    }
    // A type variable of the method does not exist in the class, and one of
    // the class does not exist in a static field.
    let mut forbidden = type_parameter_names(member);
    if member_is_static(member) {
        forbidden.extend(type_parameter_names(type_node));
    }
    let mentions = ty
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|word| forbidden.iter().any(|name| name == word));
    (!mentions).then_some(ty)
}

/// True when `expr` is part of the `this(...)` / `super(...)` call that starts
/// a constructor: there, `this` does not exist yet (JLS 8.8.7.1).
fn is_in_explicit_constructor_call(constructor: &SyntaxNode, expr: &SyntaxNode) -> bool {
    constructor
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_INVOCATION)
        .any(|call| call.text_range().contains_range(expr.text_range()))
}

/// Generate an "Introduce Field" refactoring action
///
/// The field is assigned where the expression stood, `(field = expr)`, so it
/// is evaluated exactly when and as often as before. It has the expression's
/// type and is `static` in a static member.
pub fn introduce_field_action(range: &Range, uri: &Url, source_text: &str) -> Option<CodeAction> {
    let selected = selected_expression(range, source_text)?;
    if selected
        .text
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    if is_assignment_lhs(&selected.expr)
        || selected
            .expr
            .parent()
            .is_some_and(|parent| parent.kind() == SyntaxKind::EXPR_STMT)
    {
        return None;
    }

    let member = enclosing_executable_member(&selected.expr)?;
    let type_node = enclosing_type_decl(&member)?;
    // A member of an anonymous class is not a member of the type found above.
    if type_node.kind() != SyntaxKind::CLASS_DECL || member.parent().as_ref() != Some(&type_node) {
        return None;
    }
    if member.kind() == SyntaxKind::CONSTRUCTOR_DECL
        && is_in_explicit_constructor_call(&member, &selected.expr)
    {
        return None;
    }
    let field_type = introduced_type(&selected, &member, &type_node)?;
    let static_kw = if member_is_static(&member) {
        "static "
    } else {
        ""
    };

    let mut used = field_names(&type_node);
    used.extend(collect_member_var_names(Some(&member)));
    used.extend(identifiers_of(&selected.expr));
    let field_name = unique_identifier(&generate_field_name(&selected.text), &used);

    let (insert_pos, field_indent) = type_body_start(&type_node, source_text)?;
    let field_decl = format!("\n{field_indent}private {static_kw}{field_type} {field_name};\n");

    Some(single_file_action(
        format!("Introduce Field '{field_name}'"),
        uri,
        vec![
            replace_edit(source_text, insert_pos, insert_pos, field_decl),
            replace_edit(
                source_text,
                selected.start,
                selected.end,
                format!("({field_name} = {})", selected.text),
            ),
        ],
    ))
}

/// Whether the workspace has nothing that a new parameter would break: no use
/// of the method and, unless it cannot be overridden, no subclass to override it.
fn method_signature_is_free_to_change(
    file_id: FileId,
    source_text: &str,
    type_node: &SyntaxNode,
    method: &SyntaxNode,
    workspace_index: &Arc<WorkspaceIndex>,
) -> Option<bool> {
    let name = MethodDecl::cast(method.clone())?.name()?;
    let file_revision = workspace_index.current_file_revision(file_id)?;
    let indexed = workspace_index.get_indexed_revision_content(file_revision)?;
    if indexed.content.as_str() != source_text {
        return None;
    }
    let definition = workspace_index.find_symbol_definition_at_revision_range(
        file_revision,
        workspace_index.current_workspace_revision(),
        hyperion_workspace::TextRange::new(
            u32::from(name.text_range().start()),
            u32::from(name.text_range().end()),
        ),
        DeclarationNamespace::Callable,
    )?;
    let usages = workspace_index
        .find_current_usages_for_symbol_targets(
            std::slice::from_ref(&definition.target),
            Some(definition.workspace_revision),
            || false,
        )
        .ok()?;
    if usages.locations().count() > 0
        || !workspace_index.current_usage_locations_are_current(&usages)
    {
        return Some(false);
    }
    let modifiers = declaration_modifiers(method);
    if modifiers.has(SyntaxKind::STATIC_KW) || modifiers.has(SyntaxKind::FINAL_KW) {
        return Some(true);
    }
    // Only a top-level class has a name that finds its subclasses here.
    if type_node
        .parent()
        .is_none_or(|parent| parent.kind() != SyntaxKind::SOURCE_FILE)
    {
        return Some(false);
    }
    let class_name = type_node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind().is_identifier())?
        .text()
        .to_string();
    let fqn = extract_package_from_source(source_text).map_or_else(
        || class_name.clone(),
        |package| format!("{package}.{class_name}"),
    );
    Some(workspace_index.find_direct_subtypes(&fqn).is_empty())
}

/// Every call of `method` in the file as the edit that gives it the new
/// argument; `None` when a use is not a plain call of that method.
fn call_site_edits(
    root: &SyntaxNode,
    source_text: &str,
    method: &SyntaxNode,
    argument: &str,
    selection: std::ops::Range<usize>,
) -> Option<Vec<LspTextEdit>> {
    let declared = MethodDecl::cast(method.clone())?.name()?;
    let mut edits = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
    {
        if !token.kind().is_identifier()
            || token.text() != declared.text()
            || token.text_range() == declared.text_range()
        {
            continue;
        }
        let call = token
            .parent()
            .filter(|name| name.kind() == SyntaxKind::NAME_EXPR && is_unqualified_callee(name))
            .and_then(|name| name.parent())
            .filter(|call| call.kind() == SyntaxKind::METHOD_CALL_EXPR)?;
        let args = call
            .children()
            .find(|child| child.kind() == SyntaxKind::ARG_LIST)?;
        let close = args
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .filter(|token| token.kind() == SyntaxKind::R_PAREN)
            .last()?;
        let at = usize::from(close.text_range().start());
        if selection.contains(&at) {
            return None;
        }
        let text = if args.children().next().is_some() {
            format!(", {argument}")
        } else {
            argument.to_string()
        };
        edits.push(replace_edit(source_text, at, at, text));
    }
    Some(edits)
}

/// Generate an "Introduce Parameter" refactoring action
///
/// The method gains a parameter of the expression's type. Where that cannot
/// break anything it is offered: a private method has every caller in the
/// file, which receive the expression (only a constant one, which means the
/// same wherever it is evaluated); any other method must have no use and
/// nothing that overrides it.
pub fn introduce_parameter_action(
    file_id: FileId,
    range: &Range,
    uri: &Url,
    source_text: &str,
    workspace_index: &Arc<WorkspaceIndex>,
) -> Option<CodeAction> {
    let selected = selected_expression(range, source_text)?;
    if is_assignment_lhs(&selected.expr)
        || selected
            .expr
            .parent()
            .is_some_and(|parent| parent.kind() == SyntaxKind::EXPR_STMT)
    {
        return None;
    }

    let method = enclosing_executable_member(&selected.expr)?;
    if method.kind() != SyntaxKind::METHOD_DECL {
        return None;
    }
    let type_node = enclosing_type_decl(&method)?;
    if method.parent().as_ref() != Some(&type_node) {
        return None;
    }
    let name = MethodDecl::cast(method.clone())?.name()?;
    // The entry point's signature is fixed, and an annotation (`@Override`,
    // `@Test`, ...) says the signature is not ours to change.
    let has_annotation = method
        .prev_sibling()
        .filter(|sibling| sibling.kind() == SyntaxKind::MODIFIER_LIST)
        .is_some_and(|list| {
            list.descendants()
                .any(|n| n.kind() == SyntaxKind::ANNOTATION)
        });
    if name.text() == "main" || has_annotation {
        return None;
    }
    let params = method
        .children()
        .find(|child| child.kind() == SyntaxKind::PARAM_LIST)?;
    if params
        .descendants_with_tokens()
        .any(|element| element.kind() == SyntaxKind::ELLIPSIS)
    {
        return None;
    }
    // One method of that name: an overload would make the call sites ambiguous.
    let same_name = type_node
        .children()
        .filter_map(MethodDecl::cast)
        .filter(|other| other.name().is_some_and(|n| n.text() == name.text()))
        .count();
    if same_name != 1 {
        return None;
    }
    // The expression must mean the same in the method as in a caller.
    let declared_here = collect_member_var_names(Some(&method));
    if identifiers_of(&selected.expr)
        .iter()
        .any(|ident| declared_here.contains(ident))
        || selected
            .expr
            .descendants()
            .any(|n| n.kind() == SyntaxKind::LAMBDA_EXPR)
    {
        return None;
    }

    let param_type = introduced_type(&selected, &method, &type_node)?;
    let mut used = declared_here;
    used.extend(identifiers_of(&selected.expr));
    let param_name = unique_identifier(&generate_param_name(&selected.text), &used);

    let root = {
        let mut ancestor = method.clone();
        while let Some(parent) = ancestor.parent() {
            ancestor = parent;
        }
        ancestor
    };
    let mut edits = Vec::new();
    if declaration_modifiers(&method).has(SyntaxKind::PRIVATE_KW) {
        if !is_constant_expression(&selected.expr) {
            return None;
        }
        edits.extend(call_site_edits(
            &root,
            source_text,
            &method,
            &selected.text,
            selected.start..selected.end,
        )?);
    } else if !method_signature_is_free_to_change(
        file_id,
        source_text,
        &type_node,
        &method,
        workspace_index,
    )? {
        return None;
    }

    let close = params
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind() == SyntaxKind::R_PAREN)?;
    let close_at = usize::from(close.text_range().start());
    let prefix = if params.children().next().is_some() {
        ", "
    } else {
        ""
    };
    edits.push(replace_edit(
        source_text,
        close_at,
        close_at,
        format!("{prefix}{param_type} {param_name}"),
    ));
    edits.push(replace_edit(
        source_text,
        selected.start,
        selected.end,
        param_name.clone(),
    ));

    Some(single_file_action(
        format!("Introduce Parameter '{param_name}'"),
        uri,
        edits,
    ))
}

/// Generate a variable name from an expression
fn lowercase_first_char(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_lowercase(), chars.as_str()),
        None => String::new(),
    }
}

pub(super) fn generate_variable_name_from_expr(expression: &str) -> String {
    let expr = expression.trim();

    // For method calls like "user.getName()", suggest "name"
    if expr.contains('.') && expr.ends_with(')') {
        if let Some(method_start) = expr.rfind('.') {
            let method = &expr[method_start + 1..];
            if let Some(paren) = method.find('(') {
                let method_name = &method[..paren];
                // Convert "getName" to "name"
                if let Some(name) = method_name.strip_prefix("get").filter(|s| !s.is_empty()) {
                    return lowercase_first_char(name);
                }
                // Convert "isValid" to "valid"
                if let Some(name) = method_name.strip_prefix("is").filter(|s| !s.is_empty()) {
                    return lowercase_first_char(name);
                }
                return method_name.to_lowercase();
            }
        }
    }

    // For "new SomeClass(...)", suggest "someClass"
    if expr.starts_with("new ") {
        if let Some(class_end) = expr.find('(') {
            let class_name = expr[4..class_end].trim();
            if !class_name.is_empty() {
                return lowercase_first_char(class_name);
            }
        }
    }

    // For string literals
    if expr.starts_with('"') && expr.ends_with('"') {
        return "text".to_string();
    }

    // For numeric literals
    if expr.parse::<i64>().is_ok() || expr.parse::<f64>().is_ok() {
        return "value".to_string();
    }

    "extracted".to_string()
}

/// Information about a class declaration
struct ClassInfo {
    name: String,
    start: usize,      // Start of class declaration
    body_start: usize, // Position of opening brace
    body_end: usize,   // Position of closing brace
}

/// Find class declaration at or before a given position
fn find_class_at_position(source: &str, pos: usize) -> Option<ClassInfo> {
    // Search for "class" keyword - allow searching forward a bit too
    let clamped_pos = source.floor_char_boundary(pos.min(source.len()));
    let search_end = source.ceil_char_boundary(clamped_pos.saturating_add(100).min(source.len()));
    let search_region = &source[..search_end];

    // Find "class" keyword nearest to position (prefer before)
    let class_keyword_offset = if let Some(before_offset) = source[..clamped_pos].rfind("class ") {
        before_offset
    } else {
        // Try searching forward
        search_region.find("class ")?
    };
    let class_start = class_keyword_offset;

    // Extract class name
    let after_class = &source[class_start + 6..];
    let name_end_offset = after_class.find(|c: char| !c.is_alphanumeric() && c != '_')?;
    let class_name = after_class[..name_end_offset].trim().to_string();

    if class_name.is_empty() {
        return None;
    }

    let name_end = class_start + 6 + name_end_offset;

    // Find opening brace
    let brace_offset = source[name_end..].find('{')?;
    let body_start = name_end + brace_offset;

    // Find closing brace
    let body_end = find_class_end(source, body_start)?;

    Some(ClassInfo {
        name: class_name,
        start: class_start,
        body_start,
        body_end,
    })
}

/// Find the end of a class body
fn find_class_end(source: &str, body_start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut in_string = false;
    let mut escape_next = false;

    for (i, ch) in source[body_start..].char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }
        if ch == '\\' && in_string {
            escape_next = true;
            continue;
        }
        if ch == '"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(body_start + i);
                }
            }
            _ => {}
        }
    }
    None
}

// ============================================================================
// Move Static Method
// ============================================================================

/// Generate a "Move Static Method to Utility Class" refactoring action
///
/// Offered with the cursor on the header of a static method of a top-level
/// class. The whole declaration (Javadoc, annotations, modifiers) moves into a
/// new utility class in the same package. The action is not offered when the
/// result could not be guaranteed to compile: the method uses other members of
/// its class, or a use of the method cannot be redirected to the new class.
pub fn move_static_method_action(
    file_id: FileId,
    range: &Range,
    uri: &Url,
    source_text: &str,
    workspace_index: &Arc<WorkspaceIndex>,
) -> Option<CodeAction> {
    let start_offset = position_to_offset(source_text, range.start).ok()? as usize;

    // Find the method at cursor position
    let method_info = find_static_method_at_position(source_text, start_offset)?;

    // Generate utility class name based on method name
    let utility_class_name = format!("{}Utils", capitalize_first(&method_info.name));

    let package = extract_package_from_source(source_text);

    // Get the directory path for the new file; never overwrite an existing class.
    let file_path = uri.to_file_path().ok()?;
    let dir = file_path.parent()?;
    let new_file_path = dir.join(format!("{utility_class_name}.java"));
    let utility_fqn = package.as_ref().map_or_else(
        || utility_class_name.clone(),
        |pkg| format!("{pkg}.{utility_class_name}"),
    );
    if new_file_path.exists() || workspace_index.has_class(&utility_fqn) {
        return None;
    }
    let new_file_uri = Url::from_file_path(&new_file_path).ok()?;

    // Generate the new utility class content
    let utility_class_code = generate_utility_class(&package, &utility_class_name, &method_info);

    let mut changes: HashMap<Url, Vec<LspTextEdit>> = HashMap::new();

    // Remove the method (with its modifiers and Javadoc) from the current file
    // and redirect the uses that stay in it.
    let mut own_edits = vec![LspTextEdit {
        range: Range {
            start: offset_to_position(source_text, method_info.start),
            end: offset_to_position(source_text, method_info.end),
        },
        new_text: String::new(),
    }];
    own_edits.extend(redirect_uses(
        &method_info.root,
        source_text,
        &method_info,
        &utility_class_name,
        Some(method_info.start..method_info.end),
        true,
    )?);
    changes.insert(uri.clone(), own_edits);

    // Create new file with utility class
    changes.insert(
        new_file_uri,
        vec![LspTextEdit {
            range: Range {
                start: offset_to_position("", 0),
                end: offset_to_position("", 0),
            },
            new_text: utility_class_code,
        }],
    );

    // The uses of this exact method (not of a method of the same name), taken
    // from the index. It must describe the text in front of us, or the edits
    // computed from it would be positioned against another version.
    let file_revision = workspace_index.current_file_revision(file_id)?;
    let indexed_self = workspace_index.get_indexed_revision_content(file_revision)?;
    if indexed_self.content.as_str() != source_text {
        return None;
    }
    let definition = workspace_index.find_symbol_definition_at_revision_range(
        file_revision,
        workspace_index.current_workspace_revision(),
        hyperion_workspace::TextRange::new(
            u32::try_from(method_info.name_range.start).ok()?,
            u32::try_from(method_info.name_range.end).ok()?,
        ),
        DeclarationNamespace::Callable,
    )?;
    let usages = workspace_index
        .find_current_usages_for_symbol_targets(
            std::slice::from_ref(&definition.target),
            Some(definition.workspace_revision),
            || false,
        )
        .ok()?;
    debug!(
        "Found {} usages of {} for move refactoring",
        usages.locations().count(),
        method_info.name
    );

    for file in &usages.files {
        let indexed = workspace_index.get_indexed_revision_content(file.revision)?;
        let usage_uri = Url::from_file_path(&indexed.file_path).ok()?;
        if usage_uri == *uri {
            continue;
        }
        // Only Java call sites can be redirected.
        if indexed
            .file_path
            .extension()
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("java"))
        {
            return None;
        }
        let root = parse_java(&indexed.content);
        let edits = redirect_uses(
            &root,
            &indexed.content,
            &method_info,
            &utility_class_name,
            None,
            false,
        )?;
        if !edits.is_empty() {
            changes.entry(usage_uri).or_default().extend(edits);
        }
    }

    if !workspace_index.current_usage_locations_are_current(&usages) {
        return None;
    }

    Some(CodeAction {
        title: format!("Move '{}' to '{}'", method_info.name, utility_class_name),
        kind: Some(kinds::refactor_move()),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Edits that point every use of the moved method in one file at the utility
/// class: `Original.name` becomes `Utility.name`, and (only where
/// `allow_unqualified`, i.e. inside the original class) a bare `name(` call
/// gets the `Utility.` qualifier. `None` when a use has any other shape
/// (`obj.name()`, an inherited call, a field of that name): the move would
/// leave it dangling.
fn redirect_uses(
    root: &SyntaxNode,
    source: &str,
    method: &StaticMethodInfo,
    utility_class_name: &str,
    skip: Option<std::ops::Range<usize>>,
    allow_unqualified: bool,
) -> Option<Vec<LspTextEdit>> {
    let mut edits = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
    {
        if !token.kind().is_identifier() || token.text() != method.name {
            continue;
        }
        let range = token.text_range();
        let start = usize::from(range.start());
        if skip.as_ref().is_some_and(|skip| skip.contains(&start)) {
            continue;
        }
        let qualified = previous_significant(&token)
            .filter(|prev| matches!(prev.kind(), SyntaxKind::DOT | SyntaxKind::COLON_COLON));
        if let Some(separator) = qualified {
            let qualifier = previous_significant(&separator)?;
            if !qualifier.kind().is_identifier() || qualifier.text() != method.class_name {
                return None;
            }
            let qualifier_range = qualifier.text_range();
            edits.push(LspTextEdit {
                range: Range {
                    start: offset_to_position(source, usize::from(qualifier_range.start())),
                    end: offset_to_position(source, usize::from(qualifier_range.end())),
                },
                new_text: utility_class_name.to_string(),
            });
        } else {
            let is_call =
                next_significant(&token).is_some_and(|next| next.kind() == SyntaxKind::L_PAREN);
            if !allow_unqualified || !is_call {
                return None;
            }
            let at = offset_to_position(source, start);
            edits.push(LspTextEdit {
                range: Range { start: at, end: at },
                new_text: format!("{utility_class_name}."),
            });
        }
    }
    Some(edits)
}

fn previous_significant(token: &SyntaxToken) -> Option<SyntaxToken> {
    let mut current = token.prev_token();
    while let Some(candidate) = current {
        if !candidate.kind().is_trivia() {
            return Some(candidate);
        }
        current = candidate.prev_token();
    }
    None
}

fn next_significant(token: &SyntaxToken) -> Option<SyntaxToken> {
    let mut current = token.next_token();
    while let Some(candidate) = current {
        if !candidate.kind().is_trivia() {
            return Some(candidate);
        }
        current = candidate.next_token();
    }
    None
}

/// Information about a static method
struct StaticMethodInfo {
    root: SyntaxNode,
    name: String,
    name_range: std::ops::Range<usize>,
    class_name: String,
    /// The declaration with its Javadoc, annotations and modifiers, from the
    /// start of its first line to the end of its last (blank line included).
    start: usize,
    end: usize,
    /// The same declaration as text, without the trailing newline.
    text: String,
    /// Imports of the original file the moved code needs.
    imports: Vec<String>,
}

/// Find the static method whose declaration header holds `pos`.
///
/// Only a method of a top-level class qualifies, and only one that does not use
/// anything else its class declares or inherits: after the move those names
/// would no longer resolve.
fn find_static_method_at_position(source: &str, pos: usize) -> Option<StaticMethodInfo> {
    let pos = source.floor_char_boundary(pos.min(source.len()));
    let root = parse_java(source);

    let decl = root.descendants().find(|node| {
        if node.kind() != SyntaxKind::METHOD_DECL {
            return false;
        }
        let Some(body) = node.children().find(|c| c.kind() == SyntaxKind::BLOCK_STMT) else {
            return false;
        };
        let header_start = node
            .prev_sibling()
            .filter(|sibling| sibling.kind() == SyntaxKind::MODIFIER_LIST)
            .map_or_else(
                || usize::from(node.text_range().start()),
                |modifiers| usize::from(modifiers.text_range().start()),
            );
        (header_start..=usize::from(body.text_range().start())).contains(&pos)
    })?;

    let class = decl.parent().filter(|parent| {
        parent.kind() == SyntaxKind::CLASS_DECL
            && parent
                .parent()
                .is_some_and(|grand| grand.kind() == SyntaxKind::SOURCE_FILE)
    })?;
    let modifiers = declaration_modifiers(&decl);
    if !modifiers.has(SyntaxKind::STATIC_KW) || modifiers.has(SyntaxKind::PRIVATE_KW) {
        return None;
    }
    let name_token = MethodDecl::cast(decl.clone())?.name()?;
    let name = name_token.text().to_string();
    let name_range =
        usize::from(name_token.text_range().start())..usize::from(name_token.text_range().end());
    let class_name = class
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind().is_identifier())?
        .text()
        .to_string();

    // Superclass and interface members are in scope by simple name too.
    if class
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .any(|token| {
            matches!(
                token.kind(),
                SyntaxKind::EXTENDS_KW | SyntaxKind::IMPLEMENTS_KW
            )
        })
    {
        return None;
    }

    // Every other name the class declares, including the class itself.
    let mut siblings: HashSet<String> = HashSet::new();
    siblings.insert(class_name.clone());
    for member in class.children() {
        if member == decl {
            continue;
        }
        let declared = match member.kind() {
            SyntaxKind::FIELD_DECL => member
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .filter(|token| token.kind().is_identifier())
                .map(|token| token.text().to_string())
                .collect::<Vec<_>>(),
            SyntaxKind::METHOD_DECL => MethodDecl::cast(member)
                .and_then(|method| method.name())
                .map(|token| token.text().to_string())
                .into_iter()
                .collect(),
            SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
            | SyntaxKind::ANNOTATION_DECL => member
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .find(|token| token.kind().is_identifier())
                .map(|token| token.text().to_string())
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        siblings.extend(declared);
    }
    // An overload would make every redirected call ambiguous.
    if siblings.contains(&name) {
        return None;
    }

    let mut scanned: Vec<SyntaxToken> = Vec::new();
    if let Some(modifier_list) = decl
        .prev_sibling()
        .filter(|sibling| sibling.kind() == SyntaxKind::MODIFIER_LIST)
    {
        scanned.extend(
            modifier_list
                .descendants_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token),
        );
    }
    scanned.extend(
        decl.descendants_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token),
    );
    let mut used: HashSet<String> = HashSet::new();
    for token in scanned.iter().filter(|t| t.kind().is_identifier()) {
        let selector = previous_significant(token)
            .is_some_and(|prev| matches!(prev.kind(), SyntaxKind::DOT | SyntaxKind::COLON_COLON));
        if !selector && siblings.contains(token.text()) {
            return None;
        }
        used.insert(token.text().to_string());
    }

    let imports = root
        .children()
        .filter(|node| node.kind() == SyntaxKind::IMPORT_DECL)
        .filter_map(|node| {
            let text = node.text().to_string().trim().to_string();
            let target = text.trim_end_matches(';').trim();
            let last = target.rsplit('.').next()?;
            (last == "*" || used.contains(last)).then(|| {
                if text.ends_with(';') {
                    text.clone()
                } else {
                    format!("{text};")
                }
            })
        })
        .collect();

    let range = RefactoringActions::java_declaration_delete_range(&decl, source)?;
    let start = range.start;
    let mut end = range.end;
    // A removed member must not leave a doubled blank line behind.
    let before = source[..start].trim_end_matches([' ', '\t']);
    let after_blank = source[end..].starts_with('\n') || source[end..].starts_with("\r\n");
    let previous_line_blank_or_open = before.is_empty()
        || before.ends_with("{\n")
        || before.ends_with("\n\n")
        || before.ends_with("{\r\n");
    if after_blank && previous_line_blank_or_open {
        end += if source[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
    }
    let text = source[start..range.end]
        .trim_end_matches(['\n', '\r'])
        .to_string();

    Some(StaticMethodInfo {
        root,
        name,
        name_range,
        class_name,
        start,
        end,
        text,
        imports,
    })
}

/// Generate utility class code
fn generate_utility_class(
    package: &Option<String>,
    class_name: &str,
    method: &StaticMethodInfo,
) -> String {
    let mut code = String::new();

    if let Some(pkg) = package {
        code.push_str(&format!("package {pkg};\n\n"));
    }
    if !method.imports.is_empty() {
        for import in &method.imports {
            code.push_str(import);
            code.push('\n');
        }
        code.push('\n');
    }

    code.push_str(&format!("public final class {class_name} {{\n"));
    code.push_str("    private ");
    code.push_str(class_name);
    code.push_str("() {} // Utility class\n\n");
    code.push_str(&method.text);
    code.push_str("\n}\n");

    code
}

/// Capitalize first letter of a string
fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().chain(chars).collect(),
    }
}

// ============================================================================
// Generate Test Class
// ============================================================================

/// Generate a "Create Test Class" code action
///
/// This action is offered when the cursor is on a class declaration and creates
/// a corresponding test class with test method stubs for all public methods.
pub fn generate_test_class_action(
    range: &Range,
    uri: &Url,
    source_text: &str,
) -> Option<CodeAction> {
    let start_offset = position_to_offset(source_text, range.start).ok()? as usize;

    // Find class at cursor position
    let class_info = find_class_at_position(source_text, start_offset)?;

    // Don't offer for test classes or interfaces
    if class_info.name.ends_with("Test") || class_info.name.ends_with("Tests") {
        return None;
    }
    if source_text[class_info.start..class_info.body_start].contains("interface ") {
        return None;
    }

    // Extract package and public methods
    let package = extract_package_from_source(source_text);
    let methods = extract_public_method_names(source_text, &class_info);

    // Generate test class name
    let test_class_name = format!("{}Test", class_info.name);

    // Get the file path and generate test file path
    let file_path = uri.to_file_path().ok()?;

    // Try to find test directory (common patterns: src/test/java, test/)
    let test_dir = find_test_directory(&file_path)?;
    let test_file_path = test_dir.join(format!("{test_class_name}.java"));
    let test_file_uri = Url::from_file_path(&test_file_path).ok()?;

    // Generate test class content
    let test_class_code =
        generate_test_class_code(&package, &test_class_name, &class_info.name, &methods);

    // Create edit to create new file
    let mut changes = HashMap::new();
    changes.insert(
        test_file_uri,
        vec![LspTextEdit {
            range: Range {
                start: offset_to_position("", 0),
                end: offset_to_position("", 0),
            },
            new_text: test_class_code,
        }],
    );

    Some(CodeAction {
        title: format!("Create test class '{test_class_name}'"),
        kind: Some(kinds::source_generate_test()),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Extract public method names from a class
fn extract_public_method_names(source: &str, class: &ClassInfo) -> Vec<String> {
    let mut methods = Vec::new();
    let class_body = &source[class.body_start..class.body_end];

    // Simple regex-free parsing for public methods
    let mut i = 0usize;

    while i < class_body.len() {
        // Look for "public" keyword at start of statement
        if class_body[i..].starts_with("public ") {
            // Skip to find method name (look for opening parenthesis)
            let rest = &class_body[i..];
            if let Some(paren_pos) = rest.find('(') {
                // Check it's not a constructor (no return type between public and name)
                let between = &rest[7..paren_pos];
                let words: Vec<&str> = between.split_whitespace().collect();

                // Methods have at least 2 words: return_type method_name
                if words.len() >= 2 {
                    // Skip static methods for testing
                    if !between.contains("static ") {
                        let method_name = (*words.last().unwrap_or(&"")).to_string();
                        if !method_name.is_empty() {
                            methods.push(method_name);
                        }
                    }
                }
            }

            i += "public ".len();
            continue;
        }

        let Some(ch) = class_body[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
    }

    methods
}

/// Find the test directory for a given source file
fn find_test_directory(source_path: &std::path::Path) -> Option<std::path::PathBuf> {
    // Look for common test directory patterns
    let mut current = source_path.parent()?;

    loop {
        // Check for src/main/java -> src/test/java pattern
        if current.ends_with("main/java") {
            let test_dir = current.parent()?.parent()?.join("test/java");
            if test_dir.exists() {
                return Some(test_dir);
            }
        }

        // Check for src/main -> src/test pattern (simplified)
        if current.ends_with("main") {
            let test_dir = current.parent()?.join("test");
            if test_dir.exists() {
                return Some(test_dir);
            }
        }

        // Check for src -> test pattern
        if current.ends_with("src") {
            let test_dir = current.parent()?.join("test");
            if test_dir.exists() {
                return Some(test_dir);
            }
        }

        // Move up the directory tree
        current = current.parent()?;
    }
}

/// Generate test class code
fn generate_test_class_code(
    package: &Option<String>,
    test_class_name: &str,
    class_under_test: &str,
    methods: &[String],
) -> String {
    let mut code = String::new();

    if let Some(pkg) = package {
        code.push_str(&format!("package {pkg};\n\n"));
    }

    code.push_str("import org.junit.jupiter.api.Test;\n");
    code.push_str("import static org.junit.jupiter.api.Assertions.*;\n\n");

    code.push_str(&format!("class {test_class_name} {{\n\n"));

    // Generate test methods for each public method
    for method in methods {
        code.push_str("    @Test\n");
        code.push_str(&format!("    void test{}() {{\n", capitalize_first(method)));
        code.push_str(&format!("        // TODO: Test {method} method\n"));
        code.push_str("        fail(\"Not yet implemented\");\n");
        code.push_str("    }\n\n");
    }

    // Add default test if no methods
    if methods.is_empty() {
        code.push_str("    @Test\n");
        code.push_str(&format!("    void test{class_under_test}Creation() {{\n"));
        code.push_str(&format!(
            "        // TODO: Test {class_under_test} creation\n"
        ));
        code.push_str("        fail(\"Not yet implemented\");\n");
        code.push_str("    }\n");
    }

    code.push_str("}\n");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Range, Url};

    #[test]
    fn test_extract_variable_is_enabled() {
        let source = "class Foo {\n    void bar() { int a = 1 + 2; }\n}\n";
        let start = source.find("1 + 2").expect("missing expression");
        let end = start + "1 + 2".len();
        let range = Range {
            start: offset_to_position(source, start),
            end: offset_to_position(source, end),
        };
        let uri = Url::parse("file:///test.java").expect("invalid uri");

        let action = extract_variable_action(&range, &uri, source).expect("no action");
        assert!(
            action.disabled.is_none(),
            "expected enabled semantic extract variable"
        );
        let edits = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .and_then(|c| c.get(&uri))
            .expect("missing edits");
        assert!(
            edits
                .iter()
                .any(|e| e.new_text.contains("int ") && e.new_text.contains("= 1 + 2;")),
            "expected typed int variable declaration, got {edits:?}"
        );
    }

    #[test]
    fn test_extract_method_is_enabled() {
        let source = "class Foo {\n    void bar() {\n        int a = 1 + 2;\n    }\n}\n";
        let selection = "int a = 1 + 2;";
        let start = source.find(selection).expect("missing statement");
        let end = start + selection.len();
        let range = Range {
            start: offset_to_position(source, start),
            end: offset_to_position(source, end),
        };
        let uri = Url::parse("file:///test.java").expect("invalid uri");

        let action = extract_method_action(&range, &uri, source).expect("no action");
        assert!(
            action.disabled.is_none(),
            "expected enabled semantic extract method"
        );
        let edits = action
            .edit
            .as_ref()
            .and_then(|e| e.changes.as_ref())
            .and_then(|c| c.get(&uri))
            .expect("missing edits");
        assert!(
            edits
                .iter()
                .any(|e| e.new_text.contains("private void extractedMethod()")),
            "expected private void extractedMethod, got {edits:?}"
        );
    }

    #[test]
    fn test_multibyte_utf8_extractors_do_not_panic() {
        assert_eq!(generate_variable_name_from_expr("user.getÄ()"), "ä");
        assert_eq!(generate_variable_name_from_expr("flag.isØ()"), "ø");
        assert_eq!(generate_variable_name_from_expr("new Über()"), "über");

        let source = format!(
            "// {}\nclass Demo {{ static void run() {{}} }}\n",
            "€".repeat(120)
        );
        // Mid-character byte offsets must never panic
        for pos in [10, 50, 210, source.len().saturating_sub(1)] {
            let _ = find_class_at_position(&source, pos);
            let _ = find_static_method_at_position(&source, pos);
        }
    }
}
