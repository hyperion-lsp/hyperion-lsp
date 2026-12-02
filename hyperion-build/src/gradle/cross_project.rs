// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Applying a root build's `subprojects { }` block to one subproject.
//!
//! Such blocks often branch on the project they configure:
//!
//! ```groovy
//! subprojects {
//!     if (name == 'app') { dependencies { implementation 'x:y:1' } }
//! }
//! ```
//!
//! [`select_project_branches`] keeps the branch that runs for one project.
//! Only conditions about the project's name or path are evaluated. Any other
//! `if` stays as it is, so the static model reads both of its branches.

use super::syntax::closing_delimiter;

/// The project a cross-project block is applied to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProjectIdentity<'a> {
    /// The last segment of the path, such as `app`.
    pub(crate) name: &'a str,
    /// The Gradle path, such as `:services:app`.
    pub(crate) path: &'a str,
}

/// `block` with every `if` about the project's name or path replaced by the
/// branch that runs for `project`.
pub(crate) fn select_project_branches(block: &str, project: ProjectIdentity) -> String {
    let mut result = String::with_capacity(block.len());
    let mut copied_until = 0;
    let mut search_from = 0;
    while let Some(statement) = next_if_statement(block, search_from) {
        match evaluate(statement.condition, project) {
            Some(holds) => {
                result.push_str(&block[copied_until..statement.span.start]);
                let chosen = if holds {
                    Some(statement.then_body)
                } else {
                    statement.else_part
                };
                if let Some(chosen) = chosen {
                    result.push_str(&select_project_branches(chosen, project));
                }
                copied_until = statement.span.end;
                search_from = statement.span.end;
            }
            None => search_from = statement.then_start,
        }
    }
    result.push_str(&block[copied_until..]);
    result
}

struct IfStatement<'a> {
    /// From `if` to the end of the last branch.
    span: std::ops::Range<usize>,
    condition: &'a str,
    /// Where the `then` branch's body starts, so a search can continue inside it.
    then_start: usize,
    then_body: &'a str,
    /// The `else` branch: a block body, or a whole `if` statement for `else if`.
    else_part: Option<&'a str>,
}

fn next_if_statement(text: &str, from: usize) -> Option<IfStatement<'_>> {
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in text[from..].char_indices() {
        let start = from + offset;
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                quote = None;
            }
            continue;
        }
        if matches!(c, '\'' | '"') {
            quote = Some(c);
            continue;
        }
        if let Some(statement) = if_statement_at(text, start) {
            return Some(statement);
        }
    }
    None
}

fn if_statement_at(text: &str, start: usize) -> Option<IfStatement<'_>> {
    if !text[start..].starts_with("if") {
        return None;
    }
    let before = text[..start].chars().next_back();
    if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
        return None;
    }
    let open_paren = skip_whitespace(text, start + 2);
    if text.as_bytes().get(open_paren) != Some(&b'(') {
        return None;
    }
    let close_paren = closing_delimiter(text, open_paren)?;
    let open_brace = skip_whitespace(text, close_paren + 1);
    if text.as_bytes().get(open_brace) != Some(&b'{') {
        return None;
    }
    let close_brace = closing_delimiter(text, open_brace)?;
    let mut end = close_brace + 1;
    let mut else_part = None;
    let after_then = skip_whitespace(text, end);
    if text[after_then..].starts_with("else") {
        let after_else = skip_whitespace(text, after_then + 4);
        if text.as_bytes().get(after_else) == Some(&b'{') {
            let close = closing_delimiter(text, after_else)?;
            else_part = Some(&text[after_else + 1..close]);
            end = close + 1;
        } else if let Some(nested) = if_statement_at(text, after_else) {
            else_part = Some(&text[after_else..nested.span.end]);
            end = nested.span.end;
        }
    }
    Some(IfStatement {
        span: start..end,
        condition: &text[open_paren + 1..close_paren],
        then_start: open_brace + 1,
        then_body: &text[open_brace + 1..close_brace],
        else_part,
    })
}

fn skip_whitespace(text: &str, from: usize) -> usize {
    let rest = &text[from..];
    from + rest.len() - rest.trim_start().len()
}

/// Whether `condition` holds for `project`, or `None` when it depends on
/// anything other than the project's name or path.
fn evaluate(condition: &str, project: ProjectIdentity) -> Option<bool> {
    let condition = strip_outer_parentheses(condition.trim());
    if let Some(parts) = split_top_level(condition, "||") {
        return any_of(parts.iter().map(|part| evaluate(part, project)));
    }
    if let Some(parts) = split_top_level(condition, "&&") {
        return all_of(parts.iter().map(|part| evaluate(part, project)));
    }
    if let Some(negated) = condition.strip_prefix('!') {
        if !negated.starts_with('=') {
            return evaluate(negated, project).map(|holds| !holds);
        }
    }
    for (operator, equal) in [("==", true), ("!=", false)] {
        if let Some((left, right)) = condition.split_once(operator) {
            let (left, right) = (left.trim(), right.trim());
            let (property, literal) = match (
                project_property(left, project),
                project_property(right, project),
            ) {
                (Some(property), None) => (property, string_literal(right)?),
                (None, Some(property)) => (property, string_literal(left)?),
                _ => return None,
            };
            return Some((property == literal) == equal);
        }
    }
    if let Some((left, right)) = condition.split_once(" in ") {
        let property = project_property(left.trim(), project)?;
        return Some(list_literal(right.trim())?.contains(&property));
    }
    if let Some((receiver, call)) = condition.rsplit_once('.') {
        if let Some(property) = project_property(receiver.trim(), project) {
            let (method, argument) = call.split_once('(')?;
            let argument = string_literal(argument.strip_suffix(')')?.trim())?;
            return match method.trim() {
                "startsWith" => Some(property.starts_with(argument)),
                "endsWith" => Some(property.ends_with(argument)),
                "contains" => Some(property.contains(argument)),
                "equals" => Some(property == argument),
                _ => None,
            };
        }
        let (method, argument) = call.split_once('(')?;
        if method.trim() == "contains" {
            let property = project_property(argument.strip_suffix(')')?.trim(), project)?;
            return Some(list_literal(receiver.trim())?.contains(&property));
        }
    }
    None
}

/// The value of `name`, `project.name`, `it.path` and the like.
fn project_property<'a>(expression: &str, project: ProjectIdentity<'a>) -> Option<&'a str> {
    let property = ["project.", "it.", "delegate."]
        .iter()
        .find_map(|receiver| expression.strip_prefix(receiver))
        .unwrap_or(expression);
    match property {
        "name" => Some(project.name),
        "path" => Some(project.path),
        _ => None,
    }
}

fn string_literal(text: &str) -> Option<&str> {
    let text = text.trim();
    for quote in ['\'', '"'] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            if !inner.contains(quote) && !inner.contains('$') {
                return Some(inner);
            }
        }
    }
    None
}

/// The strings of `['a', 'b']`, `listOf("a", "b")` or `setOf("a")`.
fn list_literal(text: &str) -> Option<Vec<&str>> {
    let text = text.trim();
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .or_else(|| {
            ["listOf(", "setOf("]
                .iter()
                .find_map(|prefix| text.strip_prefix(prefix))
                .and_then(|rest| rest.strip_suffix(')'))
        })?;
    inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(string_literal)
        .collect()
}

fn strip_outer_parentheses(mut text: &str) -> &str {
    while text.starts_with('(') && closing_delimiter(text, 0) == Some(text.len() - 1) {
        text = text[1..text.len() - 1].trim();
    }
    text
}

/// `text` split at each `operator` outside parentheses, brackets and quotes,
/// or `None` when the operator does not occur there.
fn split_top_level<'a>(text: &'a str, operator: &str) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut depth = 0_i32;
    let mut quote = None;
    let mut part_start = 0;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let c = bytes[index];
        if let Some(delimiter) = quote {
            if c == delimiter {
                quote = None;
            }
        } else if c == b'\'' || c == b'"' {
            quote = Some(c);
        } else if matches!(c, b'(' | b'[') {
            depth += 1;
        } else if matches!(c, b')' | b']') {
            depth -= 1;
        } else if depth == 0 && text[index..].starts_with(operator) {
            parts.push(&text[part_start..index]);
            index += operator.len();
            part_start = index;
            continue;
        }
        index += 1;
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(&text[part_start..]);
    Some(parts)
}

fn any_of(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut unknown = false;
    for value in values {
        match value {
            Some(true) => return Some(true),
            Some(false) => {}
            None => unknown = true,
        }
    }
    (!unknown).then_some(false)
}

fn all_of(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut unknown = false;
    for value in values {
        match value {
            Some(false) => return Some(false),
            Some(true) => {}
            None => unknown = true,
        }
    }
    (!unknown).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: ProjectIdentity = ProjectIdentity {
        name: "app",
        path: ":services:app",
    };

    fn selected(block: &str) -> String {
        select_project_branches(block, APP)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn a_name_comparison_keeps_the_branch_that_runs() {
        assert_eq!(
            selected("a() if (name == 'app') { b() } c()"),
            "a() b() c()"
        );
        assert_eq!(
            selected("a() if (project.name != \"app\") { b() } c()"),
            "a() c()"
        );
        assert_eq!(
            selected("if ('lib' == it.name) { b() } else { c() }"),
            "c()"
        );
    }

    #[test]
    fn else_if_chains_and_nested_conditions_are_followed() {
        let block = "if (name == 'lib') { a() } else if (path.startsWith(':services')) { if (name in ['app', 'web']) { b() } } else { c() }";
        assert_eq!(selected(block), "b()");
    }

    #[test]
    fn list_membership_and_logical_operators_are_evaluated() {
        assert_eq!(
            selected("if (listOf(\"app\", \"web\").contains(name)) { a() }"),
            "a()"
        );
        assert_eq!(
            selected("if (name == 'app' && !path.endsWith('x')) { a() }"),
            "a()"
        );
        assert_eq!(selected("if (name == 'lib' || name == 'web') { a() }"), "");
    }

    #[test]
    fn a_condition_about_anything_else_keeps_both_branches() {
        let block = "if (hasProperty('ci')) { a() } else { b() }";
        assert_eq!(selected(block), block);
        assert_eq!(
            selected("if (findProperty('x') && name == 'app') { a() }"),
            "if (findProperty('x') && name == 'app') { a() }"
        );
    }

    #[test]
    fn a_condition_inside_an_unknown_branch_is_still_evaluated() {
        assert_eq!(
            selected("if (ci) { if (name == 'lib') { a() } b() }"),
            "if (ci) { b() }"
        );
    }

    #[test]
    fn if_inside_strings_and_identifiers_is_not_a_statement() {
        let block = "verify 'if (name == x) {' ; notif (name == 'lib') { a() }";
        assert_eq!(selected(block), block);
    }
}
