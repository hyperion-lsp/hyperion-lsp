// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

use hyperion_workspace::symbol_extractor::SymbolExtractor;

fn check_components(source: &str, names: [&str; 2]) {
    let result = SymbolExtractor::extract(source).unwrap();
    // The type, two fields, two accessors, equals, hashCode and toString.
    assert_eq!(result.symbols.len(), 8);
    for name in names {
        let member = |kind| {
            result
                .symbols
                .iter()
                .find(|s| s.simple_name.as_ref() == name && s.kind == kind)
                .unwrap()
        };
        let field = member(lsp_types::SymbolKind::FIELD);
        let accessor = member(lsp_types::SymbolKind::METHOD);
        assert!(field.modifiers.is_private && field.modifiers.is_final);
        assert!(accessor.modifiers.is_public);
        assert_eq!(field.range, accessor.range);
        assert_eq!(field.return_type, accessor.return_type);
    }
}

#[test]
fn test_generic_record_extraction() {
    check_components(
        "package com.example; public record Pair<T, U>(T first, U second) {}",
        ["first", "second"],
    );
}

#[test]
fn test_non_generic_record_extraction() {
    check_components(
        "package com.example; public record User(String name, String email) {}",
        ["name", "email"],
    );
}
