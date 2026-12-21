// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `Outer.this` is the enclosing instance of the lexically enclosing class
//! `Outer`, so `Outer.this.x` names `Outer`'s field and not the inner class's
//! (JLS §15.8.4).

use crate::lsp_test_framework::{goto_response_to_locations, LspTest};

const SOURCE: &str = r"
    package com.example;

    public class Outer {
        int <outer>x = 1;
        int <outerm>twice() { return 2; }

        class Inner {
            int <inner>x = 10;
            int <innerm>twice() { return 20; }
            int sum() {
                return Outer.this.x<|f> + this.x + Outer.this.twice<|m>() + this.twice();
            }
        }
    }
";

fn starts(locations: &[tower_lsp::lsp_types::Location]) -> Vec<(u32, u32)> {
    locations
        .iter()
        .map(|location| (location.range.start.line, location.range.start.character))
        .collect()
}

#[test]
fn field_of_qualified_this_is_the_outer_field() {
    let mut test = LspTest::new();
    test.add_file("com/example/Outer.java", SOURCE);
    let outer = test
        .get_marker_position("com/example/Outer.java", "<outer>")
        .unwrap();

    let found = goto_response_to_locations(
        test.goto_definition("com/example/Outer.java", "<|f>")
            .unwrap(),
    );

    assert_eq!(starts(&found), vec![(outer.line, outer.character)]);
}

#[test]
fn method_of_qualified_this_is_the_outer_method() {
    let mut test = LspTest::new();
    test.add_file("com/example/Outer.java", SOURCE);
    let outer = test
        .get_marker_position("com/example/Outer.java", "<outerm>")
        .unwrap();

    let found = goto_response_to_locations(
        test.goto_definition("com/example/Outer.java", "<|m>")
            .unwrap(),
    );

    assert_eq!(starts(&found), vec![(outer.line, outer.character)]);
}
