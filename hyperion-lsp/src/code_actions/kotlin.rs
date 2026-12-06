// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Kotlin Code Actions (`textDocument/codeAction`)
//!
//! Provides native Kotlin quick fixes and source actions backed by the shared
//! Java+Kotlin [`WorkspaceIndex`]:
//! - Auto-import unresolved types (including cross-language Java types)
//! - Add all unambiguous missing imports
//! - Organize imports (`source.organizeImports`: deduplicate, prune redundant
//!   same-package/default imports, merge unambiguous missing imports, and sort)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use hyperion_semantics::db::FileId;
use hyperion_workspace::WorkspaceIndex;
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Diagnostic, Position, Range,
    TextEdit, WorkspaceEdit,
};

use super::diagnostic_symbol::unresolved_symbol;
use super::imports::{import_candidates, unambiguous};
use crate::import_manager::ImportManager;

/// Kotlin's implicit default-imported packages (JVM target).
const KOTLIN_DEFAULT_PACKAGES: &[&str] = &[
    "kotlin",
    "kotlin.annotation",
    "kotlin.collections",
    "kotlin.comparisons",
    "kotlin.io",
    "kotlin.ranges",
    "kotlin.sequences",
    "kotlin.text",
    "kotlin.jvm",
    "java.lang",
];

/// Compute Kotlin code actions for `params` on `file_id`.
pub fn kotlin_code_actions(
    index: &Arc<WorkspaceIndex>,
    file_id: FileId,
    params: &CodeActionParams,
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let uri = &params.text_document.uri;
    let current_package = extract_kotlin_package(source_text).unwrap_or_default();
    let existing_imports = parse_kotlin_imports(source_text);
    let imported_targets: HashSet<&str> = existing_imports
        .iter()
        .map(|entry| entry.target.as_str())
        .collect();
    let imported_wildcards: HashSet<&str> = existing_imports
        .iter()
        .filter_map(|entry| entry.target.strip_suffix(".*"))
        .collect();

    let import_manager = ImportManager::new(Arc::clone(index));
    let mut actions = Vec::new();
    let mut offered_fqns = HashSet::new();
    let mut unambiguous_missing: BTreeSet<String> = BTreeSet::new();

    for diag in &params.context.diagnostics {
        let Some(symbol_name) = extract_unresolved_name(&diag.message) else {
            continue;
        };
        let candidates: Vec<_> = import_candidates(index, &symbol_name, &current_package)
            .into_iter()
            .filter(|candidate| {
                !is_already_in_scope(
                    &candidate.fqn,
                    &current_package,
                    &imported_targets,
                    &imported_wildcards,
                )
            })
            .collect();
        if candidates.is_empty() {
            continue;
        }

        let winner = unambiguous(&candidates).map(|c| c.fqn.clone());
        if let Some(ref fqn) = winner {
            unambiguous_missing.insert(fqn.clone());
        }

        if !diagnostic_overlaps_range(diag, params.range) {
            continue;
        }

        for candidate in &candidates {
            if !offered_fqns.insert(candidate.fqn.clone()) {
                continue;
            }
            let edit = import_manager.generate_kotlin_import_edit(&candidate.fqn, source_text);
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            let is_preferred = winner.as_deref() == Some(candidate.fqn.as_str());
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Import '{}'", candidate.fqn),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(is_preferred),
                disabled: None,
                data: None,
            }));
        }
    }

    // Offer a single batch quick fix when 2+ unambiguous imports are missing.
    if unambiguous_missing.len() >= 2 {
        if let Some(edit) = build_organized_imports_edit(
            source_text,
            &current_package,
            &existing_imports,
            &unambiguous_missing,
        ) {
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Add all missing imports ({})", unambiguous_missing.len()),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: None,
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(false),
                disabled: None,
                data: None,
            }));
        }
    }

    // Source action: Organize imports (always offered when edits would change the file).
    if let Some(edit) = build_organized_imports_edit(
        source_text,
        &current_package,
        &existing_imports,
        &unambiguous_missing,
    ) {
        let mut changes = HashMap::new();
        changes.insert(uri.clone(), vec![edit]);
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: "Organize imports".to_string(),
            kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
            diagnostics: None,
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                document_changes: None,
                change_annotations: None,
            }),
            command: None,
            is_preferred: None,
            disabled: None,
            data: None,
        }));
    }

    let _ = file_id;
    actions
}

fn extract_unresolved_name(message: &str) -> Option<String> {
    unresolved_symbol(message).or_else(|| {
        let lower = message.to_ascii_lowercase();
        let idx = lower.find("unresolved reference:")?;
        let rest = message[idx + "unresolved reference:".len()..].trim();
        let cleaned = rest.trim_start_matches(['\'', '"', '`']);
        let end = cleaned
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '(' | ')' | '<'))
            .unwrap_or(cleaned.len());
        let name = cleaned[..end].trim();
        (!name.is_empty()).then(|| name.to_owned())
    })
}

const fn diagnostic_overlaps_range(diag: &Diagnostic, range: Range) -> bool {
    let a = diag.range;
    let b = range;
    let same_cursor_line = b.start.line == b.end.line
        && b.start.character == b.end.character
        && b.start.line >= a.start.line
        && b.start.line <= a.end.line;
    if same_cursor_line {
        return true;
    }
    let a_before_b = a.end.line < b.start.line
        || (a.end.line == b.start.line && a.end.character < b.start.character);
    let b_before_a = b.end.line < a.start.line
        || (b.end.line == a.start.line && b.end.character < a.start.character);
    !a_before_b && !b_before_a
}

fn is_already_in_scope(
    fqn: &str,
    current_package: &str,
    imported_targets: &HashSet<&str>,
    imported_wildcards: &HashSet<&str>,
) -> bool {
    if imported_targets.contains(fqn) {
        return true;
    }
    let Some((pkg, _simple)) = fqn.rsplit_once('.') else {
        return true;
    };
    if !current_package.is_empty() && pkg == current_package {
        return true;
    }
    if imported_wildcards.contains(pkg) {
        return true;
    }
    is_kotlin_default_import(fqn)
}

fn is_kotlin_default_import(fqn: &str) -> bool {
    let Some((pkg, simple)) = fqn.rsplit_once('.') else {
        return false;
    };
    // Nested classes (containing `$` or deeper qualifier) are not implicitly imported.
    if simple.contains('$') {
        return false;
    }
    KOTLIN_DEFAULT_PACKAGES.contains(&pkg)
}

#[derive(Debug, Clone)]
struct KotlinImportEntry {
    line: usize,
    /// Normalized import statement without trailing semicolon (e.g. `java.util.List` or `java.util.Date as JDate`).
    normalized: String,
    /// Target path before ` as ` (e.g. `java.util.List`).
    target: String,
    has_alias: bool,
}

fn extract_kotlin_package(source: &str) -> Option<String> {
    let mut in_block_comment = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("@file:") {
            continue;
        }
        if trimmed.starts_with("/*") {
            in_block_comment = !trimmed.contains("*/");
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("package ") {
            let pkg = rest
                .split("//")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_end_matches(';')
                .trim();
            return (!pkg.is_empty()).then(|| pkg.to_owned());
        }
        break;
    }
    None
}

fn parse_kotlin_imports(source: &str) -> Vec<KotlinImportEntry> {
    let mut entries = Vec::new();
    let mut in_block_comment = false;
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("@file:")
            || trimmed.starts_with("package ")
        {
            continue;
        }
        if trimmed.starts_with("/*") {
            in_block_comment = !trimmed.contains("*/");
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("import ") {
            let clean = rest
                .split("//")
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_end_matches(';')
                .trim();
            if clean.is_empty() {
                continue;
            }
            let (target, has_alias) = match clean.split_once(" as ") {
                Some((t, alias)) => (t.trim().to_owned(), !alias.trim().is_empty()),
                None => (clean.to_owned(), false),
            };
            entries.push(KotlinImportEntry {
                line: idx,
                normalized: clean.to_owned(),
                target,
                has_alias,
            });
            continue;
        }
        // First top-level declaration ends the header.
        break;
    }
    entries
}

fn build_organized_imports_edit(
    source: &str,
    current_package: &str,
    existing: &[KotlinImportEntry],
    missing: &BTreeSet<String>,
) -> Option<TextEdit> {
    if existing.is_empty() && missing.is_empty() {
        return None;
    }

    let mut unique: BTreeSet<String> = BTreeSet::new();
    for entry in existing {
        // Drop redundant same-package or Kotlin default imports unless aliased or wildcarded.
        if !entry.has_alias && !entry.target.ends_with(".*") {
            let same_pkg = !current_package.is_empty()
                && entry
                    .target
                    .rsplit_once('.')
                    .is_some_and(|(pkg, _)| pkg == current_package);
            if same_pkg || is_kotlin_default_import(&entry.target) {
                continue;
            }
        }
        unique.insert(entry.normalized.clone());
    }
    for fqn in missing {
        if !is_kotlin_default_import(fqn) {
            unique.insert(fqn.clone());
        }
    }

    let mut rendered = String::new();
    for item in &unique {
        let _ = writeln!(rendered, "import {item}");
    }

    if let (Some(first), Some(last)) = (existing.first(), existing.last()) {
        let lines: Vec<&str> = source.lines().collect();
        let mut current_slice = String::new();
        for line in &lines[first.line..=last.line] {
            let _ = writeln!(current_slice, "{line}");
        }
        if current_slice == rendered {
            return None;
        }
        let end_line = (last.line + 1) as u32;
        return Some(TextEdit {
            range: Range::new(
                Position::new(first.line as u32, 0),
                Position::new(end_line, 0),
            ),
            new_text: rendered,
        });
    }

    // No existing imports yet, only missing ones to insert.
    if rendered.is_empty() {
        return None;
    }
    let lines: Vec<&str> = source.lines().collect();
    let package_line = lines
        .iter()
        .position(|line| line.trim_start().starts_with("package "));
    if let Some(pkg) = package_line {
        let next = lines.get(pkg + 1).map(|line| line.trim());
        return Some(match next {
            Some("") => {
                let after_blank = lines
                    .get(pkg + 2)
                    .is_some_and(|line| !line.trim().is_empty());
                TextEdit {
                    range: Range::new(
                        Position::new((pkg + 2) as u32, 0),
                        Position::new((pkg + 2) as u32, 0),
                    ),
                    new_text: if after_blank {
                        format!("{rendered}\n")
                    } else {
                        rendered
                    },
                }
            }
            Some(_) => TextEdit {
                range: Range::new(
                    Position::new((pkg + 1) as u32, 0),
                    Position::new((pkg + 1) as u32, 0),
                ),
                new_text: format!("\n{rendered}\n"),
            },
            None => TextEdit {
                range: Range::new(
                    Position::new((pkg + 1) as u32, 0),
                    Position::new((pkg + 1) as u32, 0),
                ),
                new_text: format!("\n{rendered}"),
            },
        });
    }

    Some(TextEdit {
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        new_text: format!("{rendered}\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{
        CodeActionContext, DiagnosticSeverity, PartialResultParams, TextDocumentIdentifier, Url,
        WorkDoneProgressParams,
    };

    fn make_index_with_types(types: &[&str]) -> (tempfile::TempDir, Arc<WorkspaceIndex>) {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));
        for fqn in types {
            let (pkg, name) = fqn.rsplit_once('.').expect("qualified type name");
            let rel_dir = pkg.replace('.', "/");
            let file_path = temp.path().join(rel_dir).join(format!("{name}.kt"));
            std::fs::create_dir_all(file_path.parent().unwrap()).expect("package dir");
            let src = format!("package {pkg}\nclass {name}\n");
            std::fs::write(&file_path, &src).expect("write source");
            index
                .index_file_with_source(&file_path, &src)
                .expect("index type");
        }
        (temp, index)
    }

    #[test]
    fn kotlin_auto_import_and_organize_imports_produce_clean_edits() {
        let (_temp, index) =
            make_index_with_types(&["com.acme.domain.Widget", "com.acme.net.Client"]);
        let uri = Url::parse("file:///repo/App.kt").unwrap();
        let source = "package com.acme.app\n\nimport java.util.UUID\nimport com.acme.app.Local\nimport java.util.UUID\n\nfun run(w: Widget, c: Client) {}\n";
        let diag_widget = Diagnostic {
            range: Range::new(Position::new(6, 11), Position::new(6, 17)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "unresolved reference: Widget".to_string(),
            ..Diagnostic::default()
        };
        let diag_client = Diagnostic {
            range: Range::new(Position::new(6, 22), Position::new(6, 28)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "unresolved reference: Client".to_string(),
            ..Diagnostic::default()
        };
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(6, 12), Position::new(6, 12)),
            context: CodeActionContext {
                diagnostics: vec![diag_widget, diag_client],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let code_actions: Vec<&CodeAction> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) => Some(ca),
                CodeActionOrCommand::Command(_) => None,
            })
            .collect();

        // 1. Single import quick fix for Widget (without semicolon!)
        let import_widget = code_actions
            .iter()
            .find(|a| a.title == "Import 'com.acme.domain.Widget'")
            .expect("expected Import Widget quick fix");
        assert_eq!(import_widget.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(import_widget.is_preferred, Some(true));
        let widget_edit = &import_widget
            .edit
            .as_ref()
            .unwrap()
            .changes
            .as_ref()
            .unwrap()[&uri][0];
        assert_eq!(widget_edit.new_text, "import com.acme.domain.Widget\n");

        // 2. Batch add all missing imports
        assert!(
            code_actions
                .iter()
                .any(|a| a.title == "Add all missing imports (2)"),
            "expected batch missing imports quick fix"
        );

        // 3. Organize imports deduplicates UUID, removes redundant same-package Local, adds both missing, and sorts!
        let organize = code_actions
            .iter()
            .find(|a| a.kind == Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS))
            .expect("expected Organize imports source action");
        let org_edit = &organize.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        assert_eq!(
            org_edit.new_text,
            "import com.acme.domain.Widget\nimport com.acme.net.Client\nimport java.util.UUID\n"
        );
    }
}
