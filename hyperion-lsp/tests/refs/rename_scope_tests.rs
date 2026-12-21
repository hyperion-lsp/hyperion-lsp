// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Rename must edit exactly the declarations and uses of the chosen symbol:
//! never a different symbol that happens to share its name (JLS 6.4.1 shadowing,
//! JLS 6.4.2 obscuring).

use crate::lsp_test_framework::LspTest;
use std::collections::BTreeMap;
use tower_lsp::lsp_types::{Position, TextEdit, WorkspaceEdit};

/// Apply `edit` to the clean content of the harness files and return the
/// new text of every file the edit touches.
fn apply(test: &LspTest, edit: &WorkspaceEdit) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (uri, edits) in edit.changes.as_ref().expect("edit has changes") {
        let (name, file) = test
            .files()
            .iter()
            .find(|(name, _)| uri.path().ends_with(name.as_str()))
            .unwrap_or_else(|| panic!("edit for unknown file {uri}"));
        out.insert(name.clone(), apply_text_edits(&file.clean_content, edits));
    }
    out
}

fn apply_text_edits(source: &str, edits: &[TextEdit]) -> String {
    let offset = |position: Position| -> usize {
        let mut line_start = 0;
        for _ in 0..position.line {
            line_start += source[line_start..].find('\n').expect("line exists") + 1;
        }
        line_start + position.character as usize
    };
    let mut ordered: Vec<_> = edits.iter().collect();
    ordered.sort_by_key(|edit| std::cmp::Reverse(offset(edit.range.start)));
    let mut text = source.to_string();
    for edit in ordered {
        text.replace_range(
            offset(edit.range.start)..offset(edit.range.end),
            &edit.new_text,
        );
    }
    text
}

fn rename_ok(test: &mut LspTest, file: &str, marker: &str, new_name: &str) -> WorkspaceEdit {
    test.rename(file, marker, new_name)
        .expect("rename should not be refused")
        .expect("rename should produce an edit")
}

/// JLS 6.4.1: a parameter shadows a field of the same name inside the
/// constructor body, so renaming the parameter must not touch the field.
#[test]
fn renaming_a_parameter_declaration_does_not_edit_the_field_it_shadows() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Holder.java",
        r"
        package p;
        class Holder {
            int val;
            Holder(int <param>val) {
                this.val = val;
            }
            int get() { return val; }
            void set(int val) { this.val = val; }
        }
        ",
    );
    test.add_file(
        "p/Other.java",
        r"
        package p;
        class Other {
            int val;
            int f(Holder h) { return h.val + val; }
        }
        ",
    );

    let edit = rename_ok(&mut test, "p/Holder.java", "<param>", "nv");
    let edited = apply(&test, &edit);
    assert_eq!(edited.len(), 1, "only Holder.java is edited: {edited:?}");
    assert_eq!(
        edited["p/Holder.java"],
        r"
        package p;
        class Holder {
            int val;
            Holder(int nv) {
                this.val = nv;
            }
            int get() { return val; }
            void set(int val) { this.val = val; }
        }
        "
    );
}

/// A setter parameter that shares the field's name: renaming it edits the
/// parameter and its uses only, even when the field is also used elsewhere.
#[test]
fn renaming_a_setter_parameter_leaves_the_same_named_field_alone() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Box.java",
        r"
        package p;
        class Box {
            int count;
            void set(int <param>count) {
                this.count = count;
            }
            int get() { return count; }
        }
        ",
    );

    let edit = rename_ok(&mut test, "p/Box.java", "<param>", "n");
    assert_eq!(
        apply(&test, &edit)["p/Box.java"],
        r"
        package p;
        class Box {
            int count;
            void set(int n) {
                this.count = n;
            }
            int get() { return count; }
        }
        "
    );
}
