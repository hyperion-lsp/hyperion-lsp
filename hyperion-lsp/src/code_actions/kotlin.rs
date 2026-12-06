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
//! - Implement missing abstract/interface members (`source.generate.implement`),
//!   including cross-language Java interfaces and bodyless Kotlin classes
//! - Override inherited concrete methods (`source.generate.override`)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use hyperion_kotlin::{SyntaxKind as K, SyntaxNode};
use hyperion_semantics::db::FileId;
use hyperion_workspace::WorkspaceIndex;
use rowan::{NodeOrToken, TextSize};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Diagnostic, NumberOrString,
    Position, Range, TextEdit, Url, WorkspaceEdit,
};

use super::diagnostic_symbol::unresolved_symbol;
use super::imports::{import_candidates, unambiguous};
use super::kinds;
use super::kotlin_extract;
use super::kotlin_refactor;
use super::kotlin_rewrite;
use crate::import_manager::ImportManager;
use crate::inherited_members::{
    inherited_method_stubs, inherited_method_stubs_for_supertype, InheritedMethodStub,
};
use crate::kotlin_calls::is_name_token;
use crate::navigation_util::{offset_to_position, position_to_offset};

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

    // Diagnostic-driven Kotlin quick fixes (nullability, when-exhaustiveness, lints).
    actions.extend(kotlin_diagnostic_quick_fixes(
        index,
        uri,
        params.range,
        &params.context.diagnostics,
        source_text,
    ));

    // Create missing function quick fix for unresolved bare calls (`compute(a, 42)`).
    actions.extend(kotlin_create_function_quick_fixes(
        uri,
        params.range,
        &params.context.diagnostics,
        source_text,
    ));

    let unused_lines = crate::inspections::kotlin::unused_kotlin_import_lines(source_text);

    // Offer a single batch quick fix when 2+ unambiguous imports are missing.
    if unambiguous_missing.len() >= 2 {
        if let Some(edit) = build_organized_imports_edit(
            source_text,
            &current_package,
            &existing_imports,
            &unambiguous_missing,
            &unused_lines,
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
        &unused_lines,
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

    // Member generation: implement missing interface/abstract members & override inherited methods.
    actions.extend(kotlin_member_generation_actions(
        index,
        uri,
        params.range,
        source_text,
        &current_package,
        &existing_imports,
    ));

    // Semantic extract refactorings (when the user has a non-empty selection).
    if params.range.start != params.range.end {
        if let Some(extract_var) =
            kotlin_extract::extract_kotlin_variable(&params.range, uri, source_text)
        {
            actions.push(CodeActionOrCommand::CodeAction(extract_var));
        }
        if let Some(extract_fn) =
            kotlin_extract::extract_kotlin_function(&params.range, uri, source_text)
        {
            actions.push(CodeActionOrCommand::CodeAction(extract_fn));
        }
    }

    // Semantic inline & rewrite refactorings (Inline Variable, Inline Function, Convert body).
    actions.extend(kotlin_refactor::kotlin_refactor_actions(
        &params.range,
        uri,
        source_text,
    ));

    // Structural Kotlin rewrites (if↔when, if↔safe-call/Elvis, string templates, trailing lambdas).
    actions.extend(kotlin_rewrite::kotlin_rewrite_actions(
        &params.range,
        uri,
        source_text,
    ));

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

/// Organize imports for a Kotlin file on save (`textDocument/willSaveWaitUntil`).
///
/// Deduplicates, sorts, removes redundant same-package/default imports, and
/// prunes unused imports detected by `KT-UNUSED-IMPORT` (preserving star
/// imports, used `as` aliases, operator/delegation conventions, KDoc links,
/// and string-template interpolations).
pub(crate) fn organize_kotlin_imports_edits(source_text: &str) -> Option<Vec<TextEdit>> {
    let existing = parse_kotlin_imports(source_text);
    if existing.is_empty() {
        return None;
    }
    let current_package = extract_kotlin_package(source_text).unwrap_or_default();
    let unused_lines = crate::inspections::kotlin::unused_kotlin_import_lines(source_text);
    build_organized_imports_edit(
        source_text,
        &current_package,
        &existing,
        &BTreeSet::new(),
        &unused_lines,
    )
    .map(|edit| vec![edit])
}

fn build_organized_imports_edit(
    source: &str,
    current_package: &str,
    existing: &[KotlinImportEntry],
    missing: &BTreeSet<String>,
    unused_lines: &HashSet<usize>,
) -> Option<TextEdit> {
    if existing.is_empty() && missing.is_empty() {
        return None;
    }

    let mut unique: BTreeSet<String> = BTreeSet::new();
    for entry in existing {
        if unused_lines.contains(&entry.line) {
            continue;
        }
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
        let mut end_line = last.line + 1;
        if rendered.is_empty()
            && lines
                .get(end_line)
                .is_some_and(|line| line.trim().is_empty())
        {
            end_line += 1;
        }
        return Some(TextEdit {
            range: Range::new(
                Position::new(first.line as u32, 0),
                Position::new(end_line as u32, 0),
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

// ---------------------------------------------------------------------------
// Kotlin "Implement missing members" & "Override inherited methods"
// ---------------------------------------------------------------------------

fn kotlin_member_generation_actions(
    index: &Arc<WorkspaceIndex>,
    uri: &Url,
    range: Range,
    source_text: &str,
    current_package: &str,
    existing_imports: &[KotlinImportEntry],
) -> Vec<CodeActionOrCommand> {
    let Ok(offset) = position_to_offset(source_text, range.start) else {
        return Vec::new();
    };
    let root = parse_kotlin(source_text);
    let Some(decl) = enclosing_kotlin_class_or_object(&root, offset) else {
        return Vec::new();
    };
    let Some(class_name) = kotlin_type_name(&decl) else {
        return Vec::new();
    };

    let is_abstract = is_abstract_or_sealed_kotlin_type(&decl);
    let enclosing_chain = kotlin_enclosing_type_chain(&decl);
    let class_fqn = join_kotlin_fqn(current_package, &enclosing_chain, &class_name);
    let declared_methods = collect_declared_kotlin_methods(&decl);

    let pkg_opt = (!current_package.is_empty()).then_some(current_package);
    let mut stubs = inherited_method_stubs(index, &class_fqn, &declared_methods);
    let mut seen: HashSet<(String, Vec<String>)> = stubs
        .iter()
        .map(|s| (s.name.clone(), s.parameter_types.clone()))
        .collect();

    // Also resolve CST supertype clauses directly via imports so cross-package
    // Java/Kotlin interfaces and `object` declarations work even when the
    // structural extractor lacked import context.
    for super_ref in kotlin_supertype_refs(&decl) {
        let (raw_name, type_args) = split_supertype_ref(&super_ref);
        let Some(super_fqn) =
            resolve_kotlin_supertype_fqn(index, &raw_name, current_package, existing_imports)
        else {
            continue;
        };
        for stub in inherited_method_stubs_for_supertype(
            index,
            &super_fqn,
            &type_args,
            pkg_opt,
            &declared_methods,
        ) {
            if seen.insert((stub.name.clone(), stub.parameter_types.clone())) {
                stubs.push(stub);
            }
        }
    }

    if stubs.is_empty() {
        return Vec::new();
    }

    let missing_abstract: Vec<&InheritedMethodStub> =
        stubs.iter().filter(|s| s.requires_implementation).collect();
    let overridable: Vec<&InheritedMethodStub> = stubs
        .iter()
        .filter(|s| !s.requires_implementation)
        .collect();

    let mut actions = Vec::new();

    if !is_abstract && !missing_abstract.is_empty() {
        if let Some(edit) = build_kotlin_members_edit(source_text, &decl, &missing_abstract, false)
        {
            let count = missing_abstract.len();
            let title = if count == 1 {
                format!("Implement missing member '{}'", missing_abstract[0].name)
            } else {
                format!("Implement {count} missing members")
            };
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(kinds::source_generate_implement()),
                diagnostics: None,
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(true),
                disabled: None,
                data: None,
            }));
        }
    }

    if !overridable.is_empty() {
        if let Some(edit) = build_kotlin_members_edit(source_text, &decl, &overridable, true) {
            let count = overridable.len();
            let title = if count == 1 {
                format!("Override method '{}'", overridable[0].name)
            } else {
                format!("Override {count} inherited methods")
            };
            let mut changes = HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title,
                kind: Some(kinds::source_generate_override()),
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

    actions
}

fn parse_kotlin(source: &str) -> SyntaxNode {
    let tokens = hyperion_kotlin::Lexer::new(source).collect();
    let (green, _errors) = hyperion_kotlin::Parser::parse(tokens);
    SyntaxNode::new_root(green)
}

fn enclosing_kotlin_class_or_object(root: &SyntaxNode, offset: u32) -> Option<SyntaxNode> {
    let clamped = TextSize::from(offset).min(root.text_range().end());
    let at = root.token_at_offset(clamped);
    let token = at.clone().right_biased().or_else(|| at.left_biased())?;
    let mut current = token.parent();
    while let Some(node) = current {
        match node.kind() {
            K::CLASS_DECL | K::OBJECT_DECL => return Some(node),
            K::INTERFACE_DECL => return None,
            _ => current = node.parent(),
        }
    }
    None
}

fn kotlin_type_name(decl: &SyntaxNode) -> Option<String> {
    let mut seen_kw = false;
    for child in decl.children_with_tokens() {
        if let NodeOrToken::Token(tok) = child {
            if matches!(tok.kind(), K::CLASS_KW | K::OBJECT_KW | K::INTERFACE_KW) {
                seen_kw = true;
            } else if seen_kw && is_name_token(tok.kind()) {
                return Some(tok.text().trim_matches('`').to_owned());
            }
        }
    }
    None
}

fn kotlin_enclosing_type_chain(decl: &SyntaxNode) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = decl.parent();
    while let Some(node) = current {
        if matches!(
            node.kind(),
            K::CLASS_DECL | K::OBJECT_DECL | K::INTERFACE_DECL
        ) {
            if let Some(name) = kotlin_type_name(&node) {
                chain.push(name);
            }
        }
        current = node.parent();
    }
    chain.reverse();
    chain
}

fn join_kotlin_fqn(package: &str, enclosing: &[String], name: &str) -> String {
    let mut parts = Vec::with_capacity(enclosing.len() + 2);
    if !package.is_empty() {
        parts.push(package);
    }
    for enc in enclosing {
        parts.push(enc.as_str());
    }
    parts.push(name);
    parts.join(".")
}

fn is_abstract_or_sealed_kotlin_type(decl: &SyntaxNode) -> bool {
    let has_keyword = |node: &SyntaxNode| {
        node.descendants_with_tokens().any(|el| {
            matches!(
                el,
                NodeOrToken::Token(tok) if matches!(tok.kind(), K::ABSTRACT_KW | K::SEALED_KW)
            )
        })
    };
    if decl
        .children()
        .any(|c| c.kind() == K::MODIFIERS && has_keyword(&c))
    {
        return true;
    }
    let Some(parent) = decl.parent() else {
        return false;
    };
    let mut preceding_is_abstract = false;
    for sibling in parent.children() {
        if sibling.kind() == K::MODIFIERS {
            preceding_is_abstract = has_keyword(&sibling);
        } else if sibling == *decl {
            return preceding_is_abstract;
        } else {
            preceding_is_abstract = false;
        }
    }
    false
}

fn collect_declared_kotlin_methods(decl: &SyntaxNode) -> HashSet<String> {
    let mut declared = HashSet::new();
    let Some(body) = decl.children().find(|c| c.kind() == K::CLASS_BODY) else {
        return declared;
    };
    for child in body.children() {
        if child.kind() != K::FUNCTION_DECL {
            continue;
        }
        let mut name = None;
        for el in child.children_with_tokens() {
            match el {
                NodeOrToken::Node(n) if n.kind() == K::PARAMETER_LIST => break,
                NodeOrToken::Token(tok) if is_name_token(tok.kind()) => {
                    name = Some(tok.text().trim_matches('`').to_owned());
                }
                _ => {}
            }
        }
        if let Some(name) = name {
            declared.insert(name);
        }
    }
    declared
}

fn kotlin_supertype_refs(decl: &SyntaxNode) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen_colon = false;
    for child in decl.children_with_tokens() {
        match &child {
            NodeOrToken::Token(tok) if tok.kind() == K::COLON => seen_colon = true,
            NodeOrToken::Token(tok) if tok.kind() == K::L_BRACE => break,
            NodeOrToken::Node(node) if node.kind() == K::CLASS_BODY => break,
            NodeOrToken::Node(node) if seen_colon && node.kind() == K::TYPE_REF => {
                let text = node.text().to_string().trim().to_owned();
                if !text.is_empty() {
                    refs.push(text);
                }
            }
            _ => {}
        }
    }
    refs
}

/// Split `"Repo<User, String>()"` into `("Repo", vec!["User", "String"])`.
fn split_supertype_ref(raw: &str) -> (String, Vec<String>) {
    let trimmed = raw.trim();
    let before_paren = trimmed.split('(').next().unwrap_or(trimmed).trim();
    let Some(lt) = before_paren.find('<') else {
        return (before_paren.to_owned(), Vec::new());
    };
    let head = before_paren[..lt].trim().to_owned();
    let Some(gt) = before_paren.rfind('>') else {
        return (head, Vec::new());
    };
    if gt <= lt {
        return (head, Vec::new());
    }
    let inner = &before_paren[lt + 1..gt];
    let args = split_top_level_commas(inner)
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    (head, args)
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn resolve_kotlin_supertype_fqn(
    index: &WorkspaceIndex,
    raw_name: &str,
    current_package: &str,
    existing_imports: &[KotlinImportEntry],
) -> Option<String> {
    let clean = raw_name.trim().trim_end_matches('?');
    if clean.is_empty() {
        return None;
    }
    if clean.contains('.') && index.has_class(clean) {
        return Some(clean.to_owned());
    }
    let (head, tail) = match clean.split_once('.') {
        Some((h, t)) => (h, Some(t)),
        None => (clean, None),
    };
    let join_tail = |base: String| match tail {
        Some(t) => format!("{base}.{t}"),
        None => base,
    };

    // 1. Explicit imports (including `import foo.Bar as Alias`).
    for entry in existing_imports {
        if entry.target.ends_with(".*") {
            continue;
        }
        let imported_simple = if entry.has_alias {
            entry
                .normalized
                .split_once(" as ")
                .map(|(_, alias)| alias.trim())
        } else {
            entry.target.rsplit('.').next()
        };
        if imported_simple == Some(head) {
            let candidate = join_tail(entry.target.clone());
            if index.has_class(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 2. Same package.
    if !current_package.is_empty() {
        let candidate = join_tail(format!("{current_package}.{head}"));
        if index.has_class(&candidate) {
            return Some(candidate);
        }
    }

    // 3. Wildcard imports.
    for entry in existing_imports {
        if let Some(pkg) = entry.target.strip_suffix(".*") {
            let candidate = join_tail(format!("{pkg}.{head}"));
            if index.has_class(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 4. Unqualified / default-package fallback.
    if index.has_class(clean) {
        return Some(clean.to_owned());
    }
    for pkg in KOTLIN_DEFAULT_PACKAGES {
        let candidate = join_tail(format!("{pkg}.{head}"));
        if index.has_class(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Convert a Java or Kotlin type spelling into idiomatic Kotlin.
fn java_type_to_kotlin(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(elem) = trimmed.strip_suffix("[]") {
        return match elem.trim() {
            "int" | "Int" => "IntArray".to_owned(),
            "long" | "Long" => "LongArray".to_owned(),
            "boolean" | "Boolean" => "BooleanArray".to_owned(),
            "double" | "Double" => "DoubleArray".to_owned(),
            "float" | "Float" => "FloatArray".to_owned(),
            "short" | "Short" => "ShortArray".to_owned(),
            "byte" | "Byte" => "ByteArray".to_owned(),
            "char" | "Char" => "CharArray".to_owned(),
            other => format!("Array<{}>", java_type_to_kotlin(other)),
        };
    }

    if let Some(lt) = trimmed.find('<') {
        if let Some(gt) = trimmed.rfind('>') {
            if gt > lt {
                let outer = java_type_to_kotlin(&trimmed[..lt]);
                let suffix = &trimmed[gt + 1..];
                let mapped_args: Vec<String> = split_top_level_commas(&trimmed[lt + 1..gt])
                    .into_iter()
                    .map(|arg| {
                        let a = arg.trim();
                        if a == "?" {
                            "*".to_owned()
                        } else if let Some(bound) = a.strip_prefix("? extends ") {
                            format!("out {}", java_type_to_kotlin(bound))
                        } else if let Some(bound) = a.strip_prefix("? super ") {
                            format!("in {}", java_type_to_kotlin(bound))
                        } else {
                            java_type_to_kotlin(a)
                        }
                    })
                    .collect();
                return format!("{outer}<{}>{suffix}", mapped_args.join(", "));
            }
        }
    }

    match trimmed {
        "void" | "Void" | "java.lang.Void" | "Unit" | "kotlin.Unit" => "Unit".to_owned(),
        "int" | "Integer" | "java.lang.Integer" => "Int".to_owned(),
        "long" | "Long" | "java.lang.Long" => "Long".to_owned(),
        "boolean" | "Boolean" | "java.lang.Boolean" => "Boolean".to_owned(),
        "double" | "Double" | "java.lang.Double" => "Double".to_owned(),
        "float" | "Float" | "java.lang.Float" => "Float".to_owned(),
        "short" | "Short" | "java.lang.Short" => "Short".to_owned(),
        "byte" | "Byte" | "java.lang.Byte" => "Byte".to_owned(),
        "char" | "Character" | "java.lang.Character" => "Char".to_owned(),
        "Object" | "java.lang.Object" => "Any".to_owned(),
        "String" | "java.lang.String" => "String".to_owned(),
        other => other.to_owned(),
    }
}

fn render_kotlin_stub(
    stub: &InheritedMethodStub,
    member_indent: &str,
    delegate_to_super: bool,
) -> String {
    let mut params = Vec::with_capacity(stub.parameter_types.len());
    let mut args = Vec::with_capacity(stub.parameter_types.len());
    for (idx, raw_ty) in stub.parameter_types.iter().enumerate() {
        let name = format!("arg{idx}");
        if let Some(elem) = raw_ty.trim().strip_suffix("...") {
            let kt_elem = java_type_to_kotlin(elem);
            params.push(format!("vararg {name}: {kt_elem}"));
            args.push(format!("*{name}"));
        } else {
            let kt_ty = java_type_to_kotlin(raw_ty);
            params.push(format!("{name}: {kt_ty}"));
            args.push(name);
        }
    }

    let ret = java_type_to_kotlin(&stub.return_type);
    let ret_sig = if ret == "Unit" {
        String::new()
    } else {
        format!(": {ret}")
    };

    let body_indent = format!("{member_indent}    ");
    let body = if delegate_to_super {
        let call = format!("super.{}({})", stub.name, args.join(", "));
        if ret == "Unit" {
            format!("{body_indent}{call}")
        } else {
            format!("{body_indent}return {call}")
        }
    } else {
        format!("{body_indent}TODO(\"Not yet implemented\")")
    };

    format!(
        "{member_indent}override fun {}({}){ret_sig} {{\n{body}\n{member_indent}}}",
        stub.name,
        params.join(", ")
    )
}

fn build_kotlin_members_edit(
    source_text: &str,
    decl: &SyntaxNode,
    stubs: &[&InheritedMethodStub],
    delegate_to_super: bool,
) -> Option<TextEdit> {
    if stubs.is_empty() {
        return None;
    }

    let decl_start = usize::from(decl.text_range().start());
    let line_start = source_text[..decl_start]
        .rfind('\n')
        .map_or(0, |pos| pos + 1);
    let class_indent: String = source_text[line_start..decl_start]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let member_indent = format!("{class_indent}    ");

    let rendered_members = stubs
        .iter()
        .map(|stub| render_kotlin_stub(stub, &member_indent, delegate_to_super))
        .collect::<Vec<_>>()
        .join("\n\n");

    if let Some(body) = decl.children().find(|c| c.kind() == K::CLASS_BODY) {
        let r_brace = body
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .find(|tok| tok.kind() == K::R_BRACE)?;
        let insert_offset = usize::from(r_brace.text_range().start());
        let before_brace = &source_text[..insert_offset];
        let needs_leading_newline = !before_brace.ends_with('\n');
        let prefix = if needs_leading_newline { "\n" } else { "" };
        let new_text = format!("{prefix}{rendered_members}\n{class_indent}");
        let pos = offset_to_position(source_text, insert_offset);
        return Some(TextEdit {
            range: Range::new(pos, pos),
            new_text,
        });
    }

    // Bodyless Kotlin class/object (`class Impl : Greeter`): append `{ ... }`.
    let last_significant_end = decl
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|tok| !tok.kind().is_trivia())
        .last()
        .map(|tok| usize::from(tok.text_range().end()))?;
    let pos = offset_to_position(source_text, last_significant_end);
    let new_text = format!(" {{\n{rendered_members}\n{class_indent}}}");
    Some(TextEdit {
        range: Range::new(pos, pos),
        new_text,
    })
}

// ---------------------------------------------------------------------------
// Kotlin Diagnostic Quick Fixes (Nullability, When-Exhaustiveness, Lints)
// ---------------------------------------------------------------------------

fn kotlin_diagnostic_quick_fixes(
    _index: &Arc<WorkspaceIndex>,
    uri: &Url,
    range: Range,
    diagnostics: &[Diagnostic],
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let mut actions = Vec::new();
    let mut parsed_root: Option<SyntaxNode> = None;

    for diag in diagnostics {
        if !diagnostic_overlaps_range(diag, range) {
            continue;
        }
        let Some(code) = diagnostic_code_str(diag) else {
            continue;
        };

        match code {
            "nullable-type-mismatch" => {
                let root = parsed_root.get_or_insert_with(|| parse_kotlin(source_text));
                actions.extend(nullable_member_access_quick_fixes(
                    uri,
                    diag,
                    root,
                    source_text,
                ));
            }
            "non-exhaustive-when" => {
                let root = parsed_root.get_or_insert_with(|| parse_kotlin(source_text));
                actions.extend(non_exhaustive_when_quick_fixes(
                    uri,
                    diag,
                    root,
                    source_text,
                ));
            }
            "KT-UNNECESSARY-SAFE-CALL" => {
                if let Some(action) = unnecessary_safe_call_quick_fix(uri, diag, source_text) {
                    actions.push(action);
                }
            }
            "KT-UNNECESSARY-NOT-NULL-ASSERTION" => {
                if let Some(action) = unnecessary_not_null_quick_fix(uri, diag, source_text) {
                    actions.push(action);
                }
            }
            "KT-REDUNDANT-EXPLICIT-TYPE" => {
                if let Some(action) = redundant_explicit_type_quick_fix(uri, diag, source_text) {
                    actions.push(action);
                }
            }
            "KT-UNUSED-IMPORT" => {
                if let Some(action) = unused_import_quick_fix(uri, diag, source_text) {
                    actions.push(action);
                }
            }
            "KT-UNUSED-VARIABLE" => {
                let root = parsed_root.get_or_insert_with(|| parse_kotlin(source_text));
                actions.extend(unused_variable_quick_fixes(uri, diag, root, source_text));
            }
            "KT-UNREACHABLE-CODE" => {
                if let Some(action) = unreachable_code_quick_fix(uri, diag, source_text) {
                    actions.push(action);
                }
            }
            _ => {}
        }
    }

    actions
}

fn diagnostic_code_str(diag: &Diagnostic) -> Option<&str> {
    match diag.code.as_ref()? {
        NumberOrString::String(s) => Some(s.as_str()),
        NumberOrString::Number(_) => None,
    }
}

fn single_edit_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    title: impl Into<String>,
    edit: TextEdit,
    is_preferred: bool,
) -> CodeActionOrCommand {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.into(),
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
    })
}

fn nullable_member_access_quick_fixes(
    uri: &Url,
    diag: &Diagnostic,
    root: &SyntaxNode,
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let Ok(start) = position_to_offset(source_text, diag.range.start) else {
        return Vec::new();
    };
    let Ok(end) = position_to_offset(source_text, diag.range.end) else {
        return Vec::new();
    };
    let start_ts = TextSize::from(start);
    let end_ts = TextSize::from(end);

    // Find the `MEMBER_ACCESS_EXPR` covering `diag.range` and locate its direct `DOT` token.
    let dot_range = root
        .descendants()
        .filter(|n| n.kind() == K::MEMBER_ACCESS_EXPR)
        .filter(|n| n.text_range().start() <= start_ts && n.text_range().end() >= end_ts)
        .last()
        .and_then(|member_expr| {
            member_expr.children_with_tokens().find_map(|el| match el {
                NodeOrToken::Token(tok) if tok.kind() == K::DOT => Some(tok.text_range()),
                _ => None,
            })
        })
        .or_else(|| {
            // Fallback: find the `.` token within the diagnostic slice.
            let slice = source_text.get(start as usize..end as usize)?;
            let rel_dot = slice.rfind('.')?;
            let abs = start as usize + rel_dot;
            Some(rowan::TextRange::new(
                TextSize::from(abs as u32),
                TextSize::from((abs + 1) as u32),
            ))
        });

    let Some(dot_range) = dot_range else {
        return Vec::new();
    };
    let lsp_dot_range = Range::new(
        offset_to_position(source_text, usize::from(dot_range.start())),
        offset_to_position(source_text, usize::from(dot_range.end())),
    );

    vec![
        single_edit_quick_fix(
            uri,
            diag,
            "Replace '.' with '?.' (safe call)",
            TextEdit {
                range: lsp_dot_range,
                new_text: "?.".to_string(),
            },
            true,
        ),
        single_edit_quick_fix(
            uri,
            diag,
            "Add non-null assertion ('!!.')",
            TextEdit {
                range: lsp_dot_range,
                new_text: "!!.".to_string(),
            },
            false,
        ),
    ]
}

fn non_exhaustive_when_quick_fixes(
    uri: &Url,
    diag: &Diagnostic,
    root: &SyntaxNode,
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let Ok(start) = position_to_offset(source_text, diag.range.start) else {
        return Vec::new();
    };
    let Ok(end) = position_to_offset(source_text, diag.range.end) else {
        return Vec::new();
    };
    let start_ts = TextSize::from(start);
    let end_ts = TextSize::from(end);

    let when_node = root
        .descendants()
        .filter(|n| n.kind() == K::WHEN_EXPR)
        .find(|n| n.text_range().start() <= start_ts && n.text_range().end() >= end_ts)
        .or_else(|| {
            root.descendants()
                .filter(|n| n.kind() == K::WHEN_EXPR)
                .find(|n| n.text_range().start() <= start_ts && start_ts <= n.text_range().end())
        });
    let Some(when_node) = when_node else {
        return Vec::new();
    };

    let Some(r_brace) = when_node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|tok| tok.kind() == K::R_BRACE)
    else {
        return Vec::new();
    };

    let when_start = usize::from(when_node.text_range().start());
    let when_line_start = source_text[..when_start].rfind('\n').map_or(0, |p| p + 1);
    let when_indent: String = source_text[when_line_start..when_start]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();

    let branch_indent = when_node
        .children()
        .find(|c| c.kind() == K::WHEN_ENTRY)
        .map_or_else(
            || format!("{when_indent}    "),
            |entry| {
                let entry_start = usize::from(entry.text_range().start());
                let ls = source_text[..entry_start].rfind('\n').map_or(0, |p| p + 1);
                let ind: String = source_text[ls..entry_start]
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                if ind.is_empty() {
                    format!("{when_indent}    ")
                } else {
                    ind
                }
            },
        );

    let r_brace_offset = usize::from(r_brace.text_range().start());
    let r_brace_line_start = source_text[..r_brace_offset]
        .rfind('\n')
        .map_or(0, |p| p + 1);
    let r_brace_on_own_line = source_text[r_brace_line_start..r_brace_offset]
        .chars()
        .all(|c| c == ' ' || c == '\t');

    let build_insert_edit = |lines: &[String]| -> TextEdit {
        if r_brace_on_own_line {
            let pos = offset_to_position(source_text, r_brace_line_start);
            let mut new_text = String::new();
            for line in lines {
                let _ = writeln!(new_text, "{branch_indent}{line}");
            }
            TextEdit {
                range: Range::new(pos, pos),
                new_text,
            }
        } else {
            let pos = offset_to_position(source_text, r_brace_offset);
            let mut new_text = String::from("\n");
            for line in lines {
                let _ = writeln!(new_text, "{branch_indent}{line}");
            }
            new_text.push_str(&when_indent);
            TextEdit {
                range: Range::new(pos, pos),
                new_text,
            }
        }
    };

    let mut actions = Vec::new();
    let (sealed_type, missing_branches) = extract_missing_when_branches(diag);
    if !missing_branches.is_empty() {
        let current_pkg = extract_kotlin_package(source_text);
        let value_like_names = collect_value_like_when_targets(root);
        let branch_lines: Vec<String> = missing_branches
            .iter()
            .map(|branch| {
                format_missing_when_branch(
                    branch,
                    sealed_type.as_deref(),
                    current_pkg.as_deref(),
                    &value_like_names,
                )
            })
            .collect();
        let edit = build_insert_edit(&branch_lines);
        actions.push(single_edit_quick_fix(
            uri,
            diag,
            "Add remaining branches",
            edit,
            true,
        ));
    }

    let else_edit = build_insert_edit(&["else -> TODO()".to_string()]);
    actions.push(single_edit_quick_fix(
        uri,
        diag,
        "Add 'else' branch",
        else_edit,
        missing_branches.is_empty(),
    ));

    actions
}

fn extract_missing_when_branches(diag: &Diagnostic) -> (Option<String>, Vec<String>) {
    if let Some(data) = &diag.data {
        let sealed_type = data
            .get("sealed_type")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if let Some(arr) = data.get("missing_branches").and_then(|v| v.as_array()) {
            let branches: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .filter(|s| !s.is_empty())
                .collect();
            if !branches.is_empty() {
                return (sealed_type, branches);
            }
        }
    }
    (None, Vec::new())
}

/// Collects simple and qualified names of `object` declarations and `enum` entries in
/// the current file, which are matched by value (`Result.Loading -> ...`, `Color.RED -> ...`)
/// rather than `is` type checks in Kotlin `when` branches.
fn collect_value_like_when_targets(root: &SyntaxNode) -> HashSet<String> {
    let mut targets = HashSet::new();
    for node in root.descendants() {
        match node.kind() {
            K::OBJECT_DECL => {
                if let Some(name) = kotlin_type_name(&node) {
                    targets.insert(name.clone());
                    let chain = kotlin_enclosing_type_chain(&node);
                    if !chain.is_empty() {
                        targets.insert(format!("{}.{name}", chain.join(".")));
                    }
                }
            }
            K::ENUM_ENTRY => {
                let entry_name = node.children_with_tokens().find_map(|el| match el {
                    NodeOrToken::Token(tok) if is_name_token(tok.kind()) => {
                        Some(tok.text().trim_matches('`').to_owned())
                    }
                    _ => None,
                });
                if let Some(entry_name) = entry_name {
                    targets.insert(entry_name.clone());
                    let chain = kotlin_enclosing_type_chain(&node);
                    if !chain.is_empty() {
                        targets.insert(format!("{}.{entry_name}", chain.join(".")));
                    }
                }
            }
            _ => {}
        }
    }
    targets
}

fn format_missing_when_branch(
    raw_branch: &str,
    sealed_type: Option<&str>,
    current_package: Option<&str>,
    value_like_names: &HashSet<String>,
) -> String {
    let display = current_package
        .filter(|pkg| !pkg.is_empty())
        .and_then(|pkg| raw_branch.strip_prefix(&format!("{pkg}.")))
        .unwrap_or(raw_branch);
    let simple = display.rsplit('.').next().unwrap_or(display);

    // Enum entries & Kotlin objects use direct value matching (no `is` prefix).
    let is_value_like = value_like_names.contains(display)
        || value_like_names.contains(simple)
        || (simple.len() > 1
            && simple
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));

    // If `raw_branch` is an enum entry or nested object and doesn't already include the
    // enclosing type qualifier, keep `display` as-is (caller already qualifies `Enum.ENTRY`).
    let _ = sealed_type;
    if is_value_like {
        format!("{display} -> TODO()")
    } else {
        format!("is {display} -> TODO()")
    }
}

fn unnecessary_safe_call_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    source_text: &str,
) -> Option<CodeActionOrCommand> {
    let start = position_to_offset(source_text, diag.range.start).ok()? as usize;
    let end = position_to_offset(source_text, diag.range.end).ok()? as usize;
    if source_text.get(start..end) != Some("?.") {
        return None;
    }
    Some(single_edit_quick_fix(
        uri,
        diag,
        "Replace '?.' with '.'",
        TextEdit {
            range: diag.range,
            new_text: ".".to_string(),
        },
        true,
    ))
}

fn unnecessary_not_null_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    source_text: &str,
) -> Option<CodeActionOrCommand> {
    let start = position_to_offset(source_text, diag.range.start).ok()? as usize;
    let end = position_to_offset(source_text, diag.range.end).ok()? as usize;
    if source_text.get(start..end) != Some("!!") {
        return None;
    }
    Some(single_edit_quick_fix(
        uri,
        diag,
        "Remove unnecessary '!!'",
        TextEdit {
            range: diag.range,
            new_text: String::new(),
        },
        true,
    ))
}

fn redundant_explicit_type_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    source_text: &str,
) -> Option<CodeActionOrCommand> {
    let mut start = position_to_offset(source_text, diag.range.start).ok()? as usize;
    let end = position_to_offset(source_text, diag.range.end).ok()? as usize;
    let slice = source_text.get(start..end)?;
    if !slice.trim_start().starts_with(':') {
        return None;
    }
    // Also remove any horizontal space directly preceding `:` (e.g. `val x : Int = 5`).
    let bytes = source_text.as_bytes();
    while start > 0 && matches!(bytes[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    let delete_range = Range::new(
        offset_to_position(source_text, start),
        offset_to_position(source_text, end),
    );
    Some(single_edit_quick_fix(
        uri,
        diag,
        "Remove redundant explicit type",
        TextEdit {
            range: delete_range,
            new_text: String::new(),
        },
        true,
    ))
}

fn full_line_delete_range(source_text: &str, start: usize, end: usize) -> Range {
    let bytes = source_text.as_bytes();
    let line_start = source_text[..start].rfind('\n').map_or(0, |idx| idx + 1);
    let only_ws_before = bytes[line_start..start]
        .iter()
        .all(|b| matches!(b, b' ' | b'\t'));

    let mut line_end = end;
    while line_end < bytes.len() && matches!(bytes[line_end], b' ' | b'\t' | b';') {
        line_end += 1;
    }
    let at_eol = line_end >= bytes.len() || matches!(bytes[line_end], b'\n' | b'\r');

    if only_ws_before && at_eol {
        let mut delete_end = line_end;
        if delete_end < bytes.len() && bytes[delete_end] == b'\r' {
            delete_end += 1;
        }
        if delete_end < bytes.len() && bytes[delete_end] == b'\n' {
            delete_end += 1;
        }
        let delete_start = if delete_end == bytes.len() && line_start > 0 {
            if line_start >= 2 && bytes[line_start - 2] == b'\r' && bytes[line_start - 1] == b'\n' {
                line_start - 2
            } else {
                line_start - 1
            }
        } else {
            line_start
        };
        Range::new(
            offset_to_position(source_text, delete_start),
            offset_to_position(source_text, delete_end),
        )
    } else {
        Range::new(
            offset_to_position(source_text, start),
            offset_to_position(source_text, end),
        )
    }
}

fn unused_import_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    source_text: &str,
) -> Option<CodeActionOrCommand> {
    let start = position_to_offset(source_text, diag.range.start).ok()? as usize;
    let end = position_to_offset(source_text, diag.range.end).ok()? as usize;
    let slice = source_text.get(start..end)?;
    if !slice.trim_start().starts_with("import") {
        return None;
    }
    let delete_range = full_line_delete_range(source_text, start, end);
    Some(single_edit_quick_fix(
        uri,
        diag,
        "Remove unused import",
        TextEdit {
            range: delete_range,
            new_text: String::new(),
        },
        true,
    ))
}

fn unused_variable_quick_fixes(
    uri: &Url,
    diag: &Diagnostic,
    root: &SyntaxNode,
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let Ok(start) = position_to_offset(source_text, diag.range.start) else {
        return Vec::new();
    };
    let Ok(end) = position_to_offset(source_text, diag.range.end) else {
        return Vec::new();
    };
    let Some(var_name) = source_text.get(start as usize..end as usize) else {
        return Vec::new();
    };
    if var_name.is_empty() {
        return Vec::new();
    }

    let start_ts = TextSize::from(start);
    let end_ts = TextSize::from(end);
    let property = root
        .descendants()
        .filter(|n| n.kind() == K::PROPERTY_DECL)
        .filter(|n| n.text_range().start() <= start_ts && n.text_range().end() >= end_ts)
        .last();

    let mut actions = Vec::new();

    // Offer full removal only when the declaration is a pure initializer (no calls/lambdas/control flow)
    // and is a `val` (so removing it cannot leave orphaned assignments to a `var`).
    let can_safely_remove = property.as_ref().is_some_and(|prop| {
        let is_val = prop
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .any(|t| t.kind() == K::VAL_KW);
        is_val && property_initializer_is_pure(prop)
    });

    if can_safely_remove {
        if let Some(prop) = &property {
            let trimmed_start = prop
                .children_with_tokens()
                .find(|el| !el.kind().is_trivia())
                .map_or_else(
                    || usize::from(prop.text_range().start()),
                    |el| usize::from(el.text_range().start()),
                );
            let trimmed_end = prop
                .children_with_tokens()
                .filter(|el| !el.kind().is_trivia())
                .last()
                .map_or_else(
                    || usize::from(prop.text_range().end()),
                    |el| usize::from(el.text_range().end()),
                );
            let delete_range = full_line_delete_range(source_text, trimmed_start, trimmed_end);
            actions.push(single_edit_quick_fix(
                uri,
                diag,
                format!("Remove unused variable '{var_name}'"),
                TextEdit {
                    range: delete_range,
                    new_text: String::new(),
                },
                true,
            ));
        }
    }

    // Always offer prefixing with `_` (Kotlin's idiomatic unused-binding convention).
    let prefixed = if let Some(inner) = var_name.strip_prefix('`').and_then(|s| s.strip_suffix('`'))
    {
        format!("`_{inner}`")
    } else {
        format!("_{var_name}")
    };
    actions.push(single_edit_quick_fix(
        uri,
        diag,
        format!("Rename to '{prefixed}'"),
        TextEdit {
            range: diag.range,
            new_text: prefixed,
        },
        !can_safely_remove,
    ));

    actions
}

/// Conservatively checks whether a `PROPERTY_DECL`'s initializer cannot have side effects.
fn property_initializer_is_pure(prop: &SyntaxNode) -> bool {
    let mut after_eq = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == K::EQ => after_eq = true,
            NodeOrToken::Token(t) if t.kind() == K::BY_KW => return false,
            NodeOrToken::Node(n)
                if after_eq
                    && n.descendants().any(|d| {
                        matches!(
                            d.kind(),
                            K::CALL_EXPR
                                | K::LAMBDA_EXPR
                                | K::IF_EXPR
                                | K::WHEN_EXPR
                                | K::TRY_EXPR
                                | K::RETURN_EXPR
                                | K::THROW_EXPR
                                | K::OBJECT_DECL
                        )
                    }) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

fn unreachable_code_quick_fix(
    uri: &Url,
    diag: &Diagnostic,
    source_text: &str,
) -> Option<CodeActionOrCommand> {
    let start = position_to_offset(source_text, diag.range.start).ok()? as usize;
    let end = position_to_offset(source_text, diag.range.end).ok()? as usize;
    if start >= end || end > source_text.len() {
        return None;
    }
    let delete_range = full_line_delete_range(source_text, start, end);
    Some(single_edit_quick_fix(
        uri,
        diag,
        "Remove unreachable code",
        TextEdit {
            range: delete_range,
            new_text: String::new(),
        },
        true,
    ))
}

// ---------------------------------------------------------------------------
// Kotlin "Create function '<name>'" quick fix from unresolved call diagnostics
// ---------------------------------------------------------------------------

fn kotlin_create_function_quick_fixes(
    uri: &Url,
    range: Range,
    diagnostics: &[Diagnostic],
    source_text: &str,
) -> Vec<CodeActionOrCommand> {
    let mut actions = Vec::new();
    let mut offered_names = HashSet::new();
    let mut parsed_root: Option<SyntaxNode> = None;

    for diag in diagnostics {
        if !diagnostic_overlaps_range(diag, range) {
            continue;
        }
        let Some(name) = extract_unresolved_name(&diag.message) else {
            continue;
        };
        if !offered_names.insert(name.clone()) {
            continue;
        }
        let Ok(diag_offset) = position_to_offset(source_text, diag.range.start) else {
            continue;
        };
        let root = parsed_root.get_or_insert_with(|| parse_kotlin(source_text));
        let Some(call) = find_unresolved_bare_call(root, diag_offset, &name) else {
            continue;
        };

        let params_rendered = render_inferred_kotlin_params(&call);
        let Some(edit) = build_create_kotlin_function_edit(
            source_text,
            root,
            diag_offset,
            &name,
            &params_rendered,
        ) else {
            continue;
        };
        actions.push(single_edit_quick_fix(
            uri,
            diag,
            format!("Create function '{name}'"),
            edit,
            false,
        ));
    }

    actions
}

fn find_unresolved_bare_call(
    root: &SyntaxNode,
    diag_offset: u32,
    expected_name: &str,
) -> Option<crate::kotlin_calls::KotlinCall> {
    let offset = TextSize::from(diag_offset);
    let token = root.token_at_offset(offset).right_biased()?;
    let call_node = token
        .parent_ancestors()
        .find(|node| node.kind() == K::CALL_EXPR)?;
    let call = crate::kotlin_calls::analyze_call(&call_node)?;
    if call.receiver.is_some() || call.name != expected_name {
        return None;
    }
    Some(call)
}

fn render_inferred_kotlin_params(call: &crate::kotlin_calls::KotlinCall) -> String {
    let mut used_names = HashSet::new();
    let mut rendered =
        Vec::with_capacity(call.args.len() + usize::from(call.trailing_lambda.is_some()));

    for (idx, arg) in call.args.iter().enumerate() {
        let base_name = arg
            .name
            .clone()
            .or_else(|| match &arg.value {
                Some(NodeOrToken::Token(tok)) if is_name_token(tok.kind()) => {
                    Some(tok.text().to_owned())
                }
                _ => None,
            })
            .unwrap_or_else(|| format!("p{idx}"));
        let param_name = unique_param_name(&base_name, &mut used_names);
        let param_type = infer_kotlin_arg_type(arg.value.as_ref());
        rendered.push(format!("{param_name}: {param_type}"));
    }

    if call.trailing_lambda.is_some() {
        let param_name = unique_param_name("block", &mut used_names);
        rendered.push(format!("{param_name}: () -> Unit"));
    }

    rendered.join(", ")
}

fn unique_param_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("{base}{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn infer_kotlin_arg_type(value: Option<&crate::kotlin_calls::KtElement>) -> &'static str {
    let Some(value) = value else {
        return "Any";
    };
    match value {
        NodeOrToken::Token(tok) => token_kind_to_kotlin_type(tok.kind()),
        NodeOrToken::Node(node) => match node.kind() {
            K::LAMBDA_EXPR => "() -> Unit",
            K::LITERAL_EXPR => node
                .descendants_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|tok| !tok.kind().is_trivia())
                .map_or("Any", |tok| token_kind_to_kotlin_type(tok.kind())),
            _ => "Any",
        },
    }
}

const fn token_kind_to_kotlin_type(kind: K) -> &'static str {
    match kind {
        K::STRING_LITERAL | K::RAW_STRING_LITERAL => "String",
        K::INT_LITERAL => "Int",
        K::LONG_LITERAL => "Long",
        K::FLOAT_LITERAL => "Float",
        K::DOUBLE_LITERAL => "Double",
        K::CHAR_LITERAL => "Char",
        K::TRUE_KW | K::FALSE_KW => "Boolean",
        K::NULL_KW => "Any?",
        _ => "Any",
    }
}

fn build_create_kotlin_function_edit(
    source_text: &str,
    root: &SyntaxNode,
    diag_offset: u32,
    name: &str,
    params_rendered: &str,
) -> Option<TextEdit> {
    if let Some(decl) = enclosing_kotlin_class_or_object(root, diag_offset) {
        let decl_start = usize::from(decl.text_range().start());
        let line_start = source_text[..decl_start]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        let class_indent: String = source_text[line_start..decl_start]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let member_indent = format!("{class_indent}    ");
        let body_indent = format!("{member_indent}    ");
        let stub = format!(
            "{member_indent}private fun {name}({params_rendered}) {{\n{body_indent}TODO(\"Not yet implemented\")\n{member_indent}}}"
        );

        if let Some(body) = decl.children().find(|c| c.kind() == K::CLASS_BODY) {
            let r_brace = body
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|tok| tok.kind() == K::R_BRACE)?;
            let insert_offset = usize::from(r_brace.text_range().start());
            let before_brace = &source_text[..insert_offset];
            let prefix = if before_brace.ends_with("\n\n") {
                ""
            } else if before_brace.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            let pos = offset_to_position(source_text, insert_offset);
            return Some(TextEdit {
                range: Range::new(pos, pos),
                new_text: format!("{prefix}{stub}\n{class_indent}"),
            });
        }
    }

    let end_offset = source_text.len();
    let pos = offset_to_position(source_text, end_offset);
    let prefix = if source_text.ends_with("\n\n") {
        ""
    } else if source_text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Some(TextEdit {
        range: Range::new(pos, pos),
        new_text: format!(
            "{prefix}private fun {name}({params_rendered}) {{\n    TODO(\"Not yet implemented\")\n}}\n"
        ),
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
        let source = "package com.acme.app\n\nimport java.util.UUID\nimport com.acme.app.Local\nimport java.io.File\nimport java.util.UUID\n\nfun run(w: Widget, c: Client, id: UUID) {}\n";
        let diag_widget = Diagnostic {
            range: Range::new(Position::new(7, 11), Position::new(7, 17)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "unresolved reference: Widget".to_string(),
            ..Diagnostic::default()
        };
        let diag_client = Diagnostic {
            range: Range::new(Position::new(7, 22), Position::new(7, 28)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "unresolved reference: Client".to_string(),
            ..Diagnostic::default()
        };
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(7, 12), Position::new(7, 12)),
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

    fn apply_single_edit(source: &str, edit: &TextEdit) -> String {
        let start = position_to_offset(source, edit.range.start).unwrap() as usize;
        let end = position_to_offset(source, edit.range.end).unwrap() as usize;
        let mut out = source.to_owned();
        out.replace_range(start..end, &edit.new_text);
        out
    }

    #[test]
    fn kotlin_implement_missing_members_works_for_bodyless_class_and_kotlin_interface() {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));

        let iface_path = temp.path().join("com/acme/Greeter.kt");
        std::fs::create_dir_all(iface_path.parent().unwrap()).unwrap();
        let iface_src = "package com.acme\n\ninterface Greeter {\n    fun greet(name: String): String\n    fun ping()\n    fun defaultHello(): String = \"hi\"\n}\n";
        std::fs::write(&iface_path, iface_src).unwrap();
        index
            .index_file_with_source(&iface_path, iface_src)
            .unwrap();

        let impl_path = temp.path().join("com/acme/FriendlyGreeter.kt");
        let impl_src = "package com.acme\n\nclass FriendlyGreeter : Greeter\n";
        std::fs::write(&impl_path, impl_src).unwrap();
        index.index_file_with_source(&impl_path, impl_src).unwrap();
        let file_id = FileId::new(1);
        let uri = Url::from_file_path(&impl_path).unwrap();

        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(2, 10), Position::new(2, 10)),
            context: CodeActionContext {
                diagnostics: vec![],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = kotlin_code_actions(&index, file_id, &params, impl_src);
        let code_actions: Vec<&CodeAction> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) => Some(ca),
                CodeActionOrCommand::Command(_) => None,
            })
            .collect();

        let implement = code_actions
            .iter()
            .find(|a| a.kind == Some(kinds::source_generate_implement()))
            .expect("expected implement missing members action");
        assert_eq!(implement.title, "Implement 2 missing members");
        let edit = &implement.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        let updated = apply_single_edit(impl_src, edit);
        assert!(
            updated.contains("class FriendlyGreeter : Greeter {\n")
                && updated.contains("override fun greet(arg0: String): String {")
                && updated.contains("override fun ping() {")
                && updated.contains("TODO(\"Not yet implemented\")")
                && !updated.contains("defaultHello"),
            "unexpected generated Kotlin body:\n{updated}"
        );

        // Concrete default method is offered separately under override.
        let override_action = code_actions
            .iter()
            .find(|a| a.kind == Some(kinds::source_generate_override()))
            .expect("expected override inherited methods action");
        let ov_edit = &override_action
            .edit
            .as_ref()
            .unwrap()
            .changes
            .as_ref()
            .unwrap()[&uri][0];
        let ov_updated = apply_single_edit(impl_src, ov_edit);
        assert!(
            ov_updated.contains("override fun defaultHello(): String")
                && ov_updated.contains("return super.defaultHello()"),
            "unexpected override body:\n{ov_updated}"
        );
    }

    #[test]
    fn kotlin_implement_missing_members_cross_language_java_interface_and_abstract_gate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));

        let java_iface = temp.path().join("com/javaapi/Processor.java");
        std::fs::create_dir_all(java_iface.parent().unwrap()).unwrap();
        let java_src = "package com.javaapi;\n\npublic interface Processor {\n    int count(Object item, String... tags);\n    void reset();\n}\n";
        std::fs::write(&java_iface, java_src).unwrap();
        index.index_file_with_source(&java_iface, java_src).unwrap();

        let kt_impl = temp.path().join("com/ktapp/KtProcessor.kt");
        std::fs::create_dir_all(kt_impl.parent().unwrap()).unwrap();
        let kt_src = "package com.ktapp\n\nimport com.javaapi.Processor\n\nclass KtProcessor : Processor {\n    override fun reset() {}\n}\n";
        std::fs::write(&kt_impl, kt_src).unwrap();
        index.index_file_with_source(&kt_impl, kt_src).unwrap();
        let file_id = FileId::new(2);
        let uri = Url::from_file_path(&kt_impl).unwrap();

        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(4, 10), Position::new(4, 10)),
            context: CodeActionContext {
                diagnostics: vec![],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = kotlin_code_actions(&index, file_id, &params, kt_src);
        let implement = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca)
                    if ca.kind == Some(kinds::source_generate_implement()) =>
                {
                    Some(ca)
                }
                _ => None,
            })
            .expect("expected cross-language implement action");
        assert_eq!(implement.title, "Implement missing member 'count'");
        let edit = &implement.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        let updated = apply_single_edit(kt_src, edit);
        assert!(
            updated.contains("override fun count(arg0: Any, vararg arg1: String): Int {")
                && !updated.contains("override fun reset() {\n"),
            "should map Java types to Kotlin and skip already-declared reset(), got:\n{updated}"
        );

        // Abstract class must NOT offer "Implement missing members".
        let abstract_src =
            "package com.ktapp\n\nimport com.javaapi.Processor\n\nabstract class BaseProcessor : Processor\n";
        let abstract_actions = kotlin_code_actions(&index, file_id, &params, abstract_src);
        assert!(
            !abstract_actions.iter().any(|a| matches!(
                a,
                CodeActionOrCommand::CodeAction(ca)
                    if ca.kind == Some(kinds::source_generate_implement())
            )),
            "abstract Kotlin class should not be offered Implement missing members"
        );
    }

    #[test]
    fn kotlin_nullable_member_access_offers_safe_call_and_not_null_quick_fixes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));
        let uri = Url::parse("file:///repo/NullDemo.kt").unwrap();
        let source = "fun greet(name: String?): Int {\n    return name.length\n}\n";
        let access_start = source.find("name.length").unwrap();
        let access_end = access_start + "name.length".len();
        let diag = Diagnostic {
            range: Range::new(
                offset_to_position(source, access_start),
                offset_to_position(source, access_end),
            ),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("nullable-type-mismatch".to_string())),
            message: "Only safe (?.) or non-null asserted (!!.) calls are allowed on a nullable receiver of type String?".to_string(),
            ..Diagnostic::default()
        };
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: diag.range,
            context: CodeActionContext {
                diagnostics: vec![diag],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let safe_call = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title.contains("safe call") => Some(ca),
                _ => None,
            })
            .expect("safe call quick fix");
        assert_eq!(safe_call.is_preferred, Some(true));
        let safe_edit = &safe_call.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        assert!(apply_single_edit(source, safe_edit).contains("return name?.length"));

        let not_null = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title.contains("non-null assertion") => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("not-null assertion quick fix");
        let nn_edit = &not_null.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        assert!(apply_single_edit(source, nn_edit).contains("return name!!.length"));
    }

    #[test]
    fn kotlin_non_exhaustive_when_offers_remaining_branches_and_else_quick_fixes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));
        let uri = Url::parse("file:///repo/WhenDemo.kt").unwrap();
        let source = r#"sealed class Result {
    class Ok(val value: Int) : Result()
    class Err(val msg: String) : Result()
    object Loading : Result()
}

fun render(r: Result): String = when (r) {
    is Result.Ok -> r.value.toString()
}
"#;
        let when_start = source.find("when (r)").unwrap();
        let when_end = source.rfind('}').unwrap() + 1;
        let diag = Diagnostic {
            range: Range::new(
                offset_to_position(source, when_start),
                offset_to_position(source, when_end),
            ),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("non-exhaustive-when".to_string())),
            message: "'when' expression must be exhaustive".to_string(),
            data: Some(serde_json::json!({
                "sealed_type": "Result",
                "missing_branches": ["Result.Err", "Result.Loading"],
            })),
            ..Diagnostic::default()
        };
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(
                offset_to_position(source, when_start),
                offset_to_position(source, when_start),
            ),
            context: CodeActionContext {
                diagnostics: vec![diag],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let add_branches = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Add remaining branches" => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("add remaining branches quick fix");
        assert_eq!(add_branches.is_preferred, Some(true));
        let edit = &add_branches
            .edit
            .as_ref()
            .unwrap()
            .changes
            .as_ref()
            .unwrap()[&uri][0];
        let updated = apply_single_edit(source, edit);
        assert!(
            updated.contains("    is Result.Err -> TODO()\n")
                && updated.contains("    Result.Loading -> TODO()\n"),
            "expected class branch with `is` and object branch without `is`, got:\n{updated}"
        );
        assert!(
            hyperion_kotlin::parse(&updated).errors.is_empty(),
            "updated Kotlin must parse cleanly:\n{updated}"
        );

        let add_else = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Add 'else' branch" => Some(ca),
                _ => None,
            })
            .expect("add else branch quick fix");
        let else_edit = &add_else.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        let updated_else = apply_single_edit(source, else_edit);
        assert!(updated_else.contains("    else -> TODO()\n"));
    }

    #[test]
    fn kotlin_lint_quick_fixes_clean_up_unnecessary_operators_and_redundant_type() {
        let temp = tempfile::tempdir().expect("tempdir");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));
        let uri = Url::parse("file:///repo/LintDemo.kt").unwrap();
        let source = "fun demo(name: String) {\n    val x: Int = 5\n    println(name?.length)\n    println(name!!.uppercase())\n}\n";

        let diags =
            crate::inspections::run_kotlin_inspections(&parse_kotlin(source), source, false);

        for (code, expected_title, expected_substr) in [
            (
                "KT-REDUNDANT-EXPLICIT-TYPE",
                "Remove redundant explicit type",
                "val x = 5",
            ),
            (
                "KT-UNNECESSARY-SAFE-CALL",
                "Replace '?.' with '.'",
                "println(name.length)",
            ),
            (
                "KT-UNNECESSARY-NOT-NULL-ASSERTION",
                "Remove unnecessary '!!'",
                "println(name.uppercase())",
            ),
        ] {
            let diag = diags
                .iter()
                .find(|d| d.code == Some(NumberOrString::String(code.to_string())))
                .unwrap_or_else(|| panic!("expected diagnostic {code} in {diags:?}"))
                .clone();
            let params = CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: diag.range,
                context: CodeActionContext {
                    diagnostics: vec![diag],
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            };
            let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
            let fix = actions
                .iter()
                .find_map(|a| match a {
                    CodeActionOrCommand::CodeAction(ca) if ca.title == expected_title => Some(ca),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("expected quick fix '{expected_title}' for {code}"));
            let edit = &fix.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
            let updated = apply_single_edit(source, edit);
            assert!(
                updated.contains(expected_substr),
                "expected '{expected_substr}' after applying {code} fix, got:\n{updated}"
            );
        }
    }

    #[test]
    fn test_kotlin_unused_import_variable_and_unreachable_quick_fixes() {
        let (_dir, index) = make_index_with_types(&[]);
        let uri = Url::parse("file:///Cleanup.kt").unwrap();
        let source = "\
import java.util.Date

fun clean(): Int {
    val deadConst = 42
    val sideEffect = compute()
    return 1
    println(\"never\")
}
";
        let diags =
            crate::inspections::run_kotlin_inspections(&parse_kotlin(source), source, false);

        // 1. KT-UNUSED-IMPORT -> deletes import line
        let unused_import = diags
            .iter()
            .find(|d| d.code == Some(NumberOrString::String("KT-UNUSED-IMPORT".to_string())))
            .expect("KT-UNUSED-IMPORT")
            .clone();
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: unused_import.range,
            context: CodeActionContext {
                diagnostics: vec![unused_import],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let fix = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Remove unused import" => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("Remove unused import fix");
        let updated = apply_single_edit(
            source,
            &fix.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            !updated.contains("import java.util.Date"),
            "expected import removed, got:\n{updated}"
        );

        // 2. KT-UNUSED-VARIABLE (pure literal `deadConst`) -> offers both Remove and Rename to `_deadConst`
        let pure_var = diags
            .iter()
            .find(|d| {
                d.code == Some(NumberOrString::String("KT-UNUSED-VARIABLE".to_string()))
                    && d.message.contains("deadConst")
            })
            .expect("KT-UNUSED-VARIABLE deadConst")
            .clone();
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: pure_var.range,
            context: CodeActionContext {
                diagnostics: vec![pure_var],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let remove_fix = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca)
                    if ca.title == "Remove unused variable 'deadConst'" =>
                {
                    Some(ca)
                }
                _ => None,
            })
            .expect("Remove unused variable fix for pure initializer");
        let updated = apply_single_edit(
            source,
            &remove_fix.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            !updated.contains("deadConst"),
            "expected deadConst removed, got:\n{updated}"
        );

        // 3. KT-UNUSED-VARIABLE (impure call `sideEffect`) -> offers Rename to `_sideEffect`, NOT Remove
        let impure_var = diags
            .iter()
            .find(|d| {
                d.code == Some(NumberOrString::String("KT-UNUSED-VARIABLE".to_string()))
                    && d.message.contains("sideEffect")
            })
            .expect("KT-UNUSED-VARIABLE sideEffect")
            .clone();
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: impure_var.range,
            context: CodeActionContext {
                diagnostics: vec![impure_var],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        assert!(
            !actions.iter().any(|a| matches!(a, CodeActionOrCommand::CodeAction(ca) if ca.title.starts_with("Remove unused variable"))),
            "impure initializer must not offer silent deletion: {actions:?}"
        );
        let rename_fix = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Rename to '_sideEffect'" => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("Rename to '_sideEffect' fix");
        let updated = apply_single_edit(
            source,
            &rename_fix.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            updated.contains("val _sideEffect = compute()"),
            "expected _sideEffect rename, got:\n{updated}"
        );

        // 4. KT-UNREACHABLE-CODE -> deletes dead statement line
        let unreachable = diags
            .iter()
            .find(|d| d.code == Some(NumberOrString::String("KT-UNREACHABLE-CODE".to_string())))
            .expect("KT-UNREACHABLE-CODE")
            .clone();
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: unreachable.range,
            context: CodeActionContext {
                diagnostics: vec![unreachable],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let actions = kotlin_code_actions(&index, FileId::new(1), &params, source);
        let dead_fix = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Remove unreachable code" => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("Remove unreachable code fix");
        let updated = apply_single_edit(
            source,
            &dead_fix.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            !updated.contains("println(\"never\")"),
            "expected unreachable statement deleted, got:\n{updated}"
        );
    }

    #[test]
    fn kotlin_organize_imports_prunes_unused_and_preserves_aliases_wildcards_and_operators() {
        let source = "\
package demo

import java.io.File
import java.util.UUID
import java.util.Date as JDate
import kotlinx.coroutines.flow.*
import demo.math.plus
import kotlin.collections.List

fun use(d: JDate, id: UUID) {
    val x = 1 + 2
    println(\"$d $id $x\")
}
";
        let edits = organize_kotlin_imports_edits(source).expect("expected organize edits");
        let updated = apply_single_edit(source, &edits[0]);
        assert!(
            !updated.contains("import java.io.File"),
            "unused File import should be pruned, got:\n{updated}"
        );
        assert!(
            !updated.contains("import kotlin.collections.List"),
            "redundant default List import should be pruned, got:\n{updated}"
        );
        assert!(
            updated.contains("import demo.math.plus\n"),
            "operator convention import must be preserved, got:\n{updated}"
        );
        assert!(
            updated.contains("import java.util.Date as JDate\n"),
            "used alias import must be preserved, got:\n{updated}"
        );
        assert!(
            updated.contains("import java.util.UUID\n"),
            "used UUID import must be preserved, got:\n{updated}"
        );
        assert!(
            updated.contains("import kotlinx.coroutines.flow.*\n"),
            "wildcard import must be preserved, got:\n{updated}"
        );
    }

    #[test]
    fn kotlin_create_function_quick_fix_inside_class_and_top_level() {
        let (_temp, index) = make_index_with_types(&[]);
        let uri = Url::parse("file:///repo/Service.kt").unwrap();

        // 1. Inside class with named + literal + identifier + trailing lambda arguments
        let class_source = "\
class BillingService {
    fun run(userId: String) {
        computeInvoice(userId, amount = 42, \"USD\") { }
    }
}
";
        let diag = Diagnostic {
            range: Range::new(Position::new(2, 8), Position::new(2, 22)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "Unresolved reference: computeInvoice".to_string(),
            ..Diagnostic::default()
        };
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(2, 10), Position::new(2, 10)),
            context: CodeActionContext {
                diagnostics: vec![diag],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let actions = kotlin_code_actions(&index, FileId::new(1), &params, class_source);
        let create_fn = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca)
                    if ca.title == "Create function 'computeInvoice'" =>
                {
                    Some(ca)
                }
                _ => None,
            })
            .expect("expected Create function quick fix inside class");
        assert_eq!(create_fn.kind, Some(CodeActionKind::QUICKFIX));
        let updated = apply_single_edit(
            class_source,
            &create_fn.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            updated.contains(
                "    private fun computeInvoice(userId: Any, amount: Int, p2: String, block: () -> Unit) {"
            ),
            "expected inferred member function signature inside class, got:\n{updated}"
        );
        assert!(
            updated.contains("        TODO(\"Not yet implemented\")"),
            "expected TODO body, got:\n{updated}"
        );

        // 2. Top-level unresolved bare call appends top-level private fun
        let top_source = "\
fun main() {
    helper(true, 3.14)
}
";
        let top_diag = Diagnostic {
            range: Range::new(Position::new(1, 4), Position::new(1, 10)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "Unresolved reference: helper".to_string(),
            ..Diagnostic::default()
        };
        let top_params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(1, 6), Position::new(1, 6)),
            context: CodeActionContext {
                diagnostics: vec![top_diag],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let top_actions = kotlin_code_actions(&index, FileId::new(2), &top_params, top_source);
        let create_top = top_actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) if ca.title == "Create function 'helper'" => {
                    Some(ca)
                }
                _ => None,
            })
            .expect("expected top-level Create function quick fix");
        let top_updated = apply_single_edit(
            top_source,
            &create_top.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0],
        );
        assert!(
            top_updated.contains("private fun helper(p0: Boolean, p1: Double) {"),
            "expected top-level private fun stub, got:\n{top_updated}"
        );

        // 3. Qualified call `obj.missing()` must NOT offer a local function quick fix
        let qualified_source = "fun main(x: String) { x.missing() }\n";
        let qual_diag = Diagnostic {
            range: Range::new(Position::new(0, 24), Position::new(0, 31)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "Unresolved reference: missing".to_string(),
            ..Diagnostic::default()
        };
        let qual_params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 26), Position::new(0, 26)),
            context: CodeActionContext {
                diagnostics: vec![qual_diag],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let qual_actions =
            kotlin_code_actions(&index, FileId::new(3), &qual_params, qualified_source);
        assert!(
            !qual_actions.iter().any(|a| matches!(
                a,
                CodeActionOrCommand::CodeAction(ca) if ca.title.starts_with("Create function")
            )),
            "qualified member call must not offer Create function"
        );
    }
}
