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

/// A compact constructor reads the implicit parameter named by the
/// component. Renaming the component must change those reads too.
#[test]
fn record_component_rename_updates_compact_constructor_reads() {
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

    let edit = rename_ok(&mut test, "p/Rec.java", "<component>", "r");
    let edited = apply(&test, &edit);
    assert_eq!(
        edited["p/Rec.java"],
        r"
        package p;
        record Rec(int r) {
            Rec {
                if (r < 0) { throw new IllegalArgumentException(); }
            }
        }
        "
    );
}

/// JLS 6.5.2: a simple name that qualifies a static member or a class literal
/// is a type name unless a variable of that name is in scope (JLS 6.4.2).
/// Renaming the class must edit those qualifiers, and only those.
#[test]
fn class_rename_edits_type_qualifiers_but_not_obscuring_variables_or_other_types() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Util.java",
        r"
        package p;
        public class <decl>Util {
            public static final int SIZE = 3;
            public static int help() { return SIZE; }
            public static class Inner { public static int deep() { return 1; } }
        }
        ",
    );
    test.add_file(
        "p/Client.java",
        r"
        package p;
        class Client {
            int a = Util.help();
            int b = Util.SIZE;
            Object c = Util.class;
            int d = Util.help() + Util.SIZE + other(Util.SIZE);
            int e = Util.Inner.deep();
            int other(int x) { return x; }
            int shadow(Holder Util) { return Util.help(); }
            int local() { Holder Util = new Holder(); return Util.help(); }
            class Nested { Holder Util; int g() { return Util.help(); } }
        }
        class Holder {
            Holder Util;
            int help() { return 0; }
        }
        ",
    );
    test.add_file(
        "q/Other.java",
        r"
        package q;
        public class Util {
            public static int help() { return 7; }
            public static final int SIZE = 4;
        }
        class UseOther {
            int a = Util.help() + Util.SIZE + (Util.class == null ? 0 : 1);
        }
        ",
    );

    let edit = rename_ok(&mut test, "p/Util.java", "<decl>", "Tools");
    let edited = apply(&test, &edit);
    assert_eq!(
        edited.keys().map(String::as_str).collect::<Vec<_>>(),
        ["p/Client.java", "p/Util.java"],
        "q/Other.java declares its own Util and must stay untouched"
    );
    assert_eq!(
        edited["p/Client.java"],
        r"
        package p;
        class Client {
            int a = Tools.help();
            int b = Tools.SIZE;
            Object c = Tools.class;
            int d = Tools.help() + Tools.SIZE + other(Tools.SIZE);
            int e = Tools.Inner.deep();
            int other(int x) { return x; }
            int shadow(Holder Util) { return Util.help(); }
            int local() { Holder Util = new Holder(); return Util.help(); }
            class Nested { Holder Util; int g() { return Util.help(); } }
        }
        class Holder {
            Holder Util;
            int help() { return 0; }
        }
        "
    );
}

/// Find-references on a class lists its type qualifiers (JLS 6.5.2) but not a
/// variable that obscures the type name (JLS 6.4.2) and not another class that
/// happens to have the same simple name.
#[test]
fn class_references_include_type_qualifiers_only() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Util.java",
        r"
        package p;
        public class <decl>Util {
            public static final int SIZE = 3;
            public static int help() { return SIZE; }
        }
        ",
    );
    test.add_file(
        "p/Client.java",
        r"
        package p;
        class Client {
            int a = <call>Util.help();
            int b = <field>Util.SIZE;
            Object c = <literal>Util.class;
            int shadow(Holder Util) { return Util.help(); }
        }
        class Holder { int help() { return 0; } }
        ",
    );
    test.add_file(
        "q/Util.java",
        r"
        package q;
        public class Util { public static int help() { return 7; } }
        class UseOther { int a = Util.help(); }
        ",
    );

    let mut found: Vec<(String, Position)> = test
        .find_references("p/Util.java", "<decl>", true)
        .expect("references")
        .into_iter()
        .map(|location| {
            let path = location.uri.path();
            (
                path.rsplit("/java/").next().unwrap_or(path).to_string(),
                location.range.start,
            )
        })
        .collect();
    found.sort_by_key(|(file, position)| (file.clone(), position.line, position.character));

    let mut expected = vec![(
        "p/Util.java".to_string(),
        test.get_marker_position("p/Util.java", "<decl>").unwrap(),
    )];
    for marker in ["<call>", "<field>", "<literal>"] {
        expected.push((
            "p/Client.java".to_string(),
            test.get_marker_position("p/Client.java", marker).unwrap(),
        ));
    }
    expected.sort_by_key(|(file, position)| (file.clone(), position.line, position.character));
    assert_eq!(found, expected);
}

const CHAINED_CONSTRUCTORS: &str = r"
        package p;
        public class Base {
            int v;
            public <noarg>Base() { this(0); }
            public <int>Base(int v) { this.v = v; }
            public <two>Base(int a, int b) { this(a + b); }
        }
        class Derived extends Base {
            Derived() { super(5); }
            Derived(int x) { super(x, 1); }
            Derived(String s) { this(); }
            Derived(long l) { super(); }
        }
        ";

/// JLS 8.8.7.1: `this(...)` and `super(...)` invoke the constructor chosen by
/// overload resolution, so each is a use of that constructor.
#[test]
fn explicit_constructor_invocations_are_references_to_the_chosen_constructor() {
    let mut test = LspTest::new();
    test.add_file("p/Base.java", CHAINED_CONSTRUCTORS);
    let file = test.get_file("p/Base.java").unwrap().clean_content.clone();
    let uses = |needle: &str| -> Vec<Position> {
        // Start of the keyword in every occurrence of `needle`.
        file.match_indices(needle)
            .map(|(offset, _)| {
                let before = &file[..offset];
                let line = before.matches('\n').count() as u32;
                let column = offset - before.rfind('\n').map_or(0, |i| i + 1);
                Position::new(line, column as u32)
            })
            .collect()
    };

    let locations = |test: &mut LspTest, marker: &str| -> Vec<Position> {
        let mut found: Vec<Position> = test
            .find_references("p/Base.java", marker, false)
            .expect("references")
            .into_iter()
            .map(|location| location.range.start)
            .collect();
        found.sort_by_key(|position| (position.line, position.character));
        found
    };

    // Base(int): this(0) in Base() and this(a + b) in Base(int, int); super(5).
    let mut expected_int = uses("this(0)");
    expected_int.extend(uses("this(a + b)"));
    expected_int.extend(uses("super(5)"));
    expected_int.sort_by_key(|position| (position.line, position.character));
    assert_eq!(locations(&mut test, "<int>"), expected_int);

    // Base(int, int): only super(x, 1). Base(): only super(). The call
    // `this()` in Derived(String) belongs to Derived().
    assert_eq!(locations(&mut test, "<two>"), uses("super(x, 1)"));
    assert_eq!(locations(&mut test, "<noarg>"), uses("super()"));
}

/// The keyword of `this(...)` is not a spelling of the class name, so renaming
/// the class must neither edit it nor refuse because of it.
#[test]
fn class_rename_ignores_explicit_constructor_invocations() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Base.java",
        &CHAINED_CONSTRUCTORS.replace("public class Base", "public class <decl>Base"),
    );

    let edit = rename_ok(&mut test, "p/Base.java", "<decl>", "Root");
    let edited = apply(&test, &edit);
    assert_eq!(
        edited["p/Base.java"],
        CHAINED_CONSTRUCTORS
            .replace("<noarg>Base", "Root")
            .replace("<int>Base", "Root")
            .replace("<two>Base", "Root")
            .replace("class Base", "class Root")
            .replace("extends Base", "extends Root")
    );
}

/// A record's own members are used inside the record like a class's are
/// (JLS 8.10.3): find-references on a record method sees the unqualified call.
#[test]
fn references_inside_a_record_find_calls_to_its_own_members() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Circle.java",
        r"
        package p;
        record Circle(double r) {
            double <decl>d() { return r * 2; }
            double describe() { return <call>d() + 1; }
        }
        ",
    );

    let found: Vec<Position> = test
        .find_references("p/Circle.java", "<decl>", false)
        .expect("references")
        .into_iter()
        .map(|location| location.range.start)
        .collect();
    let call = test.get_marker_position("p/Circle.java", "<call>").unwrap();
    assert_eq!(found, vec![call]);
}

const OVERLOADS: &str = r"
        package p;
        public class Ov {
            public void <int>over(int x) {}
            public void <str>over(String s) {}
            public void <arr>over(int[] a) {}
            public void <grid>over(String[][] g) {}
            void use(Ov o) {
                o.over(1);
                o.over(new int[0]);
                o.over(new String[2][3]);
                o.over(new int[]{1});
            }
        }
        ";

fn overload_references(marker: &str) -> Vec<u32> {
    let mut test = LspTest::new();
    test.add_file("p/Ov.java", OVERLOADS);
    let mut lines: Vec<u32> = test
        .find_references("p/Ov.java", marker, false)
        .expect("references")
        .into_iter()
        .map(|location| location.range.start.line)
        .collect();
    lines.sort_unstable();
    lines
}

/// JLS 15.12.2: a call binds to the overload its argument types select. An
/// array creation expression has an array type (JLS 15.10.1), so it must not
/// be taken for a call of the overload of its element type.
#[test]
fn overload_references_type_array_creation_arguments() {
    assert_eq!(overload_references("<int>"), vec![8], "over(int)");
    assert_eq!(
        overload_references("<str>"),
        Vec::<u32>::new(),
        "over(String)"
    );
    assert_eq!(overload_references("<arr>"), vec![9, 11], "over(int[])");
    assert_eq!(overload_references("<grid>"), vec![10], "over(String[][])");
}

/// `new String[2][3]` is a `String[][]`: renaming `over(String)` must not
/// rewrite the call that binds to `over(String[][])`.
#[test]
fn overload_rename_leaves_array_creation_calls_alone() {
    let mut test = LspTest::new();
    test.add_file("p/Ov.java", OVERLOADS);
    let edit = rename_ok(&mut test, "p/Ov.java", "<str>", "ov");
    assert_eq!(
        apply(&test, &edit)["p/Ov.java"],
        OVERLOADS
            .replace("<str>over", "ov")
            .replace("<int>", "")
            .replace("<arr>", "")
            .replace("<grid>", "")
    );
}

#[test]
fn record_component_field_and_accessor_move_together() {
    let mut test = LspTest::new();
    test.add_file("p/Circle.java", "package p; record Circle(int <component>radius) { int size() { return this.<field>radius; } }");
    test.add_file(
        "p/Use.java",
        "package p; class Use { int read(Circle c) { return c.<call>radius(); } }",
    );
    for (file, marker) in [
        ("p/Circle.java", "<component>"),
        ("p/Circle.java", "<field>"),
        ("p/Use.java", "<call>"),
    ] {
        let edit = rename_ok(&mut test, file, marker, "r");
        let edited = apply(&test, &edit);
        assert_eq!(
            edited["p/Circle.java"],
            "package p; record Circle(int r) { int size() { return this.r; } }"
        );
        assert_eq!(
            edited["p/Use.java"],
            "package p; class Use { int read(Circle c) { return c.r(); } }"
        );
    }
}

#[test]
fn record_rename_refuses_to_orphan_explicit_declarations() {
    for body in [
        "Circle(int <explicit>radius) { this.radius = radius; }",
        "public int <explicit>radius() { return Math.abs(radius); }",
    ] {
        let mut test = LspTest::new();
        test.add_file(
            "p/Circle.java",
            &format!("package p; record Circle(int <component>radius) {{ {body} }}"),
        );
        for marker in ["<component>", "<explicit>"] {
            let result = test.rename("p/Circle.java", marker, "width");
            assert!(
                matches!(result, Err(_) | Ok(None)),
                "{body} {marker}: {result:?}"
            );
        }
    }
}
