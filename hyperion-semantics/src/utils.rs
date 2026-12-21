// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

/// Utility functions for semantic analysis
///
/// Re-exports utility functions from hyperion_parser for convenience
///
/// # Deprecated Functions
/// The functions re-exported here are deprecated in favor of inherent methods on `SyntaxKind`:
/// - `is_identifier_token(token)` → use `token.kind().is_identifier()`
/// - `is_identifier_kind(kind)` → use `kind.is_identifier()`
#[allow(deprecated)]
pub use hyperion_parser::utils::{is_identifier_kind, is_identifier_token};

use hyperion_parser::syntax::{AstNode, ImportDecl};
use hyperion_parser::{SyntaxKind, SyntaxNode};
use hyperion_workspace::ImportMap;
use rowan::{NodeOrToken, TextRange};

/// Result expressions of one switch, shared by expression and `var` inference.
///
/// A missing expression is retained as `None` so incomplete source cannot be
/// inferred from only its remaining, known branches. Arrow expressions and
/// yields may contain continuation siblings (for example `1 + 2 + 3L`); the
/// last child represents the complete value.
pub(crate) fn switch_result_expressions(switch: &SyntaxNode) -> Vec<Option<SyntaxNode>> {
    let mut results = Vec::new();
    for case in switch
        .children()
        .filter(|node| node.kind() == SyntaxKind::CASE_CLAUSE)
    {
        let mut body = case.children_with_tokens();
        if body.any(|element| element.kind() == SyntaxKind::ARROW) {
            let arrow_result = body.filter_map(NodeOrToken::into_node).last();
            match arrow_result {
                Some(node) if node.kind() == SyntaxKind::THROW_STMT => {}
                Some(node) if node.kind() == SyntaxKind::BLOCK_STMT => {
                    collect_switch_yields(&node, &mut results);
                }
                expression => results.push(expression),
            }
        } else {
            // A colon group can yield from several conditional paths, or fall
            // through without yielding. Every yield belongs to the same switch.
            collect_switch_yields(&case, &mut results);
        }
    }
    results
}

fn collect_switch_yields(root: &SyntaxNode, results: &mut Vec<Option<SyntaxNode>>) {
    let mut traversal = root.preorder();
    while let Some(event) = traversal.next() {
        let rowan::WalkEvent::Enter(node) = event else {
            continue;
        };
        let kind = node.kind();
        if kind == SyntaxKind::YIELD_STMT {
            results.push(node.children().last());
            traversal.skip_subtree();
        } else if kind == SyntaxKind::SWITCH_EXPR
            || kind == SyntaxKind::LAMBDA_EXPR
            || kind.is_type_declaration()
            || kind.is_member_declaration()
        {
            // Nested switches own their yields. Executable bodies in local or
            // anonymous classes and lambdas cannot yield across that boundary.
            // A nested switch *statement* is not a boundary: it may yield to us.
            traversal.skip_subtree();
        }
    }
}

/// Build an ImportMap from the syntax tree of a Java source file.
///
/// Extracts the package declaration, explicit imports, wildcard imports,
/// and static imports from the root syntax node.
pub fn build_imports_from_syntax(root: &SyntaxNode) -> ImportMap {
    let mut imports = ImportMap::new();

    for child in root.children() {
        match child.kind() {
            SyntaxKind::PACKAGE_DECL => {
                let mut parts = Vec::new();
                for elem in child.descendants_with_tokens() {
                    if let NodeOrToken::Token(t) = elem {
                        if t.kind().is_identifier() {
                            parts.push(t.text().to_string());
                        }
                    }
                }
                if !parts.is_empty() {
                    imports.current_package = Some(parts.join("."));
                }
            }
            SyntaxKind::IMPORT_DECL => {
                if let Some(import) = ImportDecl::cast(child.clone()).filter(ImportDecl::is_module)
                {
                    if let Some(module) = import.path() {
                        imports.add_module_import(&module.as_string());
                    }
                    continue;
                }

                let mut is_static = false;
                let mut is_wildcard = false;
                let mut path_parts = Vec::new();

                for elem in child.descendants_with_tokens() {
                    if let NodeOrToken::Token(t) = elem {
                        match t.kind() {
                            SyntaxKind::STATIC_KW => is_static = true,
                            SyntaxKind::STAR => is_wildcard = true,
                            kind if kind.is_identifier() => path_parts.push(t.text().to_string()),
                            _ => {}
                        }
                    }
                }

                if path_parts.is_empty() {
                    continue;
                }

                let full_path = path_parts.join(".");

                if is_static {
                    if is_wildcard {
                        imports.add_static_wildcard(full_path);
                    } else if let Some(simple_name) = path_parts.last() {
                        imports.add_static_import(simple_name.clone(), full_path);
                    }
                } else if is_wildcard {
                    imports.add_wildcard(full_path);
                } else if let Some(simple_name) = path_parts.last() {
                    imports.add_import(simple_name.clone(), full_path);
                }
            }
            _ => {}
        }
    }

    imports
}

/// Extract the simple name and its text range from a CLASS_TYPE node.
pub fn extract_class_type_simple_name(node: &SyntaxNode) -> Option<(String, TextRange)> {
    let mut last_ident: Option<(String, TextRange)> = None;
    for elem in node.descendants_with_tokens() {
        if let Some(token) = elem.as_token() {
            if token.kind() == SyntaxKind::LT {
                break;
            }
            if token.kind().is_type_identifier() {
                last_ident = Some((token.text().to_string(), token.text_range()));
            }
        }
    }
    last_ident
}

/// Extract the identifier name and its text range from a NAME_EXPR node.
pub fn extract_name_expr_ident(node: &SyntaxNode) -> Option<(String, TextRange)> {
    for elem in node.descendants_with_tokens() {
        if let Some(token) = elem.as_token() {
            if token.kind().is_identifier() {
                return Some((token.text().to_string(), token.text_range()));
            }
        }
    }
    None
}

/// Strip generic type parameters from a type name.
///
/// Examples:
/// - "List<String>" → "List"
/// - "java.util.Map<K, V>" → "java.util.Map"
pub fn strip_generics(type_name: &str) -> String {
    type_name
        .split('<')
        .next()
        .unwrap_or(type_name)
        .trim()
        .to_string()
}

/// Find a case-mismatch suggestion from imports.
pub fn find_case_mismatch_suggestion(simple_name: &str, imports: &ImportMap) -> Option<String> {
    let simple_lower = simple_name.to_ascii_lowercase();
    imports
        .explicit
        .keys()
        .find(|name| name.as_str() != simple_name && name.to_ascii_lowercase() == simple_lower)
        .cloned()
}

/// Identifier tokens of every declarator in a variable declaration.
///
/// `int i = 0, len = xs.length;` declares two variables; both the field and the
/// local-variable node carry them as direct IDENT tokens, the first after the
/// type and each further one after a top-level comma (commas inside
/// initializers are nested in expression nodes and never seen here). Reading
/// only the first name left `len` undeclared, which made every use of it an
/// "unresolved symbol" in real code.
pub fn declarator_identifiers(
    declaration: &SyntaxNode,
) -> Vec<rowan::SyntaxToken<hyperion_parser::JavaLanguage>> {
    let mut names = Vec::new();
    let mut seen_type = false;
    let mut expecting_name = false;
    for element in declaration.children_with_tokens() {
        match element {
            rowan::NodeOrToken::Node(child) => {
                if matches!(
                    child.kind(),
                    SyntaxKind::CLASS_TYPE
                        | SyntaxKind::PRIMITIVE_TYPE
                        | SyntaxKind::VAR_TYPE
                        | SyntaxKind::ARRAY_TYPE
                ) && !seen_type
                {
                    seen_type = true;
                    expecting_name = true;
                }
            }
            rowan::NodeOrToken::Token(token) => {
                if !seen_type {
                    continue;
                }
                if token.kind() == SyntaxKind::COMMA {
                    expecting_name = true;
                } else if expecting_name && token.kind().is_identifier() {
                    names.push(token);
                    expecting_name = false;
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::extract_class_type_simple_name;
    use hyperion_parser::syntax::SyntaxKind;
    use hyperion_parser::{Lexer, Parser, SyntaxNode};

    #[test]
    fn generic_class_types_record_each_identifier_at_its_own_range() {
        let source = "class Test { java.util.List<ConsumerGroupPartitionAssignor> value; }";
        let tokens = Lexer::new(source).collect();
        let (green, _errors) = Parser::parse(tokens);
        let root = SyntaxNode::new_root(green);

        let resolved_tokens: Vec<_> = root
            .descendants()
            .filter(|node| node.kind() == SyntaxKind::CLASS_TYPE)
            .filter_map(|node| extract_class_type_simple_name(&node))
            .map(|(name, range)| {
                (
                    name,
                    &source[usize::from(range.start())..usize::from(range.end())],
                )
            })
            .collect();

        assert!(resolved_tokens.contains(&("List".to_string(), "List")));
        assert!(resolved_tokens.contains(&(
            "ConsumerGroupPartitionAssignor".to_string(),
            "ConsumerGroupPartitionAssignor"
        )));
    }
}
