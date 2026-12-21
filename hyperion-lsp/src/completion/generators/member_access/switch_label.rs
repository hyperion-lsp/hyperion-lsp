// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Enum constants in `case` labels.
//!
//! In a switch over an enum, a `case` label names a constant of the selector's
//! type by its simple name (JLS 14.11.1). Nothing in scope at the label says
//! so: the constants are members of another type. This generator reads the
//! selector's type and offers its constants, without the ones the switch
//! already handles.

use super::resolve_type_with_imports;
use crate::completion::generators::context::{CompletionGenerator, CompletionGeneratorContext};
use crate::completion::metadata::{rank_group, CompletionItemMetadata};
use crate::completion::utils;
use crate::position_utils::position_to_offset;
use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_semantics::db::{ParseDatabase, SemanticDatabase};
use hyperion_semantics::resolved_name::ResolvedName;
use hyperion_semantics::symbol::Type;
use hyperion_semantics::TypeInferenceEngine;
use rowan::TextSize;
use std::collections::HashSet;
use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, CompletionItemLabelDetails, CompletionItemTag,
    InsertTextFormat, SymbolKind,
};

/// Offers the selector type's enum constants when the cursor is in a `case` label.
pub struct SwitchLabelCompletionGenerator;

impl CompletionGenerator for SwitchLabelCompletionGenerator {
    fn generate(
        &self,
        context: &CompletionGeneratorContext<'_>,
    ) -> Result<Vec<CompletionItem>, String> {
        let offset = position_to_offset(context.source_text, context.position)? as u32;
        let tree = context.snapshot.parse_file(context.file_id);
        let root = tree.syntax();
        let Some(label) = case_label_at(&root, TextSize::from(offset)) else {
            return Ok(Vec::new());
        };
        let Some(selector) = selector_of(&label.switch) else {
            return Ok(Vec::new());
        };
        let Some(enum_fqn) = selector_type_fqn(context, &selector) else {
            return Ok(Vec::new());
        };

        if !is_enum(&context.workspace_index, &enum_fqn) {
            return Ok(Vec::new());
        }
        let mut constants: Vec<_> = context
            .workspace_index
            .get_class_members(&enum_fqn)
            .into_iter()
            .filter(|member| is_enum_constant(member, &enum_fqn))
            .collect();
        // Declaration order, the order a reader of the enum expects.
        constants.sort_by_key(|constant| constant.range.start);

        let handled = handled_constants(&label);
        Ok(constants
            .iter()
            .filter(|constant| !handled.contains(constant.simple_name.as_ref()))
            .enumerate()
            .map(|(order, constant)| {
                let name = constant.simple_name.to_string();
                let metadata = CompletionItemMetadata::new(&name)
                    .with_fqn(constant.fqn.to_string())
                    .with_group(rank_group::LOCAL);
                CompletionItem {
                    label: name.clone(),
                    label_details: Some(CompletionItemLabelDetails {
                        detail: None,
                        description: Some(
                            enum_fqn.rsplit('.').next().unwrap_or(&enum_fqn).to_string(),
                        ),
                    }),
                    kind: Some(CompletionItemKind::ENUM_MEMBER),
                    detail: Some(enum_fqn.clone()),
                    sort_text: Some(format!("{order:05}")),
                    insert_text: Some(name),
                    insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                    data: metadata.to_value(),
                    tags: constant
                        .is_deprecated
                        .then(|| vec![CompletionItemTag::DEPRECATED]),
                    ..Default::default()
                }
            })
            .collect())
    }
}

/// Whether `fqn` names an enum. One read from a class file is indexed as a
/// class whose superclass is `java.lang.Enum`.
fn is_enum(index: &hyperion_workspace::WorkspaceIndex, fqn: &str) -> bool {
    index
        .get_symbol_target(&hyperion_workspace::SymbolTarget::new(
            fqn,
            hyperion_workspace::DeclarationNamespace::Type,
        ))
        .is_some_and(|symbol| symbol.kind == SymbolKind::ENUM)
        || index.get_parent_class(fqn).as_deref() == Some("java.lang.Enum")
}

/// Whether `member` of the enum `enum_fqn` is one of its constants. An enum read
/// from a class file lists its constants as fields: public, static, final and of
/// the enum's own type.
fn is_enum_constant(member: &hyperion_workspace::Symbol, enum_fqn: &str) -> bool {
    member.kind == SymbolKind::ENUM_MEMBER
        || (member.kind == SymbolKind::FIELD
            && member.modifiers.is_public
            && member.modifiers.is_static
            && member.modifiers.is_final
            && member.return_type.as_deref() == Some(enum_fqn))
}

/// A `case` label the cursor is in.
struct CaseLabel {
    /// The `SWITCH_STMT` or `SWITCH_EXPR` the label belongs to.
    switch: SyntaxNode,
    /// The label's name under the cursor, if one has been started.
    typed: Option<SyntaxNode>,
}

/// The `case` label at `offset`: the cursor follows `case`, follows a comma of
/// the label list, or is in a simple name of that list. Anything after the
/// label's `:` or `->` is the case's body, not its label.
fn case_label_at(root: &SyntaxNode, offset: TextSize) -> Option<CaseLabel> {
    let mut token = root.token_at_offset(offset).left_biased()?;
    let typed = if token.kind() == SyntaxKind::IDENT {
        let name = token
            .parent()
            .filter(|node| node.kind() == SyntaxKind::NAME_EXPR)?;
        // `Color.RED` is member access on `Color`, not a bare constant name.
        if name.children_with_tokens().count() != 1 {
            return None;
        }
        token = token.prev_token()?;
        Some(name)
    } else {
        None
    };
    while token.kind().is_trivia() {
        token = token.prev_token()?;
    }
    if !matches!(token.kind(), SyntaxKind::CASE_KW | SyntaxKind::COMMA) {
        return None;
    }
    let clause = token
        .parent()
        .filter(|node| node.kind() == SyntaxKind::CASE_CLAUSE)?;
    if token.text_range().start() >= label_end(&clause) {
        return None;
    }
    let switch = clause.parent().filter(|node| {
        matches!(
            node.kind(),
            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR
        )
    })?;
    Some(CaseLabel { switch, typed })
}

/// Where a case clause's label list ends: at its `:` or `->`, or at the end of
/// the clause while neither has been typed.
fn label_end(clause: &SyntaxNode) -> TextSize {
    clause
        .children_with_tokens()
        .find(|element| matches!(element.kind(), SyntaxKind::COLON | SyntaxKind::ARROW))
        .map_or_else(
            || clause.text_range().end(),
            |element| element.text_range().start(),
        )
}

/// The selector expression of a switch: its only child node before the body.
fn selector_of(switch: &SyntaxNode) -> Option<SyntaxNode> {
    let body_start = switch
        .children_with_tokens()
        .find(|element| element.kind() == SyntaxKind::L_BRACE)?
        .text_range()
        .start();
    switch
        .children()
        .find(|node| node.kind() != SyntaxKind::CASE_CLAUSE)
        .filter(|node| node.text_range().end() <= body_start)
}

/// The constants the switch's other labels already name.
fn handled_constants(label: &CaseLabel) -> HashSet<String> {
    label
        .switch
        .children()
        .filter(|node| node.kind() == SyntaxKind::CASE_CLAUSE)
        .flat_map(|clause| {
            let end = label_end(&clause);
            clause
                .children()
                .filter(move |node| {
                    node.kind() == SyntaxKind::NAME_EXPR && node.text_range().start() < end
                })
                .collect::<Vec<_>>()
        })
        .filter(|name| label.typed.as_ref() != Some(name))
        .map(|name| name.text().to_string())
        .collect()
}

/// The fully qualified name of the selector's static type.
fn selector_type_fqn(
    context: &CompletionGeneratorContext<'_>,
    selector: &SyntaxNode,
) -> Option<String> {
    let selector_type = selector_type(context, selector)?;
    let resolved =
        resolve_type_with_imports(&selector_type, context.file_id, &context.workspace_index);
    utils::type_to_fqn(&resolved).ok()
}

fn selector_type(context: &CompletionGeneratorContext<'_>, selector: &SyntaxNode) -> Option<Type> {
    let known = |candidate: &Type| (!matches!(candidate, Type::Unknown)).then(|| candidate.clone());
    let file_semantics = context.snapshot.file_semantics(context.file_id);

    if selector.kind() == SyntaxKind::NAME_EXPR {
        let declared = match file_semantics.resolve_at(selector.text_range()) {
            Some(
                ResolvedName::LocalVariable { var_type, .. }
                | ResolvedName::Field {
                    field_type: var_type,
                    ..
                },
            ) => known(var_type),
            _ => None,
        };
        if declared.is_some() {
            return declared;
        }
    }
    if let Some(inferred) = file_semantics
        .expression_type_at(selector.text_range())
        .and_then(known)
    {
        return Some(inferred);
    }

    let engine = TypeInferenceEngine::new(context.workspace_index.clone(), context.file_id);
    let resolver = hyperion_semantics::resolver::SymbolResolver::with_cached_table(
        context.snapshot.file_symbol_table(context.file_id),
    );
    known(&engine.infer_expression(selector, &resolver, None))
}
