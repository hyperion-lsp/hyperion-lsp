// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! A record component is also a private final field (JLS 8.10.3). The field
//! must not make the component show up twice in navigation or completion.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::{GotoDefinitionResponse, Location};

fn locations(response: Option<GotoDefinitionResponse>) -> Vec<Location> {
    match response {
        Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location::new(link.target_uri, link.target_selection_range))
            .collect(),
        None => Vec::new(),
    }
}

const POINT: &str = r"package demo;
public record Point(int x, int y) {
    boolean same(Point o) { return x == o.<|>x && this.y == o.y; }
}
";

#[test]
fn goto_definition_on_a_record_field_access_lands_on_the_component() {
    let mut test = LspTest::new();
    test.add_file("demo/Point.java", POINT);
    let found = locations(
        test.goto_definition("demo/Point.java", "<|>")
            .expect("goto definition"),
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    // `Point(int x, int y)` is on line 1 (0-based), the component `x` at column 24.
    assert_eq!(found[0].range.start.line, 1, "{found:#?}");
    assert_eq!(found[0].range.start.character, 24, "{found:#?}");
}

#[test]
fn completion_after_a_record_value_offers_the_component_once_as_field_and_once_as_accessor() {
    let mut test = LspTest::new();
    test.add_file(
        "demo/Point.java",
        r"package demo;
public record Point(int x, int y) {
    int f(Point o) { return o.<|>; }
}
",
    );
    let items = test
        .completion("demo/Point.java", "<|>")
        .expect("completion");
    let named_x: Vec<_> = items
        .iter()
        .filter(|item| item.label == "x" || item.label.starts_with("x("))
        .collect();
    let fields = named_x
        .iter()
        .filter(|item| item.kind == Some(tower_lsp::lsp_types::CompletionItemKind::FIELD))
        .count();
    let methods = named_x
        .iter()
        .filter(|item| item.kind == Some(tower_lsp::lsp_types::CompletionItemKind::METHOD))
        .count();
    assert_eq!((fields, methods), (1, 1), "{named_x:#?}");
}
