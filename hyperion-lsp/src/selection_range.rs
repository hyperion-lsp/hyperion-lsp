// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Selection Range Provider (`textDocument/selectionRange`)
//!
//! Computes smart syntax-aware expanding selection ranges at one or more cursor
//! positions. Uses the Rowan CST for Java and Kotlin, and balanced-delimiter /
//! word / line expansion for Groovy and Scala.

use hyperion_kotlin::syntax::{SyntaxKind as KotlinSyntaxKind, SyntaxNode as KotlinSyntaxNode};
use hyperion_parser::syntax::{SyntaxKind as JavaSyntaxKind, SyntaxNode as JavaSyntaxNode};
use hyperion_semantics::db::{FileId, Language, ParseDatabase, SourceDatabase};
use rowan::{TextRange, TextSize, TokenAtOffset};
use tower_lsp::lsp_types::{Position, Range, SelectionRange};

use crate::position_utils::LineIndex;
use crate::semantic_host::ReadTxn;

/// Provides LSP `textDocument/selectionRange` smart expand-selection hierarchies.
#[derive(Default)]
pub struct SelectionRangeProvider;

impl SelectionRangeProvider {
    /// Creates a new `SelectionRangeProvider`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Compute one nested [`SelectionRange`] per requested cursor position.
    ///
    /// Per LSP 3.17, the returned vector always matches `positions.len()` in order.
    pub fn selection_ranges(
        &self,
        snapshot: &ReadTxn,
        file_id: FileId,
        source_text: &str,
        positions: &[Position],
    ) -> Result<Vec<SelectionRange>, String> {
        let language = snapshot.file_language(file_id);
        let line_index = LineIndex::new(source_text);

        match language {
            Language::Java => {
                let parse_tree = snapshot.parse_file(file_id);
                let root = JavaSyntaxNode::new_root(parse_tree.green.clone());
                Ok(positions
                    .iter()
                    .map(|&pos| java_selection_range(&root, source_text, &line_index, pos))
                    .collect())
            }
            Language::Kotlin => {
                let parse_tree = snapshot.parse_file(file_id);
                let root = KotlinSyntaxNode::new_root(parse_tree.green.clone());
                Ok(positions
                    .iter()
                    .map(|&pos| kotlin_selection_range(&root, source_text, &line_index, pos))
                    .collect())
            }
            Language::Groovy | Language::Scala => Ok(positions
                .iter()
                .map(|&pos| fallback_selection_range(source_text, &line_index, pos))
                .collect()),
        }
    }
}

fn clamp_byte_offset(source_text: &str, line_index: &LineIndex, pos: Position) -> usize {
    let offset = line_index
        .position_to_offset(source_text, pos)
        .unwrap_or(source_text.len())
        .min(source_text.len());
    // Ensure we never slice mid-UTF-8 char boundary.
    let mut safe = offset;
    while safe > 0 && !source_text.is_char_boundary(safe) {
        safe -= 1;
    }
    safe
}

fn text_range_to_lsp(range: TextRange, source_text: &str, line_index: &LineIndex) -> Range {
    let start_offset = usize::from(range.start()).min(source_text.len());
    let end_offset = usize::from(range.end()).min(source_text.len());
    Range {
        start: line_index.offset_to_position(source_text, start_offset),
        end: line_index.offset_to_position(source_text, end_offset),
    }
}

fn build_chain(ranges: Vec<Range>, fallback_pos: Position) -> SelectionRange {
    let mut deduped: Vec<Range> = Vec::with_capacity(ranges.len());
    for r in ranges {
        if deduped.last() != Some(&r) {
            deduped.push(r);
        }
    }
    if deduped.is_empty() {
        return SelectionRange {
            range: Range::new(fallback_pos, fallback_pos),
            parent: None,
        };
    }

    // Build from outermost (last) to innermost (first).
    let mut iter = deduped.into_iter().rev();
    let outermost = iter.next().expect("non-empty deduped ranges");
    let mut current = SelectionRange {
        range: outermost,
        parent: None,
    };
    for inner in iter {
        current = SelectionRange {
            range: inner,
            parent: Some(Box::new(current)),
        };
    }
    current
}

const fn is_java_trivia(kind: JavaSyntaxKind) -> bool {
    matches!(
        kind,
        JavaSyntaxKind::WHITESPACE
            | JavaSyntaxKind::LINE_COMMENT
            | JavaSyntaxKind::BLOCK_COMMENT
            | JavaSyntaxKind::DOC_COMMENT
    )
}

fn java_selection_range(
    root: &JavaSyntaxNode,
    source_text: &str,
    line_index: &LineIndex,
    pos: Position,
) -> SelectionRange {
    let offset = clamp_byte_offset(source_text, line_index, pos);
    let text_size = TextSize::from(u32::try_from(offset).unwrap_or(u32::MAX));

    let token = match root.token_at_offset(text_size) {
        TokenAtOffset::None => None,
        TokenAtOffset::Single(t) => Some(t),
        TokenAtOffset::Between(left, right) => {
            if !is_java_trivia(right.kind()) {
                Some(right)
            } else if !is_java_trivia(left.kind()) {
                Some(left)
            } else {
                Some(right)
            }
        }
    };

    let mut ranges = Vec::new();
    if let Some(tok) = token {
        if !tok.text_range().is_empty() {
            ranges.push(text_range_to_lsp(tok.text_range(), source_text, line_index));
        }
        let mut node = tok.parent();
        while let Some(n) = node {
            if !n.text_range().is_empty() {
                ranges.push(text_range_to_lsp(n.text_range(), source_text, line_index));
            }
            node = n.parent();
        }
    } else if !root.text_range().is_empty() {
        ranges.push(text_range_to_lsp(
            root.text_range(),
            source_text,
            line_index,
        ));
    }

    build_chain(ranges, pos)
}

const fn is_kotlin_trivia(kind: KotlinSyntaxKind) -> bool {
    matches!(
        kind,
        KotlinSyntaxKind::WHITESPACE
            | KotlinSyntaxKind::LINE_COMMENT
            | KotlinSyntaxKind::BLOCK_COMMENT
    )
}

fn kotlin_selection_range(
    root: &KotlinSyntaxNode,
    source_text: &str,
    line_index: &LineIndex,
    pos: Position,
) -> SelectionRange {
    let offset = clamp_byte_offset(source_text, line_index, pos);
    let text_size = TextSize::from(u32::try_from(offset).unwrap_or(u32::MAX));

    let token = match root.token_at_offset(text_size) {
        TokenAtOffset::None => None,
        TokenAtOffset::Single(t) => Some(t),
        TokenAtOffset::Between(left, right) => {
            if !is_kotlin_trivia(right.kind()) {
                Some(right)
            } else if !is_kotlin_trivia(left.kind()) {
                Some(left)
            } else {
                Some(right)
            }
        }
    };

    let mut ranges = Vec::new();
    if let Some(tok) = token {
        if !tok.text_range().is_empty() {
            ranges.push(text_range_to_lsp(tok.text_range(), source_text, line_index));
        }
        let mut node = tok.parent();
        while let Some(n) = node {
            if !n.text_range().is_empty() {
                ranges.push(text_range_to_lsp(n.text_range(), source_text, line_index));
            }
            node = n.parent();
        }
    } else if !root.text_range().is_empty() {
        ranges.push(text_range_to_lsp(
            root.text_range(),
            source_text,
            line_index,
        ));
    }

    build_chain(ranges, pos)
}

/// Delimiter/word/line fallback for languages without a Rowan CST in Salsa (Groovy/Scala).
fn fallback_selection_range(
    source_text: &str,
    line_index: &LineIndex,
    pos: Position,
) -> SelectionRange {
    let offset = clamp_byte_offset(source_text, line_index, pos);
    let bytes = source_text.as_bytes();
    let mut byte_ranges: Vec<(usize, usize)> = Vec::new();

    // 1. Word/identifier around offset
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut start = offset;
    while start > 0 && is_word(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = offset;
    while end < bytes.len() && is_word(bytes[end]) {
        end += 1;
    }
    if start < end {
        byte_ranges.push((start, end));
    }

    // 2. Enclosing balanced delimiters `()`, `[]`, `{}` from innermost to outermost
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' | b'[' | b'{' => stack.push((b, idx)),
            b')' | b']' | b'}' => {
                let expected = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                if let Some((open, open_idx)) = stack.last().copied() {
                    if open == expected {
                        stack.pop();
                        if open_idx <= offset && offset <= idx + 1 {
                            pairs.push((open_idx, idx + 1));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Sort enclosing pairs smallest-first (innermost -> outermost)
    pairs.sort_by_key(|(s, e)| e.saturating_sub(*s));
    for (s, e) in pairs {
        if s + 1 < e - 1 && offset > s && offset < e {
            byte_ranges.push((s + 1, e - 1));
        }
        byte_ranges.push((s, e));
    }

    // 3. Full document range
    if !source_text.is_empty() {
        byte_ranges.push((0, source_text.len()));
    }

    // Keep strictly expanding chain
    let mut filtered: Vec<Range> = Vec::new();
    let mut prev: Option<(usize, usize)> = None;
    for (s, e) in byte_ranges {
        let strictly_larger = prev.is_none_or(|(ps, pe)| s <= ps && e >= pe && (s < ps || e > pe));
        if strictly_larger {
            prev = Some((s, e));
            filtered.push(Range {
                start: line_index.offset_to_position(source_text, s),
                end: line_index.offset_to_position(source_text, e),
            });
        }
    }

    build_chain(filtered, pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_host::SemanticHost;
    use hyperion_semantics::db::SourceDatabase;
    use hyperion_workspace::WorkspaceIndex;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn collect_chain(sr: &SelectionRange) -> Vec<Range> {
        let mut out = vec![sr.range];
        let mut cur = sr.parent.as_deref();
        while let Some(p) = cur {
            out.push(p.range);
            cur = p.parent.as_deref();
        }
        out
    }

    #[tokio::test]
    async fn java_selection_range_expands_from_identifier_to_file() {
        let source = "class Demo {\n    void run() {\n        int value = 42;\n    }\n}\n";
        let index = Arc::new(WorkspaceIndex::new(PathBuf::from(".")));
        let host = SemanticHost::new(index);
        let file_id = FileId::new(1);
        host.with_db(|db| {
            db.set_file_text(file_id, Arc::new(source.to_string()));
            db.set_file_language(file_id, Language::Java);
        });

        let txn = host.read_interactive().await.expect("read txn");
        let provider = SelectionRangeProvider::new();
        // Cursor on `value` (line 2, char 14)
        let pos = Position::new(2, 14);
        let result = provider
            .selection_ranges(&txn, file_id, source, &[pos])
            .expect("selection ranges");

        assert_eq!(result.len(), 1);
        let chain = collect_chain(&result[0]);
        assert!(
            chain.len() >= 4,
            "expected multi-level CST expansion, got {chain:?}"
        );
        // Innermost range is the identifier `value` (line 2, cols 12..17)
        assert_eq!(
            chain[0],
            Range::new(Position::new(2, 12), Position::new(2, 17))
        );
        // Every parent strictly encloses its child
        for pair in chain.windows(2) {
            let child = pair[0];
            let parent = pair[1];
            assert!(parent.start <= child.start);
            assert!(parent.end >= child.end);
            assert_ne!(child, parent);
        }
    }

    #[tokio::test]
    async fn kotlin_selection_range_expands_through_cst() {
        let source = "class App {\n    fun greet() {\n        val name = \"hi\"\n    }\n}\n";
        let index = Arc::new(WorkspaceIndex::new(PathBuf::from(".")));
        let host = SemanticHost::new(index);
        let file_id = FileId::new(2);
        host.with_db(|db| {
            db.set_file_text(file_id, Arc::new(source.to_string()));
            db.set_file_language(file_id, Language::Kotlin);
        });

        let txn = host.read_interactive().await.expect("read txn");
        let provider = SelectionRangeProvider::new();
        let pos = Position::new(2, 13);
        let result = provider
            .selection_ranges(&txn, file_id, source, &[pos])
            .expect("selection ranges");

        assert_eq!(result.len(), 1);
        let chain = collect_chain(&result[0]);
        assert!(chain.len() >= 3, "expected Kotlin CST chain, got {chain:?}");
        for pair in chain.windows(2) {
            assert!(pair[1].start <= pair[0].start);
            assert!(pair[1].end >= pair[0].end);
            assert_ne!(pair[0], pair[1]);
        }
    }
}
