// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! The kind a type's hover names.
//!
//! A hover on a type starts with what the type is. The index stores a Java
//! record under the protocol's `Struct` symbol kind, because the protocol has
//! no kind for records, but Java has no structs: the hover must say "Record".

use crate::lsp_test_framework::{hover_to_text, LspTest};

fn hover_text(test: &mut LspTest, file: &str) -> String {
    test.hover(file, "<|>")
        .unwrap_or_else(|error| panic!("hover request failed for {file}: {error}"))
        .map(|hover| hover_to_text(&hover))
        .unwrap_or_default()
}

fn record_workspace(usage: &str) -> LspTest {
    let mut test = LspTest::new();
    test.add_file(
        "com/example/Point.java",
        "package com.example;\npublic record Point(int x, int y) {}\n",
    );
    test.add_file("com/example/Use.java", usage);
    test
}

#[test]
fn a_record_used_as_a_type_hovers_as_a_record() {
    let mut test =
        record_workspace("package com.example;\npublic class Use {\n    Po<|>int origin;\n}\n");

    let text = hover_text(&mut test, "com/example/Use.java");
    assert!(
        text.contains("Record") && text.contains("Point"),
        "expected the hover to call Point a record:\n{text}"
    );
    assert!(
        !text.contains("Struct"),
        "Java has no structs, the hover must not name one:\n{text}"
    );
}

#[test]
fn a_record_declaration_hovers_as_a_record() {
    let mut test = LspTest::new();
    test.add_file(
        "com/example/Point.java",
        "package com.example;\npublic record Po<|>int(int x, int y) {}\n",
    );

    let text = hover_text(&mut test, "com/example/Point.java");
    assert!(
        text.contains("Record") && text.contains("Point"),
        "expected the hover to call Point a record:\n{text}"
    );
    assert!(
        !text.contains("Struct"),
        "Java has no structs, the hover must not name one:\n{text}"
    );
}
