// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Safety-related inspections: resource leaks, null safety, and threading issues.

use crate::position_utils::text_range_to_lsp_range;
use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_workspace::import_resolver::ImportResolver;
use hyperion_workspace::{ImportMap, WorkspaceIndex};
use std::collections::HashSet;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};

// ============================================================================
// Resource Leak Inspection
// ============================================================================

/// Types that implement `AutoCloseable` but hold nothing that must be
/// released: in-memory buffers, whose `close` does nothing, and executors and
/// HTTP clients, which gained `close` in recent Java versions and live as long
/// as the application does.
const NOTHING_TO_RELEASE: &[&str] = &[
    "java.io.ByteArrayInputStream",
    "java.io.ByteArrayOutputStream",
    "java.io.CharArrayReader",
    "java.io.CharArrayWriter",
    "java.io.StringReader",
    "java.io.StringWriter",
    "java.net.http.HttpClient",
    "java.util.concurrent.ExecutorService",
    "java.util.concurrent.ForkJoinPool",
    "java.util.concurrent.ScheduledExecutorService",
    "java.util.concurrent.ScheduledThreadPoolExecutor",
    "java.util.concurrent.ThreadPoolExecutor",
];

/// The `java.nio.file.Files` methods whose stream holds an open directory or
/// file. Every other stream is a pipeline over memory, and closing it is
/// optional.
const STREAMS_OVER_FILES: &[&str] = &["Files.lines(", "Files.list(", "Files.walk(", "Files.find("];

/// Whether a local of this type, initialized this way, has to be closed.
fn must_be_closed(type_fqn: &str, declaration: &SyntaxNode) -> bool {
    if NOTHING_TO_RELEASE.contains(&type_fqn) {
        return false;
    }
    if type_fqn.starts_with("java.util.stream.") {
        let text: String = declaration.text().to_string().split_whitespace().collect();
        return STREAMS_OVER_FILES
            .iter()
            .any(|opener| text.contains(opener));
    }
    true
}

/// The method, constructor, initializer or lambda a declaration belongs to.
fn enclosing_body(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().skip(1).find(|ancestor| {
        matches!(
            ancestor.kind(),
            SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::STATIC_INIT
                | SyntaxKind::INSTANCE_INIT
        )
    })
}

/// Whether the code after a resource's declaration closes it or hands it to
/// someone else: `name.close()`, a use as a whole argument (any method or
/// constructor may close what it is given, or keep it), `return name;`, an
/// assignment of it to something else, or try-with-resources on the variable.
/// In those cases the declaration is not a leak this check can prove.
fn is_closed_or_handed_over(declaration: &SyntaxNode, var_name: &str) -> bool {
    let Some(body) = enclosing_body(declaration) else {
        // No body to look at: say nothing rather than guess.
        return true;
    };
    let after = declaration.text_range().end();
    let tokens: Vec<_> = body
        .descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .filter(|token| !token.kind().is_trivia() && token.text_range().start() >= after)
        .collect();
    let text = |index: Option<usize>| index.and_then(|index| tokens.get(index)).map(|t| t.text());

    tokens.iter().enumerate().any(|(index, token)| {
        if token.kind() != SyntaxKind::IDENT || token.text() != var_name {
            return false;
        }
        let previous = text(index.checked_sub(1));
        let next = text(Some(index + 1));
        let closed = next == Some(".")
            && text(Some(index + 2)) == Some("close")
            && text(Some(index + 3)) == Some("(");
        // `f(name)`, `f(a, name)`, `try (name)`, `try (name; other)`.
        let handed_over =
            matches!(previous, Some("(" | ",")) && matches!(next, Some(")" | "," | ";"));
        // `try (other; name)`.
        let listed_resource = previous == Some(";") && next == Some(")");
        let returned = previous == Some("return") && next == Some(";");
        let assigned_away = previous == Some("=") && matches!(next, Some(";" | ")" | ","));
        closed || handed_over || listed_resource || returned || assigned_away
    })
}

/// Check for resource leaks: a local `AutoCloseable` that is opened in a
/// method and neither closed there nor handed to anyone else.
pub(crate) fn check_resource_leaks(
    syntax: &SyntaxNode,
    source_text: &str,
    workspace_index: &WorkspaceIndex,
    imports: Option<&ImportMap>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let Some(imports) = imports else {
        return diagnostics;
    };
    let resolver = ImportResolver::new(imports, workspace_index);

    for node in syntax.descendants() {
        if node.kind() != SyntaxKind::LOCAL_VAR_DECL {
            continue;
        }

        // Check if this declaration is inside a try-with-resources
        if is_inside_try_with_resources(&node) {
            continue;
        }

        // Extract type name from the declaration
        let type_name = extract_type_name(&node);
        let Some(type_name) = type_name else {
            continue;
        };

        let Some(type_fqn) = resolve_type_fqn(&type_name, &resolver, workspace_index) else {
            continue;
        };

        if !implements_auto_closeable(workspace_index, &type_fqn)
            || !must_be_closed(&type_fqn, &node)
        {
            continue;
        }

        let Some(name_token) = var_name_token(&node) else {
            continue;
        };
        let var_name = name_token.text();
        if is_closed_or_handed_over(&node, var_name) {
            continue;
        }
        let display_type = simple_type_name(&type_fqn);

        // Mark the variable, not the statement that declares it.
        let lsp_range = text_range_to_lsp_range(name_token.text_range(), source_text);

        diagnostics.push(Diagnostic {
            range: lsp_range,
            severity: Some(DiagnosticSeverity::WARNING),
            code: Some(NumberOrString::String("resource_leak".to_string())),
            code_description: None,
            source: Some("hyperion-lint".to_string()),
            message: format!(
                "Resource '{var_name}' of type '{display_type}' should be managed with try-with-resources"
            ),
            related_information: None,
            tags: None,
            data: None,
        });
    }

    diagnostics
}

/// Check if a node is inside a try-with-resources RESOURCE_SPEC
fn is_inside_try_with_resources(node: &SyntaxNode) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        // Check for TRY_STMT which is the actual node created by the parser
        if parent.kind() == SyntaxKind::TRY_STMT {
            // Check if there's a RESOURCE_SPEC, and if our node is inside it
            for child in parent.children() {
                if child.kind() == SyntaxKind::RESOURCE_SPEC {
                    // Found a RESOURCE_SPEC, check if our node is inside it
                    if child.text_range().contains_range(node.text_range()) {
                        return true;
                    }
                }
            }
        }
        current = parent.parent();
    }
    false
}

/// Extract the type name from a LOCAL_VAR_DECL
fn extract_type_name(node: &SyntaxNode) -> Option<String> {
    for child in node.children_with_tokens() {
        match child.kind() {
            SyntaxKind::CLASS_TYPE => {
                // The CLASS_TYPE may contain QUALIFIED_NAME or direct IDENTs
                if let Some(child_node) = child.as_node() {
                    return extract_qualified_name_from_type(child_node);
                }
            }
            SyntaxKind::ARRAY_TYPE => {
                // For arrays, get the element type
                if let Some(child_node) = child.as_node() {
                    for inner in child_node.children() {
                        if inner.kind() == SyntaxKind::CLASS_TYPE {
                            return extract_qualified_name_from_type(&inner);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract the qualified (or simple) name from a CLASS_TYPE node
fn extract_qualified_name_from_type(type_node: &SyntaxNode) -> Option<String> {
    // First check for QUALIFIED_NAME
    for child in type_node.children() {
        if child.kind() == SyntaxKind::QUALIFIED_NAME {
            let mut qualified = String::new();
            for token in child.descendants_with_tokens() {
                if let Some(t) = token.as_token() {
                    if matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::DOT) {
                        qualified.push_str(t.text());
                    }
                }
            }
            if !qualified.is_empty() {
                return Some(qualified);
            }
        }
    }

    // Fallback: look for direct IDENT
    for token in type_node.children_with_tokens() {
        if token.kind() == SyntaxKind::IDENT {
            if let Some(t) = token.as_token() {
                return Some(t.text().to_string());
            }
        }
    }

    None
}

/// The name token of the variable a LOCAL_VAR_DECL declares
fn var_name_token(node: &SyntaxNode) -> Option<hyperion_parser::SyntaxToken> {
    let mut found_type = false;
    for child in node.children_with_tokens() {
        match child.kind() {
            SyntaxKind::CLASS_TYPE
            | SyntaxKind::PRIMITIVE_TYPE
            | SyntaxKind::ARRAY_TYPE
            | SyntaxKind::VAR_KW => {
                found_type = true;
            }
            SyntaxKind::EQ => break,
            SyntaxKind::IDENT if found_type => {
                return child.into_token();
            }
            _ => {}
        }
    }
    None
}

fn resolve_type_fqn(
    type_name: &str,
    resolver: &ImportResolver<'_>,
    workspace_index: &WorkspaceIndex,
) -> Option<String> {
    let candidates = resolver.resolve(type_name);
    let mut matches = Vec::new();

    for candidate in candidates {
        if workspace_index.get_symbol(&candidate).is_some() {
            matches.push(candidate);
        }
    }

    if matches.len() == 1 {
        return matches.pop();
    }

    None
}

fn implements_auto_closeable(workspace_index: &WorkspaceIndex, type_fqn: &str) -> bool {
    let mut to_visit = vec![type_fqn.to_string()];
    let mut visited = HashSet::new();

    while let Some(current) = to_visit.pop() {
        if !visited.insert(current.clone()) {
            continue;
        }

        if current == "java.lang.AutoCloseable" || current == "java.io.Closeable" {
            return true;
        }

        // Recorded symbol edges retain source spellings (`AutoCloseable`,
        // imported aliases, and so on). Walking them directly silently loses
        // package/import context and can also assign an interface the
        // superclass role. The workspace hierarchy API resolves both name and
        // role against the declaration's exact import context and fails closed
        // on missing or ambiguous targets.
        to_visit.extend(workspace_index.direct_supertypes(&current));
    }

    false
}

fn simple_type_name(type_fqn: &str) -> String {
    type_fqn.rsplit('.').next().unwrap_or(type_fqn).to_string()
}

// ============================================================================
// Null Safety Inspection
// ============================================================================

/// Methods that may return null (heuristic-based detection)
const NULLABLE_METHODS: &[&str] = &[
    // Map/Collection methods
    "get",
    "remove",
    "putIfAbsent",
    "replace",
    // Optional unwrapping that can return null
    "orElse",
    "orElseGet",
    // Stream terminal operations
    "findFirst",
    "findAny",
    "max",
    "min",
    "reduce",
    // Reflection/parsing
    "forName",
    "getMethod",
    "getField",
    "getResource",
    "parse",
    // I/O that can return null
    "readLine",
    "getProperty",
    "getenv",
];

/// Check for potential null pointer dereference issues
pub(crate) fn check_null_safety(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Track variables that might be null
    let mut potentially_null_vars: HashSet<String> = HashSet::new();

    for node in syntax.descendants() {
        // Check for explicit null assignments
        if node.kind() == SyntaxKind::LOCAL_VAR_DECL {
            if let Some((var_name, is_null)) = check_null_assignment(&node) {
                if is_null {
                    potentially_null_vars.insert(var_name);
                }
            }
        }

        // Check for assignments from nullable methods
        if node.kind() == SyntaxKind::LOCAL_VAR_DECL || node.kind() == SyntaxKind::ASSIGNMENT_EXPR {
            if let Some((var_name, method_name)) = extract_assignment_from_method(&node) {
                if NULLABLE_METHODS.iter().any(|&m| method_name == m) {
                    potentially_null_vars.insert(var_name);
                }
            }
        }

        // Check for method calls on potentially null variables without null check
        if node.kind() == SyntaxKind::METHOD_CALL_EXPR {
            if let Some(receiver_name) = extract_method_call_receiver(&node) {
                if potentially_null_vars.contains(&receiver_name) {
                    // Check if there's a null check before this
                    if !has_null_check_before(&node, &receiver_name, syntax) {
                        let range = node.text_range();
                        let lsp_range = text_range_to_lsp_range(range, source_text);

                        diagnostics.push(Diagnostic {
                            range: lsp_range,
                            severity: Some(DiagnosticSeverity::WARNING),
                            code: Some(NumberOrString::String(
                                "potential_null_pointer".to_string(),
                            )),
                            code_description: None,
                            source: Some("hyperion-lint".to_string()),
                            message: format!(
                                "Potential null pointer: '{receiver_name}' may be null"
                            ),
                            related_information: None,
                            tags: None,
                            data: None,
                        });

                        // Only report once per variable
                        potentially_null_vars.remove(&receiver_name);
                    }
                }
            }
        }

        // Check for method chains on nullable results
        // Pattern: obj.get(...).something() or similar where get() may return null
        // Check at statement/declaration level to see the full chain
        if node.kind() == SyntaxKind::LOCAL_VAR_DECL || node.kind() == SyntaxKind::EXPR_STMT {
            if let Some(chain_issue) = check_method_chain_null_safety(&node, source_text) {
                diagnostics.push(chain_issue);
            }
        }
    }

    diagnostics
}

/// Check if a variable declaration assigns null
fn check_null_assignment(node: &SyntaxNode) -> Option<(String, bool)> {
    let mut var_name = None;
    let mut is_null = false;
    let mut found_type = false;

    for child in node.children_with_tokens() {
        match child.kind() {
            SyntaxKind::CLASS_TYPE | SyntaxKind::ARRAY_TYPE => {
                found_type = true;
            }
            SyntaxKind::IDENT if found_type && var_name.is_none() => {
                if let Some(token) = child.as_token() {
                    var_name = Some(token.text().to_string());
                }
            }
            SyntaxKind::NULL_LITERAL => {
                is_null = true;
            }
            _ => {}
        }
    }

    var_name.map(|name| (name, is_null))
}

/// Extract variable name and method name from an assignment
fn extract_assignment_from_method(node: &SyntaxNode) -> Option<(String, String)> {
    let text = node.text().to_string();

    // Look for pattern: varName = expr.methodName(...)
    let eq_pos = text.find('=')?;
    let before_eq = text[..eq_pos].trim();
    let after_eq = text[eq_pos + 1..].trim();

    // Get variable name (last word before =)
    let var_name = before_eq.split_whitespace().last()?.to_string();

    // Get method name (look for .methodName( pattern)
    if let Some(dot_pos) = after_eq.rfind('.') {
        let after_dot = &after_eq[dot_pos + 1..];
        if let Some(paren_pos) = after_dot.find('(') {
            let method_name = after_dot[..paren_pos].trim().to_string();
            if !method_name.is_empty() {
                return Some((var_name, method_name));
            }
        }
    }

    None
}

/// Extract the receiver name from a method call expression
fn extract_method_call_receiver(node: &SyntaxNode) -> Option<String> {
    // METHOD_CALL_EXPR only contains the arguments ()
    // We need to look at the parent (EXPR_STMT) or the full expression context
    let text = if let Some(parent) = node.parent() {
        // Check if parent contains a useful text (EXPR_STMT has the full call)
        let parent_text = parent.text().to_string();
        if parent_text.contains('.') {
            parent_text
        } else {
            node.text().to_string()
        }
    } else {
        node.text().to_string()
    };

    // Look for pattern: receiver.methodName(
    let dot_pos = text.find('.')?;
    let receiver = text[..dot_pos].trim();

    // Make sure it's a simple identifier (strip any leading whitespace or line characters)
    let receiver = receiver.lines().last().unwrap_or(receiver).trim();

    if receiver.chars().all(|c| c.is_alphanumeric() || c == '_') && !receiver.is_empty() {
        return Some(receiver.to_string());
    }

    None
}

/// Check if there's a null check before the given node
fn has_null_check_before(node: &SyntaxNode, var_name: &str, syntax: &SyntaxNode) -> bool {
    // Look for if (varName != null) or if (varName == null) patterns before this node
    let node_start = node.text_range().start();

    for if_node in syntax.descendants() {
        if if_node.kind() != SyntaxKind::IF_STMT {
            continue;
        }

        let if_start = if_node.text_range().start();
        let if_end = if_node.text_range().end();

        // Check if this if statement contains our node
        if if_start < node_start && if_end > node_start {
            let if_text = if_node.text().to_string();

            // Check for null check patterns
            if if_text.contains(&format!("{var_name} != null"))
                || if_text.contains(&format!("{var_name} == null"))
                || if_text.contains(&format!("null != {var_name}"))
                || if_text.contains(&format!("null == {var_name}"))
                || if_text.contains(&format!("Objects.nonNull({var_name})"))
                || if_text.contains(&format!("Objects.isNull({var_name})"))
            {
                return true;
            }
        }
    }

    false
}

/// Check method chains for potential null safety issues
fn check_method_chain_null_safety(node: &SyntaxNode, source_text: &str) -> Option<Diagnostic> {
    let text = node.text().to_string();

    // Look for patterns like .get(...).something or .findFirst().something
    for nullable_method in NULLABLE_METHODS {
        let pattern = format!(".{nullable_method}(");
        if let Some(pos) = text.find(&pattern) {
            // Check if there's another method call or field access after this
            let after_method = &text[pos + pattern.len()..];

            // Find the closing paren
            let mut depth = 1;
            let mut close_pos = 0;
            for (i, c) in after_method.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }

            // Check what comes after the closing paren
            if close_pos > 0 && close_pos + 1 < after_method.len() {
                let after_close = after_method[close_pos + 1..].trim_start();
                if after_close.starts_with('.') {
                    // There's a method call on something that might be null
                    let range = node.text_range();
                    let lsp_range = text_range_to_lsp_range(range, source_text);

                    return Some(Diagnostic {
                        range: lsp_range,
                        severity: Some(DiagnosticSeverity::WARNING),
                        code: Some(NumberOrString::String(
                            "unchecked_nullable_chain".to_string(),
                        )),
                        code_description: None,
                        source: Some("hyperion-lint".to_string()),
                        message: format!(
                            "Method chain on potentially null result of '{nullable_method}'"
                        ),
                        related_information: None,
                        tags: None,
                        data: None,
                    });
                }
            }
        }
    }

    None
}

// ============================================================================
// Threading Inspection
// ============================================================================

/// Check for common threading issues
pub(crate) fn check_threading_issues(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    for node in syntax.descendants() {
        // Check for Thread.sleep() in synchronized blocks
        if node.kind() == SyntaxKind::SYNCHRONIZED_STMT {
            if let Some(d) = check_sleep_in_synchronized(&node, source_text) {
                diagnostics.push(d);
            }
        }

        // Check for wait/notify outside synchronized
        if node.kind() == SyntaxKind::EXPR_STMT {
            if let Some(d) = check_wait_notify_outside_synchronized(&node, source_text) {
                diagnostics.push(d);
            }
        }

        // Check for synchronized on non-final fields
        if node.kind() == SyntaxKind::SYNCHRONIZED_STMT {
            if let Some(d) = check_synchronized_on_non_final(&node, syntax, source_text) {
                diagnostics.push(d);
            }
        }
    }

    diagnostics
}

fn check_sleep_in_synchronized(node: &SyntaxNode, source_text: &str) -> Option<Diagnostic> {
    // Look for Thread.sleep() calls inside the synchronized block
    for descendant in node.descendants() {
        let text = descendant.text().to_string();
        if text.contains("Thread.sleep") || text.contains("sleep(") {
            // Check if it's a method call
            if descendant.kind() == SyntaxKind::METHOD_CALL_EXPR
                || descendant.kind() == SyntaxKind::EXPR_STMT
            {
                let range = descendant.text_range();
                let lsp_range = text_range_to_lsp_range(range, source_text);

                return Some(Diagnostic {
                    range: lsp_range,
                    severity: Some(DiagnosticSeverity::WARNING),
                    code: Some(NumberOrString::String(
                        "sleep_in_synchronized".to_string(),
                    )),
                    code_description: None,
                    source: Some("hyperion-lint".to_string()),
                    message: "Thread.sleep() called while holding a lock - use wait() or a scheduling mechanism instead".to_string(),
                    related_information: None,
                    tags: None,
                    data: None,
                });
            }
        }
    }
    None
}

fn check_wait_notify_outside_synchronized(
    node: &SyntaxNode,
    source_text: &str,
) -> Option<Diagnostic> {
    let text = node.text().to_string();

    // Check for wait/notify/notifyAll calls
    let is_wait_notify =
        text.contains(".wait(") || text.contains(".notify(") || text.contains(".notifyAll(");

    if !is_wait_notify {
        return None;
    }

    // Check if we're inside a synchronized block/method
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == SyntaxKind::SYNCHRONIZED_STMT {
            return None; // Inside synchronized - OK
        }
        // Check if parent method is synchronized
        if parent.kind() == SyntaxKind::METHOD_DECL {
            if hyperion_parser::modifiers::declaration_modifiers(&parent)
                .has(SyntaxKind::SYNCHRONIZED_KW)
            {
                return None;
            }
            break;
        }
        current = parent.parent();
    }

    // wait/notify outside synchronized
    let range = node.text_range();
    let lsp_range = text_range_to_lsp_range(range, source_text);

    Some(Diagnostic {
        range: lsp_range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "wait_notify_without_sync".to_string(),
        )),
        code_description: None,
        source: Some("hyperion-lint".to_string()),
        message: "wait()/notify() should be called within synchronized context".to_string(),
        related_information: None,
        tags: None,
        data: None,
    })
}

/// Check for synchronized on non-final fields
fn check_synchronized_on_non_final(
    node: &SyntaxNode,
    syntax: &SyntaxNode,
    source_text: &str,
) -> Option<Diagnostic> {
    let node_text = node.text().to_string();

    // Extract the lock expression from synchronized(expr)
    let lock_start = node_text.find('(')? + 1;
    let lock_end = lock_start + node_text[lock_start..].find(')')?;
    let lock_expr = node_text[lock_start..lock_end].trim();

    // Skip if empty, "this", or a class literal (Java class literal, not file extension)
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    if lock_expr.is_empty() || lock_expr == "this" || lock_expr.ends_with(".class") {
        return None;
    }

    // Check if the lock expression is a field and if it's final
    for field_node in syntax.descendants() {
        if field_node.kind() == SyntaxKind::FIELD_DECL {
            let field_text = field_node.text().to_string();

            // Check if this field matches the lock expression
            if !field_text.contains(lock_expr) {
                continue;
            }

            let is_final = hyperion_parser::modifiers::declaration_modifiers(&field_node)
                .has(SyntaxKind::FINAL_KW);

            if !is_final {
                let range = node.text_range();
                let lsp_range = text_range_to_lsp_range(range, source_text);

                return Some(Diagnostic {
                    range: lsp_range,
                    severity: Some(DiagnosticSeverity::WARNING),
                    code: Some(NumberOrString::String("sync_on_non_final".to_string())),
                    code_description: None,
                    source: Some("hyperion-lint".to_string()),
                    message: format!(
                        "Synchronized on non-final field '{lock_expr}' - field may be reassigned"
                    ),
                    related_information: None,
                    tags: None,
                    data: None,
                });
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_java(code: &str) -> SyntaxNode {
        let tokens: Vec<_> = hyperion_parser::Lexer::new(code).collect();
        let (green, _) = hyperion_parser::Parser::parse(tokens);
        SyntaxNode::new_root(green)
    }

    #[test]
    fn test_malformed_synchronized_does_not_panic() {
        let code = "class A { Object lock; void f() { synchronized) ( {} } }";
        let syntax = parse_java(code);
        let diags = check_threading_issues(&syntax, code);
        assert!(diags.is_empty());
    }

    #[test]
    fn test_synchronized_modifier_does_not_bleed_to_later_method() {
        let code = r#"
class A {
    synchronized void first() {
        this.notify();
    }

    void second() {
        this.notify();
    }
}
"#;
        let syntax = parse_java(code);
        let diags = check_threading_issues(&syntax, code);
        let wait_notify_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                matches!(
                    &d.code,
                    Some(NumberOrString::String(code)) if code == "wait_notify_without_sync"
                )
            })
            .collect();
        assert_eq!(
            wait_notify_diags.len(),
            1,
            "second() should be flagged even after a preceding synchronized method: {diags:?}"
        );
        assert_eq!(wait_notify_diags[0].range.start.line, 7);
    }
}
