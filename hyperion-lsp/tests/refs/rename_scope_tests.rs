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

/// JLS 6.3 and 6.4: for-each variables, catch parameters, pattern bindings,
/// resources and compact-constructor parameters are declarations of their own.
/// A field of another class that merely has the same name must not make the
/// rename of this field refuse, and those declarations must stay untouched.
#[test]
fn field_rename_ignores_same_named_bindings_of_every_declaration_kind() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Holder.java",
        r"
        package p;
        public class Holder {
            public int <field>item;
            int read() { return item; }
        }
        ",
    );
    let others = [
        (
            "ForEach",
            "void m(int[] a) { for (int item : a) { System.out.println(item); } }",
        ),
        (
            "Catch",
            "void m() { try { run(); } catch (RuntimeException item) { item.printStackTrace(); } } void run() {}",
        ),
        (
            "InstanceOf",
            "int m(Object o) { if (o instanceof String item && item.isEmpty()) { return item.length(); } return 0; }",
        ),
        (
            "InstanceOfNegated",
            "int m(Object o) { if (!(o instanceof String item)) { return 0; } return item.length(); }",
        ),
        (
            "Resource",
            "void m() throws Exception { try (java.io.StringReader item = open()) { item.read(); } }",
        ),
        (
            "TypePatternCase",
            "int m(Object o) { return switch (o) { case String item -> item.length(); default -> 0; }; }",
        ),
        (
            "RecordPatternCase",
            "int m(Object o) { return switch (o) { case Pt(int item, int y) -> item + y; default -> 0; }; } record Pt(int item, int y) {}",
        ),
        (
            "CompactCtor",
            "record Rec(int item) { Rec { if (item < 0) { throw new IllegalArgumentException(); } } }",
        ),
        (
            "Lambda",
            "java.util.function.IntUnaryOperator m() { return item -> item + 1; }",
        ),
        ("Local", "int m() { int item = 1; return item; }"),
    ];
    for (name, body) in &others {
        test.add_file(
            &format!("p/{name}.java"),
            &format!("package p;\nclass {name} {{ {body} }}\n"),
        );
    }

    let edit = rename_ok(&mut test, "p/Holder.java", "<field>", "entry");
    let edited = apply(&test, &edit);
    assert_eq!(
        edited.keys().collect::<Vec<_>>(),
        vec!["p/Holder.java"],
        "only the field's own file is edited"
    );
    assert_eq!(
        edited["p/Holder.java"],
        r"
        package p;
        public class Holder {
            public int entry;
            int read() { return entry; }
        }
        "
    );
}

/// Inside the field's own class, a binding hides the field only within its
/// scope (JLS 6.4.1, 6.3.2): uses after the binding's scope still read the
/// field and must be renamed, uses inside it must not.
#[test]
fn field_rename_edits_exactly_the_uses_outside_each_bindings_scope() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Holder.java",
        r"
        package p;
        class Holder {
            int <field>item;
            int m(Object o, int[] a) {
                int total = item;
                if (o instanceof Integer item && item > 0) { total += item; }
                total += item;
                for (int item : a) { total += item; }
                total += item;
                try { run(); } catch (RuntimeException item) { total += item.hashCode(); }
                total += item;
                try (java.io.StringReader item = open()) { total += item.hashCode(); } catch (Exception e) { }
                total += item;
                if (!(o instanceof Integer item)) { return total; }
                return total + item;
            }
            int later(Object o) { return item; }
            void run() {}
            java.io.StringReader open() { return null; }
        }
        ",
    );

    let edit = rename_ok(&mut test, "p/Holder.java", "<field>", "entry");
    assert_eq!(
        apply(&test, &edit)["p/Holder.java"],
        r"
        package p;
        class Holder {
            int entry;
            int m(Object o, int[] a) {
                int total = entry;
                if (o instanceof Integer item && item > 0) { total += item; }
                total += entry;
                for (int item : a) { total += item; }
                total += entry;
                try { run(); } catch (RuntimeException item) { total += item.hashCode(); }
                total += entry;
                try (java.io.StringReader item = open()) { total += item.hashCode(); } catch (Exception e) { }
                total += entry;
                if (!(o instanceof Integer item)) { return total; }
                return total + item;
            }
            int later(Object o) { return entry; }
            void run() {}
            java.io.StringReader open() { return null; }
        }
        "
    );
}

/// JLS 8.10.4.2: the implicit parameters of a compact constructor are named
/// like the record components. Renaming one record's component must not touch
/// another record's compact constructor, which reads its own parameter.
#[test]
fn record_component_rename_leaves_other_records_compact_constructors_alone() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Rec.java",
        r"
        package p;
        record Rec(int radius) {
            Rec {
                if (radius < 0) { throw new IllegalArgumentException(); }
            }
        }
        ",
    );
    test.add_file(
        "p/Rec2.java",
        r"
        package p;
        record Rec2(int <component>radius) {}
        ",
    );

    let edit = rename_ok(&mut test, "p/Rec2.java", "<component>", "r");
    let edited = apply(&test, &edit);
    assert_eq!(edited.keys().collect::<Vec<_>>(), vec!["p/Rec2.java"]);
    assert_eq!(
        edited["p/Rec2.java"],
        r"
        package p;
        record Rec2(int r) {}
        "
    );
}

/// Renaming the component itself would also have to rename the compact
/// constructor's reads of it (JLS 8.10.4.2: the implicit parameter keeps the
/// component's name). Those reads are not tracked as usages of the component,
/// so the rename must be refused rather than leave them behind.
#[test]
fn record_component_rename_is_refused_while_a_compact_constructor_reads_it() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Rec.java",
        r"
        package p;
        record Rec(int <component>radius) {
            Rec {
                if (radius < 0) { throw new IllegalArgumentException(); }
            }
        }
        ",
    );

    let error = test
        .rename("p/Rec.java", "<component>", "r")
        .expect_err("a rename that would leave the compact constructor stale must be refused");
    assert!(error.contains("'radius'"), "unexpected message: {error}");
}
