// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! `the switch expression does not cover all possible input values`
//! (JLS 14.11.1.1, 15.28.1).
//!
//! A switch expression -- and a switch statement that uses patterns or
//! `case null` -- must be exhaustive. Exhaustiveness is decided for enums and
//! sealed hierarchies from the index, and for open types (`String`, `int`,
//! ...) by the absence of a `default`. Anything not provable (an unknown
//! selector type, record patterns with real sub-patterns, an incomplete
//! hierarchy) is left alone.

use std::collections::HashSet;

use hyperion_parser::{SyntaxKind, SyntaxNode};
use lsp_types::SymbolKind;

use super::facts::TypeFacts;
use crate::file_semantics::FileSemantics;
use crate::resolved_name::ResolvedName;
use crate::semantic_error::{SemanticError, SemanticErrorKind};
use crate::symbol::Type;

/// Check every switch in the file.
pub fn check_switch_exhaustiveness(
    root: &SyntaxNode,
    file_semantics: &FileSemantics,
    facts: &TypeFacts<'_>,
) -> Vec<SemanticError> {
    let mut errors = Vec::new();
    for node in root.descendants() {
        if matches!(
            node.kind(),
            SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_STMT
        ) {
            if let Some(error) = check_switch(&node, file_semantics, facts) {
                errors.push(error);
            }
        }
    }
    errors
}

/// What the case labels of one switch contribute.
#[derive(Default)]
struct Labels {
    has_default: bool,
    has_patterns: bool,
    has_null: bool,
    /// Unqualified/qualified enum constant names.
    constants: HashSet<String>,
    /// Types covered by unguarded type patterns (FQNs).
    covered_types: HashSet<String>,
    /// A pattern this analysis cannot interpret was seen.
    opaque: bool,
    /// A constant label of a non-enum kind (`case 1`, `case "a"`).
    has_literals: bool,
}

fn check_switch(
    node: &SyntaxNode,
    file_semantics: &FileSemantics,
    facts: &TypeFacts<'_>,
) -> Option<SemanticError> {
    let is_expression = node.kind() == SyntaxKind::SWITCH_EXPR;
    let selector = node.children().find(|child| {
        !matches!(
            child.kind(),
            SyntaxKind::CASE_CLAUSE | SyntaxKind::BLOCK_STMT
        )
    })?;
    let labels = collect_labels(node, file_semantics)?;
    if labels.has_default || labels.opaque {
        return None;
    }
    // A statement switch over legacy constants need not be exhaustive.
    if !is_expression && !labels.has_patterns && !labels.has_null {
        return None;
    }

    let selector_type = file_semantics.expression_type_at(selector.text_range())?;
    let exhaustive = match selector_type {
        Type::Class(class) => {
            let fqn = class.raw_qualified_name();
            // `Object` is what inference falls back to; a pattern switch over a
            // sealed type mis-typed as `Object` must not become an error.
            if fqn == "java.lang.Object" {
                return None;
            }
            let symbol = facts.type_symbol(&fqn)?;
            if facts.is_foreign_language_type(&fqn) {
                return None;
            }
            if labels.has_patterns {
                covers_type(facts, &fqn, &labels, 0)?
            } else {
                // Constant labels only: exhaustiveness is knowable for source
                // enums (constant list) and for the open constant types.
                if symbol.kind == SymbolKind::ENUM {
                    covers_enum(facts, &fqn, &labels)?
                } else if matches!(
                    fqn.as_str(),
                    "java.lang.String"
                        | "java.lang.Integer"
                        | "java.lang.Long"
                        | "java.lang.Short"
                        | "java.lang.Byte"
                        | "java.lang.Character"
                ) {
                    false
                } else {
                    return None;
                }
            }
        }
        // `switch (int)` over constants can never be exhaustive without `default`.
        Type::Primitive(primitive)
            if *primitive != crate::symbol::PrimitiveType::Boolean && !labels.has_patterns =>
        {
            false
        }
        _ => return None,
    };
    if exhaustive {
        return None;
    }
    let keyword = node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| token.kind() == SyntaxKind::SWITCH_KW)?;
    Some(SemanticError::new(
        keyword.text_range(),
        SemanticErrorKind::NonExhaustiveSwitch { is_expression },
    ))
}

fn collect_labels(node: &SyntaxNode, file_semantics: &FileSemantics) -> Option<Labels> {
    let mut labels = Labels::default();
    for clause in node
        .children()
        .filter(|child| child.kind() == SyntaxKind::CASE_CLAUSE)
    {
        // Only inspect label elements before `->` / `:` so expressions in the
        // arm body (e.g. `case RED -> GREEN;`) are never mistaken for labels.
        let mut label_nodes = Vec::new();
        let mut guarded = false;
        for element in clause.children_with_tokens() {
            match element {
                rowan::NodeOrToken::Token(token) => match token.kind() {
                    SyntaxKind::ARROW | SyntaxKind::COLON => break,
                    SyntaxKind::DEFAULT_KW => labels.has_default = true,
                    _ => {}
                },
                rowan::NodeOrToken::Node(child) => {
                    if child.kind() == SyntaxKind::WHEN_CLAUSE {
                        guarded = true;
                    } else {
                        label_nodes.push(child);
                    }
                }
            }
        }

        let mut children = label_nodes.into_iter().peekable();
        while let Some(child) = children.next() {
            match child.kind() {
                SyntaxKind::TYPE_PATTERN => {
                    labels.has_patterns = true;
                    // `case Add(Expr l, var r)` is a TYPE_PATTERN for `Add`
                    // followed by a RECORD_PATTERN of components.
                    let record_components =
                        children.next_if(|next| next.kind() == SyntaxKind::RECORD_PATTERN);
                    let fqn = pattern_type_fqn(&child, file_semantics);
                    if guarded {
                        continue;
                    }
                    match (fqn, record_components) {
                        (Some(fqn), None) => {
                            labels.covered_types.insert(fqn);
                        }
                        (Some(fqn), Some(components)) => {
                            if components.descendants().all(|descendant| {
                                descendant.kind() != SyntaxKind::TYPE_PATTERN
                                    || descendant
                                        .children()
                                        .any(|c| c.kind() == SyntaxKind::VAR_TYPE)
                            }) && components
                                .descendants()
                                .skip(1)
                                .all(|d| d.kind() != SyntaxKind::RECORD_PATTERN)
                            {
                                labels.covered_types.insert(fqn);
                            } else {
                                labels.opaque = true;
                            }
                        }
                        (None, _) => labels.opaque = true,
                    }
                }
                SyntaxKind::RECORD_PATTERN => {
                    labels.has_patterns = true;
                    labels.opaque = true;
                }
                SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS_EXPR => {
                    if !guarded {
                        if let Some(name) = last_identifier(&child) {
                            labels.constants.insert(name);
                        }
                    }
                }
                SyntaxKind::LITERAL_EXPR => {
                    if child.text() == "null" {
                        labels.has_null = true;
                    } else {
                        labels.has_literals = true;
                    }
                }
                _ => {}
            }
        }
    }
    Some(labels)
}

fn last_identifier(node: &SyntaxNode) -> Option<String> {
    node.children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .filter(|token| token.kind().is_identifier())
        .last()
        .map(|token| token.text().to_owned())
}

fn pattern_type_fqn(pattern: &SyntaxNode, file_semantics: &FileSemantics) -> Option<String> {
    let class_type = pattern
        .children()
        .find(|child| child.kind() == SyntaxKind::CLASS_TYPE)?;
    let (_, ident_range) = crate::utils::extract_class_type_simple_name(&class_type)?;
    match file_semantics.resolve_at(ident_range)? {
        ResolvedName::Type { fqn, .. } => Some(fqn.clone()),
        _ => None,
    }
}

/// `Some(true)` when every constant of the enum is named.
fn covers_enum(facts: &TypeFacts<'_>, enum_fqn: &str, labels: &Labels) -> Option<bool> {
    // Bytecode enums index their constants as plain static fields, so only
    // enums declared in source have a knowable constant list.
    let location = facts.index().find_symbol(enum_fqn)?;
    if !facts.index().is_workspace_file(location.file_id) {
        return None;
    }
    let constants: Vec<String> = facts
        .index()
        .get_class_members(enum_fqn)
        .iter()
        .filter(|member| member.kind == SymbolKind::ENUM_MEMBER)
        .map(|member| member.simple_name.to_string())
        .collect();
    if constants.is_empty() {
        return None;
    }
    Some(
        constants
            .iter()
            .all(|constant| labels.constants.contains(constant)),
    )
}

/// Is every value of `fqn` matched by one of the covered types (or all enum constants)?
///
/// `None` when the hierarchy cannot be judged.
fn covers_type(facts: &TypeFacts<'_>, fqn: &str, labels: &Labels, depth: usize) -> Option<bool> {
    if depth > 16 {
        return None;
    }
    for candidate in &labels.covered_types {
        if facts.is_subtype(fqn, candidate)? {
            return Some(true);
        }
    }
    let symbol = facts.type_symbol(fqn)?;
    if symbol.kind == SymbolKind::ENUM {
        return covers_enum(facts, fqn, labels);
    }
    if !symbol.modifiers.is_sealed {
        // Not sealed and not matched by a supertype pattern: values of this
        // type escape the switch.
        return Some(false);
    }
    let permitted = facts.index().get_sealed_subclasses(fqn);
    if permitted.is_empty() {
        return None;
    }
    // A sealed *class* that is not abstract can itself be instantiated.
    if symbol.kind == SymbolKind::CLASS && !symbol.modifiers.is_abstract {
        return Some(false);
    }
    for subtype in permitted {
        if !covers_type(facts, &subtype, labels, depth + 1)? {
            return Some(false);
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::compile_checks::facts::TypeFactsCache;
    use crate::db::{
        Database, FileId, ParseDatabase, SemanticDatabase, SourceDatabase, WorkspaceIndexHandle,
    };
    use hyperion_workspace::{Language, WorkspaceIndex};

    fn switch_errors(source: &str) -> Vec<SemanticError> {
        let file_id = FileId::new(0);
        let path = PathBuf::from("/tmp/hyperion-switch-tests/Test.java");
        let index = WorkspaceIndex::new(PathBuf::from("/tmp/hyperion-switch-tests"));
        index
            .index_file_with_source(&path, source)
            .expect("index test source");
        let workspace_index = Arc::new(index);

        let mut db = Database::default();
        db.set_file_text(file_id, Arc::new(source.to_owned()));
        db.set_file_language(file_id, Language::Java);
        db.set_workspace_index_handle(WorkspaceIndexHandle(Arc::clone(&workspace_index)));
        db.set_workspace_version(1);

        let parse = db.parse_file(file_id);
        let semantics = db.snapshot().file_semantics(file_id);
        let cache = TypeFactsCache::default();
        let facts = TypeFacts::new(&workspace_index, &cache);
        check_switch_exhaustiveness(&parse.syntax(), &semantics, &facts)
    }

    #[test]
    fn rhs_enum_constant_does_not_count_as_case_label() {
        let source = r#"
enum Color { RED, GREEN }
class Test {
    Color flip(Color c) {
        return switch (c) {
            case RED -> Color.GREEN;
        };
    }
}
"#;
        let errors = switch_errors(source);
        assert_eq!(
            errors.len(),
            1,
            "missing GREEN branch must be reported even when GREEN appears on RHS: {errors:?}"
        );
    }

    #[test]
    fn guarded_case_does_not_satisfy_exhaustiveness() {
        let guarded_pattern = r#"
enum Color { RED, GREEN }
class Test {
    int code(Color c, boolean flag) {
        return switch (c) {
            case RED -> 1;
            case Color other when flag -> 2;
        };
    }
}
"#;
        let errors = switch_errors(guarded_pattern);
        assert_eq!(
            errors.len(),
            1,
            "guarded pattern case must not count as unconditional coverage: {errors:?}"
        );
    }

    #[test]
    fn pattern_switch_over_enum_with_all_constants_is_exhaustive() {
        let source = r#"
enum Color { RED, GREEN }
class Test {
    int code(Color c) {
        return switch (c) {
            case RED -> 1;
            case GREEN -> 2;
            case null -> 0;
        };
    }
}
"#;
        let errors = switch_errors(source);
        assert!(
            errors.is_empty(),
            "exhaustive enum switch with null label should have no errors: {errors:?}"
        );
    }

    #[test]
    fn nested_record_pattern_marks_labels_opaque_instead_of_covered() {
        let source = r#"
record Pair(int a, int b) {}
record Box(Pair p) {}
class Test {
    int f(Box b) {
        return switch (b) {
            case Box(Pair(var a, var c)) -> a + c;
        };
    }
}
"#;
        let file_id = FileId::new(0);
        let path = PathBuf::from("/tmp/hyperion-switch-record-tests/Test.java");
        let index = WorkspaceIndex::new(PathBuf::from("/tmp/hyperion-switch-record-tests"));
        index
            .index_file_with_source(&path, source)
            .expect("index test source");
        let workspace_index = Arc::new(index);

        let mut db = Database::default();
        db.set_file_text(file_id, Arc::new(source.to_owned()));
        db.set_file_language(file_id, Language::Java);
        db.set_workspace_index_handle(WorkspaceIndexHandle(workspace_index));
        db.set_workspace_version(1);

        let parse = db.parse_file(file_id);
        let semantics = db.snapshot().file_semantics(file_id);
        let switch_node = parse
            .syntax()
            .descendants()
            .find(|n| n.kind() == SyntaxKind::SWITCH_EXPR)
            .expect("expected SWITCH_EXPR");
        let labels = collect_labels(&switch_node, &semantics).expect("expected labels");
        assert!(
            labels.opaque,
            "nested record pattern must be marked opaque rather than unconditional"
        );
        assert!(
            labels.covered_types.is_empty(),
            "nested record pattern must not mark outer record type covered: {:?}",
            labels.covered_types
        );
    }
}
