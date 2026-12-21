// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Style-related inspections: unused variables/imports/parameters, dead code,
//! empty catch blocks, string comparison, redundant modifiers, missing override,
//! and magic numbers.

use crate::position_utils::text_range_to_lsp_range;
use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use rowan::TextRange;
use std::collections::{HashMap, HashSet};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, DiagnosticTag, NumberOrString};

use super::find_containing_scope;

/// Check for unused local variables
pub(crate) fn check_unused_variables(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Collect all local variable declarations with their scope and range
    // Structure: (var_name, var_range, scope_range) -> is_used
    let mut local_vars: Vec<(String, TextRange, TextRange)> = Vec::new();

    // First pass: collect all LOCAL_VAR_DECL with their containing scope
    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::LOCAL_VAR_DECL {
            // Find the containing scope for this declaration
            let scope = match find_containing_scope(&node) {
                Some(s) => s,
                None => continue, // Skip if we can't find a scope
            };
            let scope_range = scope.text_range();

            // Find the variable name - it's the IDENT that comes after the type
            // but BEFORE the '=' sign (not in the initializer expression)
            let mut found_type = false;
            for child in node.children_with_tokens() {
                match child.kind() {
                    // Type markers - after seeing one, next IDENT is the variable name
                    SyntaxKind::CLASS_TYPE
                    | SyntaxKind::PRIMITIVE_TYPE
                    | SyntaxKind::ARRAY_TYPE
                    | SyntaxKind::VAR_KW => {
                        found_type = true;
                    }
                    // Stop at '=' - anything after is the initializer
                    SyntaxKind::EQ => {
                        break;
                    }
                    SyntaxKind::IDENT
                        // Only capture IDENT if we've seen a type (this is the variable name)
                        if found_type => {
                            if let Some(token) = child.as_token() {
                                let name = token.text().to_string();
                                let range = token.text_range();
                                // Skip if starts with underscore (intentionally unused)
                                if !name.starts_with('_') {
                                    local_vars.push((name, range, scope_range));
                                }
                            }
                            break; // Only one variable name per declaration
                        }
                    _ => {}
                }
            }
        }
    }

    // Track which variables are used
    let mut used_vars: HashSet<usize> = HashSet::new();

    // Second pass: mark variables as used if they appear in their scope
    for node in syntax.descendants() {
        // Skip the declaration nodes themselves
        if node.kind() == SyntaxKind::LOCAL_VAR_DECL {
            continue;
        }

        // Check for identifier references
        for child in node.children_with_tokens() {
            if child.kind() == SyntaxKind::IDENT {
                if let Some(token) = child.as_token() {
                    let name = token.text();
                    let ident_pos = token.text_range().start();

                    // Find matching variable declarations where this identifier
                    // is within the variable's scope AND after the declaration
                    for (idx, (var_name, var_range, scope_range)) in local_vars.iter().enumerate() {
                        if var_name == name
                            && scope_range.contains(ident_pos)
                            && ident_pos > var_range.end()
                        {
                            used_vars.insert(idx);
                        }
                    }
                }
            }
        }
    }

    // Generate diagnostics for unused variables
    for (idx, (name, range, _scope_range)) in local_vars.iter().enumerate() {
        if !used_vars.contains(&idx) {
            let lsp_range = text_range_to_lsp_range(*range, source_text);
            diagnostics.push(Diagnostic {
                range: lsp_range,
                severity: Some(DiagnosticSeverity::WARNING),
                code: Some(NumberOrString::String("unused_variable".to_string())),
                code_description: None,
                source: Some("hyperion-lint".to_string()),
                message: format!("Variable '{name}' is declared but never used"),
                related_information: None,
                tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                data: None,
            });
        }
    }

    diagnostics
}

/// Check for unused imports
///
/// Detects imports that are declared but never used in the code. This helps identify
/// dead code and unnecessary dependencies.
///
/// The function tracks both regular and static imports:
/// - Regular imports: `import java.util.List;` → tracks usage of `List`
/// - Static imports: `import static Arrays.asList;` → tracks usage of `asList()`
///
/// An import is reported only when nothing in the file can refer to it: its simple name
/// appears in no code outside the import and package declarations, and in no Javadoc
/// reference. See [`collect_referenced_names`].
pub(crate) fn check_unused_imports(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    // (simple name, range of the declaration)
    let mut imports: Vec<(String, TextRange)> = Vec::new();
    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::IMPORT_DECL {
            // On-demand (`.*`) and module imports have no single name to look for.
            if let Some(simple_name) = extract_import_simple_name(&node.text().to_string()) {
                if simple_name != "*" {
                    imports.push((simple_name, node.text_range()));
                }
            }
        }
    }

    if imports.is_empty() {
        return Vec::new();
    }

    let imported_names: HashSet<&str> = imports.iter().map(|(name, _)| name.as_str()).collect();
    let referenced = collect_referenced_names(syntax, &imported_names);

    imports
        .iter()
        .filter(|(name, _)| !referenced.contains(name.as_str()))
        .map(|(name, range)| Diagnostic {
            range: text_range_to_lsp_range(*range, source_text),
            severity: Some(DiagnosticSeverity::WARNING),
            code: Some(NumberOrString::String("unused_import".to_string())),
            code_description: None,
            source: Some("hyperion-lint".to_string()),
            message: format!("Unused import '{name}'"),
            related_information: None,
            tags: Some(vec![DiagnosticTag::UNNECESSARY]),
            data: None,
        })
        .collect()
}

/// The names in `candidates` that the file mentions outside its import and package
/// declarations.
///
/// This looks at identifier tokens wherever they appear rather than at a list of syntactic
/// positions. Such a list is never complete: it used to miss class literals (`Type.class`),
/// method references (`Type::method`), pattern types and others, and each miss reported a
/// used import as unused. A local name that shadows an import keeps it from being reported,
/// which is the safe direction for a warning that offers to delete code.
///
/// Javadoc references count as uses: removing the import breaks the link.
fn collect_referenced_names<'a>(
    syntax: &SyntaxNode,
    candidates: &HashSet<&'a str>,
) -> HashSet<&'a str> {
    let mut referenced = HashSet::new();
    let mut declaration_depth = 0usize;

    for event in syntax.preorder_with_tokens() {
        match event {
            rowan::WalkEvent::Enter(rowan::NodeOrToken::Node(node)) => {
                if is_import_or_package_decl(node.kind()) {
                    declaration_depth += 1;
                }
            }
            rowan::WalkEvent::Leave(rowan::NodeOrToken::Node(node)) => {
                if is_import_or_package_decl(node.kind()) {
                    declaration_depth = declaration_depth.saturating_sub(1);
                }
            }
            rowan::WalkEvent::Enter(rowan::NodeOrToken::Token(token)) => {
                let kind = token.kind();
                if kind == SyntaxKind::DOC_COMMENT {
                    for name in javadoc_reference_names(token.text()) {
                        if let Some(candidate) = candidates.get(name) {
                            referenced.insert(*candidate);
                        }
                    }
                } else if declaration_depth == 0 && !kind.is_trivia() && !kind.is_literal() {
                    if let Some(candidate) = candidates.get(token.text()) {
                        referenced.insert(*candidate);
                    }
                }
            }
            rowan::WalkEvent::Leave(rowan::NodeOrToken::Token(_)) => {}
        }
    }

    referenced
}

const fn is_import_or_package_decl(kind: SyntaxKind) -> bool {
    matches!(kind, SyntaxKind::IMPORT_DECL | SyntaxKind::PACKAGE_DECL)
}

/// The names a Javadoc comment refers to through `{@link}`, `{@linkplain}`, `{@value}`,
/// `@see`, `@throws` and `@exception`, including the parameter types of a member reference
/// such as `{@link Registry#register(Handler, Options)}`.
fn javadoc_reference_names(comment: &str) -> impl Iterator<Item = &str> {
    const REFERENCE_TAGS: [&str; 6] = [
        "@linkplain",
        "@link",
        "@value",
        "@see",
        "@throws",
        "@exception",
    ];

    comment.match_indices('@').flat_map(move |(at, _)| {
        let rest = &comment[at..];
        let reference = REFERENCE_TAGS
            .iter()
            .find_map(|tag| {
                rest.strip_prefix(tag)
                    .filter(|after| !after.starts_with(char::is_alphanumeric))
                    .map(|after| (*tag, after))
            })
            .map_or("", |(tag, after)| {
                if comment[..at].ends_with('{') {
                    // An inline tag may wrap onto the next comment line.
                    after.split('}').next().unwrap_or(after)
                } else if matches!(tag, "@throws" | "@exception") {
                    // Only the first word names a type; the rest is prose.
                    after.split_whitespace().next().unwrap_or("")
                } else {
                    after.lines().next().unwrap_or("")
                }
            });
        reference
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .filter(|word| !word.is_empty())
    })
}

/// Extract the simple name from an import statement
/// e.g., "import java.util.List;" -> "List"
pub(crate) fn extract_import_simple_name(import_text: &str) -> Option<String> {
    let trimmed = import_text.trim();
    // Remove "import " prefix and ";" suffix
    let path = trimmed.strip_prefix("import ")?;

    // Handle optional "static " modifier
    let path = path.strip_prefix("static ").unwrap_or(path);

    // `import module java.base;` imports a module's packages, not a name. Like an on-demand
    // import, its use cannot be decided from this file alone.
    if path
        .strip_prefix("module")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    {
        return None;
    }

    let path = path.strip_suffix(';')?.trim();

    // Get the last segment
    let simple_name = path.split('.').next_back()?;
    Some(simple_name.to_string())
}

/// Check for methods that override parent methods but lack @Override annotation
pub(crate) fn check_missing_override(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Find all method declarations
    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::METHOD_DECL {
            // Check if method has @Override annotation
            let has_override = has_override_annotation(&node);

            if !has_override {
                // Check if method name suggests it's an override
                let method_name = extract_method_name(&node);

                // Common override methods from Object
                let common_overrides = ["equals", "hashCode", "toString", "clone", "finalize"];

                if common_overrides.contains(&method_name.as_str()) {
                    // Point at the method's name, not at the method: the
                    // range of the node starts at its Javadoc and ends at
                    // its closing brace.
                    let name_range = method_name_token(&node)
                        .map_or_else(|| node.text_range(), |token| token.text_range());
                    let lsp_range = text_range_to_lsp_range(name_range, source_text);

                    diagnostics.push(Diagnostic {
                        range: lsp_range,
                        severity: Some(DiagnosticSeverity::WARNING),
                        code: Some(NumberOrString::String("missing_override".to_string())),
                        code_description: None,
                        source: Some("hyperion-lint".to_string()),
                        message: format!(
                            "Method '{method_name}' overrides Object method but lacks @Override annotation"
                        ),
                        related_information: None,
                        tags: None,
                        data: None,
                    });
                }
            }
        }
    }

    diagnostics
}

/// Check if a method has @Override annotation
fn has_override_annotation(method_node: &SyntaxNode) -> bool {
    // Look at siblings before the method for annotations
    // Annotations are typically inside MODIFIER_LIST nodes
    let mut sibling = method_node.prev_sibling();
    while let Some(sib) = sibling {
        // Check for MODIFIER_LIST which may contain annotations
        if sib.kind() == SyntaxKind::MODIFIER_LIST {
            // Search for ANNOTATION nodes inside the MODIFIER_LIST
            for child in sib.descendants() {
                if child.kind() == SyntaxKind::ANNOTATION {
                    let text = child.text().to_string();
                    if text.contains("Override") {
                        return true;
                    }
                }
            }
        }

        // Also check for direct ANNOTATION siblings (less common, but possible)
        if sib.kind() == SyntaxKind::ANNOTATION {
            let text = sib.text().to_string();
            if text.contains("Override") {
                return true;
            }
        }

        // Stop if we hit another declaration
        if matches!(
            sib.kind(),
            SyntaxKind::METHOD_DECL | SyntaxKind::FIELD_DECL | SyntaxKind::CLASS_DECL
        ) {
            break;
        }
        sibling = sib.prev_sibling();
    }

    // Also check children (some parsers put annotations as children)
    for child in method_node.children() {
        if child.kind() == SyntaxKind::ANNOTATION {
            let text = child.text().to_string();
            if text.contains("Override") {
                return true;
            }
        }
    }

    false
}

/// Extract method name from method declaration
fn method_name_token(method_node: &SyntaxNode) -> Option<hyperion_parser::SyntaxToken> {
    method_node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind() == SyntaxKind::IDENT)
}

fn extract_method_name(method_node: &SyntaxNode) -> String {
    method_name_token(method_node).map_or_else(String::new, |token| token.text().to_string())
}

/// The `catch (…)` header of a catch clause, without its block.
fn catch_header_range(catch_clause: &SyntaxNode) -> TextRange {
    let header: Vec<_> = catch_clause
        .children_with_tokens()
        .take_while(|element| element.kind() != SyntaxKind::BLOCK_STMT)
        .filter(|element| !element.kind().is_trivia())
        .collect();
    match (header.first(), header.last()) {
        (Some(first), Some(last)) => {
            TextRange::new(first.text_range().start(), last.text_range().end())
        }
        _ => catch_clause.text_range(),
    }
}

/// Check for empty catch blocks
pub(crate) fn check_empty_catch_blocks(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::CATCH_CLAUSE {
            // Find the block statement in catch clause
            let mut has_statements = false;
            for child in node.descendants() {
                if child.kind() == SyntaxKind::BLOCK_STMT {
                    // Check if block has any statements
                    for block_child in child.children() {
                        if matches!(
                            block_child.kind(),
                            SyntaxKind::EXPR_STMT
                                | SyntaxKind::LOCAL_VAR_DECL
                                | SyntaxKind::RETURN_STMT
                                | SyntaxKind::THROW_STMT
                                | SyntaxKind::IF_STMT
                                | SyntaxKind::FOR_STMT
                                | SyntaxKind::WHILE_STMT
                                | SyntaxKind::TRY_STMT
                        ) {
                            has_statements = true;
                            break;
                        }
                    }
                    break;
                }
            }

            // IntelliJ's defaults: a catch block that contains a comment (the
            // author explained why it is empty) or whose parameter is named
            // `ignore`/`ignored` is intentional.
            let has_comment = node.descendants_with_tokens().any(|element| {
                matches!(
                    element.kind(),
                    SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT
                )
            });
            let parameter_ignored = node
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .filter(|token| token.kind().is_identifier())
                .last()
                .is_some_and(|token| matches!(token.text(), "ignore" | "ignored" | "_"));
            if !has_statements && !has_comment && !parameter_ignored {
                let range = catch_header_range(&node);
                let lsp_range = text_range_to_lsp_range(range, source_text);

                diagnostics.push(Diagnostic {
                    range: lsp_range,
                    severity: Some(DiagnosticSeverity::WARNING),
                    code: Some(NumberOrString::String("empty_catch_block".to_string())),
                    code_description: None,
                    source: Some("hyperion-lint".to_string()),
                    message: "Empty catch block - exceptions should be logged or rethrown"
                        .to_string(),
                    related_information: None,
                    tags: None,
                    data: None,
                });
            }
        }
    }

    diagnostics
}

/// Check for string comparison using == instead of .equals()
///
/// Only a comparison one of whose *operands* is a string literal (or a
/// `toString()` call) is reported: the type of any other operand is not known
/// from syntax, and a string literal appearing elsewhere in a larger
/// expression (`n == 1 && "a".equals(s)`) says nothing about the comparison.
pub(crate) fn check_string_comparison(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    for node in syntax.descendants() {
        if node.kind() != SyntaxKind::BINARY_EXPR {
            continue;
        }
        let Some(operator) = node
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .find(|token| !token.kind().is_trivia())
        else {
            continue;
        };
        if !matches!(operator.kind(), SyntaxKind::EQ_EQ | SyntaxKind::BANG_EQ) {
            continue;
        }
        // Same-precedence chains parse as continuation nodes `[op, right]`
        // whose left operand is the preceding sibling.
        let mut operands = node.children();
        let (left, right) = match (operands.next(), operands.next()) {
            (Some(left), Some(right)) => (Some(left), Some(right)),
            (Some(right), None) => (node.prev_sibling(), Some(right)),
            _ => (None, None),
        };
        let (Some(left), Some(right)) = (left, right) else {
            continue;
        };
        if is_null_literal(&left) || is_null_literal(&right) {
            continue;
        }
        if !is_string_operand(&left) && !is_string_operand(&right) {
            continue;
        }
        diagnostics.push(Diagnostic {
            range: text_range_to_lsp_range(node.text_range(), source_text),
            severity: Some(DiagnosticSeverity::WARNING),
            code: Some(NumberOrString::String("string_comparison".to_string())),
            code_description: None,
            source: Some("hyperion-lint".to_string()),
            message: "String comparison using == may not work as expected. Use .equals() instead."
                .to_string(),
            related_information: None,
            tags: None,
            data: None,
        });
    }

    diagnostics
}

fn is_null_literal(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::LITERAL_EXPR && node.text().to_string().trim() == "null"
}

/// A string literal, a parenthesized one, or an argument-less `toString()` call.
fn is_string_operand(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::LITERAL_EXPR => node
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .any(|token| {
                matches!(
                    token.kind(),
                    SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK_LITERAL
                )
            }),
        SyntaxKind::PAREN_EXPR => node
            .children()
            .next()
            .is_some_and(|inner| is_string_operand(&inner)),
        SyntaxKind::METHOD_CALL_EXPR => {
            let text = node.text().to_string();
            let compact: String = text.split_whitespace().collect();
            compact.ends_with(".toString()")
        }
        _ => false,
    }
}

/// Check for redundant modifiers (e.g., public on interface methods)
pub(crate) fn check_redundant_modifiers(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Find interface declarations
    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::INTERFACE_DECL {
            // Find method declarations directly owned by this interface (not inside
            // nested classes, enums, records, anonymous classes, or inner interfaces).
            for child in node.descendants() {
                if child.kind() == SyntaxKind::METHOD_DECL {
                    let direct_owner = child.ancestors().skip(1).find(|ancestor| {
                        ancestor.kind().is_type_declaration()
                            || ancestor.kind() == SyntaxKind::NEW_EXPR
                    });
                    if direct_owner.as_ref() != Some(&node) {
                        continue;
                    }
                    // Look for MODIFIER_LIST sibling which contains the modifiers
                    let mut sibling = child.prev_sibling();
                    while let Some(sib) = sibling {
                        if sib.kind() == SyntaxKind::MODIFIER_LIST {
                            let modifier_text = sib.text().to_string();

                            // Check for redundant 'public' modifier
                            if modifier_text.contains("public") {
                                // Find the PUBLIC_KW token within the MODIFIER_LIST
                                for descendant in sib.descendants_with_tokens() {
                                    if descendant.kind() == SyntaxKind::PUBLIC_KW {
                                        if let Some(token) = descendant.as_token() {
                                            let range = token.text_range();
                                            let lsp_range =
                                                text_range_to_lsp_range(range, source_text);

                                            diagnostics.push(Diagnostic {
                                                range: lsp_range,
                                                severity: Some(DiagnosticSeverity::HINT),
                                                code: Some(NumberOrString::String(
                                                    "redundant_modifier".to_string(),
                                                )),
                                                code_description: None,
                                                source: Some("hyperion-lint".to_string()),
                                                message: "Modifier 'public' is redundant for interface methods"
                                                    .to_string(),
                                                related_information: None,
                                                tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                                                data: None,
                                            });
                                        }
                                    }
                                }
                            }

                            // Check for redundant 'abstract' modifier (skip if method has 'default')
                            if modifier_text.contains("abstract")
                                && !modifier_text.contains("default")
                            {
                                // Find the ABSTRACT_KW token within the MODIFIER_LIST
                                for descendant in sib.descendants_with_tokens() {
                                    if descendant.kind() == SyntaxKind::ABSTRACT_KW {
                                        if let Some(token) = descendant.as_token() {
                                            let range = token.text_range();
                                            let lsp_range =
                                                text_range_to_lsp_range(range, source_text);

                                            diagnostics.push(Diagnostic {
                                                range: lsp_range,
                                                severity: Some(DiagnosticSeverity::HINT),
                                                code: Some(NumberOrString::String(
                                                    "redundant_modifier".to_string(),
                                                )),
                                                code_description: None,
                                                source: Some("hyperion-lint".to_string()),
                                                message: "Modifier 'abstract' is redundant for interface methods"
                                                    .to_string(),
                                                related_information: None,
                                                tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                                                data: None,
                                            });
                                        }
                                    }
                                }
                            }
                        }

                        // Stop if we hit another declaration
                        if matches!(
                            sib.kind(),
                            SyntaxKind::METHOD_DECL
                                | SyntaxKind::FIELD_DECL
                                | SyntaxKind::CLASS_DECL
                        ) {
                            break;
                        }
                        sibling = sib.prev_sibling();
                    }
                }
            }
        }
    }

    diagnostics
}

/// Check for unused method parameters
pub(crate) fn check_unused_parameters(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    for node in syntax.descendants() {
        if node.kind() == SyntaxKind::METHOD_DECL {
            // Skip abstract methods (they have no body)
            if is_abstract_method(&node) {
                continue;
            }

            // A parameter is only provably unused when nothing else can
            // constrain the signature: an overridable or framework-invoked
            // method must keep it (IntelliJ applies the same rule).
            if !method_signature_is_local(&node) {
                continue;
            }

            // Collect parameter names
            let mut params: HashMap<String, TextRange> = HashMap::new();
            for child in node.children() {
                if child.kind() == SyntaxKind::PARAM_LIST {
                    for param in child.children() {
                        if param.kind() == SyntaxKind::PARAM {
                            // Find the parameter name (IDENT after the type)
                            let mut found_type = false;
                            for param_child in param.children_with_tokens() {
                                match param_child.kind() {
                                    SyntaxKind::CLASS_TYPE
                                    | SyntaxKind::PRIMITIVE_TYPE
                                    | SyntaxKind::ARRAY_TYPE => {
                                        found_type = true;
                                    }
                                    SyntaxKind::IDENT if found_type => {
                                        if let Some(token) = param_child.as_token() {
                                            let name = token.text().to_string();
                                            // Skip if starts with underscore, or when the
                                            // parameter itself is annotated (`@Valid`,
                                            // `@RequestParam`, ... injected by a framework)
                                            if !name.starts_with('_')
                                                && !hyperion_parser::modifiers::declaration_modifiers(&param)
                                                    .has_any_annotation()
                                            {
                                                params.insert(name, token.text_range());
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }

            // Find the method body and check for parameter usage
            for child in node.children() {
                if child.kind() == SyntaxKind::BLOCK_STMT {
                    // Mark parameters as used if they appear in the body
                    let mut used_params: HashSet<String> = HashSet::new();
                    for descendant in child.descendants_with_tokens() {
                        if let Some(token) = descendant.as_token() {
                            if token.kind() == SyntaxKind::IDENT {
                                let name = token.text().to_string();
                                if params.contains_key(&name) {
                                    used_params.insert(name);
                                }
                            }
                        }
                    }

                    // Report unused parameters
                    for (param_name, range) in &params {
                        if !used_params.contains(param_name) {
                            let lsp_range = text_range_to_lsp_range(*range, source_text);

                            diagnostics.push(Diagnostic {
                                range: lsp_range,
                                severity: Some(DiagnosticSeverity::WARNING),
                                code: Some(NumberOrString::String("unused_parameter".to_string())),
                                code_description: None,
                                source: Some("hyperion-lint".to_string()),
                                message: format!("Parameter '{param_name}' is never used"),
                                related_information: None,
                                tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                                data: None,
                            });
                        }
                    }
                }
            }
        }
    }

    diagnostics
}

/// True when the method's signature is decided by this declaration alone.
///
/// That is the case for methods nothing can override or call reflectively:
/// `private`, `static` and `final` methods and methods of `final` classes,
/// enums and records. `main`, annotated methods (`@Override`, `@Bean`,
/// `@EventListener`, ...), `native` methods and methods of anonymous classes
/// (which almost always implement a supertype's method) are never local.
fn method_signature_is_local(method: &SyntaxNode) -> bool {
    use hyperion_parser::modifiers::declaration_modifiers;

    let modifiers = declaration_modifiers(method);
    if modifiers.has_any_annotation() || modifiers.has(SyntaxKind::NATIVE_KW) {
        return false;
    }
    if modifiers.is_static() && extract_method_name(method) == "main" {
        return false;
    }
    if modifiers.is_private() || modifiers.is_static() || modifiers.is_final() {
        // `static` methods of an anonymous class do not exist; the rest is local.
        return method
            .ancestors()
            .skip(1)
            .find(|ancestor| {
                matches!(
                    ancestor.kind(),
                    SyntaxKind::CLASS_DECL
                        | SyntaxKind::INTERFACE_DECL
                        | SyntaxKind::ENUM_DECL
                        | SyntaxKind::RECORD_DECL
                        | SyntaxKind::NEW_EXPR
                )
            })
            .is_none_or(|owner| owner.kind() != SyntaxKind::NEW_EXPR);
    }
    let Some(owner) = method.ancestors().skip(1).find(|ancestor| {
        matches!(
            ancestor.kind(),
            SyntaxKind::CLASS_DECL
                | SyntaxKind::INTERFACE_DECL
                | SyntaxKind::ENUM_DECL
                | SyntaxKind::RECORD_DECL
                | SyntaxKind::NEW_EXPR
        )
    }) else {
        return false;
    };
    match owner.kind() {
        SyntaxKind::ENUM_DECL | SyntaxKind::RECORD_DECL => true,
        SyntaxKind::CLASS_DECL => declaration_modifiers(&owner).is_final(),
        _ => false,
    }
}

/// Check if a method is abstract (no body)
fn is_abstract_method(method_node: &SyntaxNode) -> bool {
    // Abstract methods have no block statement
    for child in method_node.children() {
        if child.kind() == SyntaxKind::BLOCK_STMT {
            return false;
        }
    }
    true
}

/// Check for magic numbers (numeric literals that should be constants)
pub(crate) fn check_magic_numbers(syntax: &SyntaxNode, source_text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Common acceptable "magic numbers" that don't need warnings
    let acceptable = [
        "0", "1", "-1", "2", "10", "100", "1000", "0.0", "1.0", "0.5", "0L", "1L",
    ];

    for node in syntax.descendants() {
        // Only check numeric literals in method bodies, not field initializers
        if node.kind() == SyntaxKind::METHOD_DECL {
            for descendant in node.descendants() {
                if descendant.kind() == SyntaxKind::LITERAL_EXPR {
                    for child in descendant.children_with_tokens() {
                        if let Some(token) = child.as_token() {
                            let kind = token.kind();
                            if matches!(
                                kind,
                                SyntaxKind::INT_LITERAL
                                    | SyntaxKind::LONG_LITERAL
                                    | SyntaxKind::FLOAT_LITERAL
                                    | SyntaxKind::DOUBLE_LITERAL
                            ) {
                                let text = token.text();

                                // Skip acceptable values
                                if acceptable.contains(&text) {
                                    continue;
                                }

                                // Skip small integers (0-10)
                                if let Ok(val) = text.parse::<i64>() {
                                    if (-1..=10).contains(&val) {
                                        continue;
                                    }
                                }

                                let range = token.text_range();
                                let lsp_range = text_range_to_lsp_range(range, source_text);

                                diagnostics.push(Diagnostic {
                                    range: lsp_range,
                                    severity: Some(DiagnosticSeverity::HINT),
                                    code: Some(NumberOrString::String("magic_number".to_string())),
                                    code_description: None,
                                    source: Some("hyperion-lint".to_string()),
                                    message: format!("Magic number '{text}'. Consider extracting to a named constant."),
                                    related_information: None,
                                    tags: None,
                                    data: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use super::check_redundant_modifiers;
    use hyperion_parser::{Lexer, Parser, SyntaxNode};

    fn parse_java(src: &str) -> SyntaxNode {
        let tokens: Vec<_> = Lexer::new(src).collect();
        let (green, _) = Parser::parse(tokens);
        SyntaxNode::new_root(green)
    }

    #[test]
    fn nested_class_inside_interface_does_not_flag_public_methods() {
        let src = r#"
public interface Decorators {
    static DecorateSupplier ofSupplier() { return new DecorateSupplier(); }

    class DecorateSupplier {
        public void withCircuitBreaker() {}
        public String decorate() { return "ok"; }
    }

    enum Mode {
        FAST;
        public int weight() { return 1; }
    }
}
"#;
        let diags = check_redundant_modifiers(&parse_java(src), src);
        assert!(
            diags.is_empty(),
            "nested class/enum methods inside an interface must not trigger redundant interface modifier hints: {diags:#?}"
        );
    }

    #[test]
    fn anonymous_class_and_direct_interface_methods_handled_accurately() {
        let src = r#"
public interface Service {
    public void directMethod();

    default Object factory() {
        return new Object() {
            public String toString() { return "anon"; }
        };
    }

    interface Nested {
        public abstract void innerDirect();
    }
}
"#;
        let diags = check_redundant_modifiers(&parse_java(src), src);
        // Expected: 1 ('public' on directMethod) + 2 ('public' and 'abstract' on innerDirect) = 3.
        // Crucially NOT 'public' on anonymous toString(), and NOT double-reported for Nested!
        assert_eq!(
            diags.len(),
            3,
            "expected exactly 3 redundant modifier hints, got: {diags:#?}"
        );
    }
}
