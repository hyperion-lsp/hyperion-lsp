// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Folding Ranges Provider
//!
//! Provides folding ranges for code regions that can be collapsed in the editor.
//! Supports folding for:
//! - Class declarations
//! - Method declarations
//! - Constructor declarations
//! - Blocks
//! - Import lists
//! - Comments

use hyperion_kotlin::syntax::{SyntaxKind as KotlinSyntaxKind, SyntaxNode as KotlinSyntaxNode};
use hyperion_parser::syntax::SyntaxKind;
use hyperion_semantics::db::{FileId, Language, ParseDatabase, SourceDatabase};
use tower_lsp::lsp_types::{FoldingRange, FoldingRangeKind};
use tracing::debug;

use crate::position_utils::LineIndex;
use crate::semantic_host::ReadTxn;

/// Provides folding range information
#[derive(Default)]
pub struct FoldingProvider;

impl FoldingProvider {
    /// Creates a new FoldingProvider
    pub const fn new() -> Self {
        Self
    }

    /// Get folding ranges for a file
    pub fn folding_ranges(
        &self,
        txn: &ReadTxn,
        file_id: FileId,
        source_text: &str,
    ) -> Result<Vec<FoldingRange>, String> {
        debug!("Computing folding ranges for file {:?}", file_id);

        if txn.file_text(file_id).as_str() != source_text {
            return Ok(Vec::new());
        }

        let language = txn.file_language(file_id);
        let parse_tree = txn.parse_file(file_id);
        let lines = LineIndex::new(source_text);

        let ranges = match language {
            Language::Java => {
                let root = parse_tree.syntax();
                java_folding_ranges(&root, source_text, &lines)
            }
            Language::Kotlin => {
                let root = KotlinSyntaxNode::new_root(parse_tree.green.clone());
                kotlin_folding_ranges(&root, source_text, &lines)
            }
            Language::Groovy | Language::Scala => Vec::new(),
        };

        debug!("Generated {} folding ranges", ranges.len());
        Ok(ranges)
    }
}

fn java_folding_ranges(
    root: &hyperion_parser::syntax::SyntaxNode,
    source_text: &str,
    lines: &LineIndex,
) -> Vec<FoldingRange> {
    let mut ranges = Vec::new();
    // Visit each syntax element once. Declaration/control-flow ancestors
    // must not invent a second region spanning their descendant blocks.
    for element in root.descendants_with_tokens() {
        let (range, kind) = match element {
            rowan::NodeOrToken::Node(node)
                if matches!(
                    node.kind(),
                    SyntaxKind::CLASS_DECL
                        | SyntaxKind::INTERFACE_DECL
                        | SyntaxKind::ENUM_DECL
                        | SyntaxKind::ANNOTATION_DECL
                        | SyntaxKind::RECORD_DECL
                        | SyntaxKind::BLOCK_STMT
                        | SyntaxKind::SWITCH_STMT
                        | SyntaxKind::SWITCH_EXPR
                ) =>
            {
                let mut braces = node.children_with_tokens().filter_map(|element| {
                    element.into_token().filter(|token| {
                        matches!(token.kind(), SyntaxKind::L_BRACE | SyntaxKind::R_BRACE)
                    })
                });
                let Some(open) = braces
                    .next()
                    .filter(|token| token.kind() == SyntaxKind::L_BRACE)
                else {
                    continue;
                };
                let Some(close) = braces
                    .last()
                    .filter(|token| token.kind() == SyntaxKind::R_BRACE)
                else {
                    continue;
                };
                (
                    rowan::TextRange::new(open.text_range().start(), close.text_range().end()),
                    FoldingRangeKind::Region,
                )
            }
            rowan::NodeOrToken::Token(token)
                if matches!(
                    token.kind(),
                    SyntaxKind::DOC_COMMENT | SyntaxKind::BLOCK_COMMENT
                ) =>
            {
                (token.text_range(), FoldingRangeKind::Comment)
            }
            _ => continue,
        };
        push_multiline_folding_range(&mut ranges, lines, source_text, range, kind);
    }
    ranges
}

fn kotlin_folding_ranges(
    root: &KotlinSyntaxNode,
    source_text: &str,
    lines: &LineIndex,
) -> Vec<FoldingRange> {
    let mut ranges = Vec::new();

    // Fold contiguous top-level Kotlin import runs as a single Imports region.
    let mut import_start: Option<rowan::TextSize> = None;
    let mut import_end: Option<rowan::TextSize> = None;
    for child in root.children() {
        if child.kind() == KotlinSyntaxKind::IMPORT_DECL {
            let tr = child.text_range();
            import_start.get_or_insert(tr.start());
            import_end = Some(tr.end());
        } else if let (Some(start), Some(end)) = (import_start.take(), import_end.take()) {
            push_multiline_folding_range(
                &mut ranges,
                lines,
                source_text,
                rowan::TextRange::new(start, end),
                FoldingRangeKind::Imports,
            );
        }
    }
    if let (Some(start), Some(end)) = (import_start, import_end) {
        push_multiline_folding_range(
            &mut ranges,
            lines,
            source_text,
            rowan::TextRange::new(start, end),
            FoldingRangeKind::Imports,
        );
    }

    for element in root.descendants_with_tokens() {
        let (range, kind) = match element {
            rowan::NodeOrToken::Node(node)
                if matches!(
                    node.kind(),
                    KotlinSyntaxKind::CLASS_BODY
                        | KotlinSyntaxKind::BLOCK
                        | KotlinSyntaxKind::WHEN_EXPR
                        | KotlinSyntaxKind::LAMBDA_EXPR
                ) =>
            {
                let mut braces = node.children_with_tokens().filter_map(|el| {
                    el.into_token().filter(|token| {
                        matches!(
                            token.kind(),
                            KotlinSyntaxKind::L_BRACE | KotlinSyntaxKind::R_BRACE
                        )
                    })
                });
                let Some(open) = braces
                    .next()
                    .filter(|token| token.kind() == KotlinSyntaxKind::L_BRACE)
                else {
                    continue;
                };
                let Some(close) = braces
                    .last()
                    .filter(|token| token.kind() == KotlinSyntaxKind::R_BRACE)
                else {
                    continue;
                };
                (
                    rowan::TextRange::new(open.text_range().start(), close.text_range().end()),
                    FoldingRangeKind::Region,
                )
            }
            rowan::NodeOrToken::Token(token) if token.kind() == KotlinSyntaxKind::BLOCK_COMMENT => {
                (token.text_range(), FoldingRangeKind::Comment)
            }
            rowan::NodeOrToken::Token(token)
                if token.kind() == KotlinSyntaxKind::RAW_STRING_LITERAL =>
            {
                (token.text_range(), FoldingRangeKind::Region)
            }
            _ => continue,
        };
        push_multiline_folding_range(&mut ranges, lines, source_text, range, kind);
    }

    ranges
}

fn push_multiline_folding_range(
    ranges: &mut Vec<FoldingRange>,
    lines: &LineIndex,
    source_text: &str,
    range: rowan::TextRange,
    kind: FoldingRangeKind,
) {
    let lsp_range = lines.text_range_to_lsp_range(source_text, range);
    if lsp_range.start.line < lsp_range.end.line {
        ranges.push(FoldingRange {
            start_line: lsp_range.start.line,
            start_character: Some(lsp_range.start.character),
            end_line: lsp_range.end.line,
            end_character: Some(lsp_range.end.character),
            kind: Some(kind),
            collapsed_text: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_host::SemanticHost;
    use std::sync::Arc;

    #[test]
    fn kotlin_folding_ranges_cover_imports_kdoc_classes_blocks_when_and_raw_strings() {
        let host = SemanticHost::for_tests();
        let file_id = FileId::new(1);
        let source = r#"package demo

import java.util.List
import java.util.Map

/**
 * Greeter documentation
 */
class Greeter {
    fun greet(name: String): String {
        val banner = """
            Hello
            World
        """.trimIndent()
        return when (name) {
            "" -> {
                banner
            }
            else -> name
        }
    }
}
"#;
        host.with_db(|db| {
            db.register_file(file_id, Arc::new(source.to_string()), Language::Kotlin);
        });

        let provider = FoldingProvider::new();
        let ranges = provider
            .folding_ranges(&host.read_now(), file_id, source)
            .expect("folding ranges");

        assert!(
            ranges
                .iter()
                .any(|r| r.kind == Some(FoldingRangeKind::Imports) && r.start_line == 2),
            "expected Kotlin import folding range: {ranges:?}"
        );
        assert!(
            ranges
                .iter()
                .any(|r| r.kind == Some(FoldingRangeKind::Comment) && r.start_line == 5),
            "expected KDoc comment folding range: {ranges:?}"
        );
        // Class body, function block, raw string, when expression, branch block
        let region_count = ranges
            .iter()
            .filter(|r| r.kind == Some(FoldingRangeKind::Region))
            .count();
        assert!(
            region_count >= 4,
            "expected class/fn/when/raw-string folding regions, got {ranges:?}"
        );
    }
}
