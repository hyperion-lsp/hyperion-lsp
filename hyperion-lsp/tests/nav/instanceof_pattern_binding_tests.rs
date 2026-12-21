// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `instanceof` pattern variables. The binding is in scope wherever the
//! pattern must have matched, which includes the rest of an `&&` condition
//! (JLS §6.3.1.1, §6.3.2.2).

use crate::lsp_test_framework::LspTest;

const SOURCE: &str = r"
    package com.example;

    public class Test {
        void run(Object obj) {
            if (obj instanceof String <def>s<|0>tr
                    && s<|1>tr.isEmpty()) {
                System.out.println(s<|2>tr);
            }
        }
    }
";

fn lines_and_columns(locations: &[tower_lsp::lsp_types::Location]) -> Vec<(u32, u32)> {
    let mut found = locations
        .iter()
        .map(|location| (location.range.start.line, location.range.start.character))
        .collect::<Vec<_>>();
    found.sort_unstable();
    found
}

#[test]
fn use_in_the_same_condition_resolves_to_the_binding() {
    let mut test = LspTest::new();
    test.add_file("com/example/Test.java", SOURCE);
    let expected = test
        .get_marker_position("com/example/Test.java", "<def>")
        .expect("declaration marker");

    let locations = crate::lsp_test_framework::goto_response_to_locations(
        test.goto_definition("com/example/Test.java", "<|1>")
            .expect("definition request"),
    );

    assert_eq!(
        lines_and_columns(&locations),
        vec![(expected.line, expected.character)]
    );
}

#[test]
fn use_in_the_body_resolves_to_the_binding() {
    let mut test = LspTest::new();
    test.add_file("com/example/Test.java", SOURCE);
    let expected = test
        .get_marker_position("com/example/Test.java", "<def>")
        .expect("declaration marker");

    let locations = crate::lsp_test_framework::goto_response_to_locations(
        test.goto_definition("com/example/Test.java", "<|2>")
            .expect("definition request"),
    );

    assert_eq!(
        lines_and_columns(&locations),
        vec![(expected.line, expected.character)]
    );
}

#[test]
fn references_from_the_binding_cover_both_uses() {
    let mut test = LspTest::new();
    test.add_file("com/example/Test.java", SOURCE);
    let declaration = test
        .get_marker_position("com/example/Test.java", "<def>")
        .expect("declaration marker");
    let first = test
        .get_marker_position("com/example/Test.java", "<|1>")
        .expect("marker");
    let second = test
        .get_marker_position("com/example/Test.java", "<|2>")
        .expect("marker");

    let references = test
        .find_references("com/example/Test.java", "<|0>", true)
        .expect("references request");

    let mut expected = vec![
        (declaration.line, declaration.character),
        (first.line, first.character - 1),
        (second.line, second.character - 1),
    ];
    expected.sort_unstable();
    assert_eq!(lines_and_columns(&references), expected);
}

#[test]
fn references_from_a_use_in_the_condition_cover_the_binding_too() {
    let mut test = LspTest::new();
    test.add_file("com/example/Test.java", SOURCE);

    let references = test
        .find_references("com/example/Test.java", "<|1>", true)
        .expect("references request");

    assert_eq!(references.len(), 3, "{references:?}");
}

#[test]
fn member_of_a_binding_used_in_the_same_condition_resolves() {
    let mut test = LspTest::new();
    test.add_file(
        "com/example/Test.java",
        r"
            package com.example;

            public class Test {
                record Circle(double <def>radius) {}
                boolean run(Object o) {
                    if (o instanceof Circle c && c.radi<|>us() > 1) return true;
                    return false;
                }
            }
        ",
    );
    let expected = test
        .get_marker_position("com/example/Test.java", "<def>")
        .expect("declaration marker");

    let locations = crate::lsp_test_framework::goto_response_to_locations(
        test.goto_definition("com/example/Test.java", "<|>")
            .expect("definition request"),
    );

    assert_eq!(
        lines_and_columns(&locations),
        vec![(expected.line, expected.character)]
    );
}
