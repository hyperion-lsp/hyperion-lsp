// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! A type declared with a backtick-quoted name is indexed under that name, and
//! no second symbol is made from its supertype.

use hyperion_kotlin::SymbolExtractor;
use lsp_types::SymbolKind;

fn type_symbols(source: &str) -> Vec<(String, SymbolKind)> {
    SymbolExtractor::extract(source)
        .unwrap()
        .symbols
        .into_iter()
        .filter(|s| {
            matches!(
                s.kind,
                SymbolKind::CLASS | SymbolKind::INTERFACE | SymbolKind::ENUM | SymbolKind::OBJECT
            )
        })
        .map(|s| (s.fqn.to_string(), s.kind))
        .collect()
}

#[test]
fn backticked_class_is_indexed_under_its_own_name_not_its_supertype() {
    let source = "package p\nabstract class W { fun hello() {} }\nclass `-Sub` : W()\n";
    assert_eq!(
        type_symbols(source),
        vec![
            ("p.W".to_string(), SymbolKind::CLASS),
            ("p.-Sub".to_string(), SymbolKind::CLASS),
        ]
    );
}

#[test]
fn backticked_interface_and_object_are_indexed_under_their_own_names() {
    let source = "package p\ninterface Base\ninterface `my-iface` : Base\nobject `my-obj` : Base\n";
    assert_eq!(
        type_symbols(source),
        vec![
            ("p.Base".to_string(), SymbolKind::INTERFACE),
            ("p.my-iface".to_string(), SymbolKind::INTERFACE),
            ("p.my-obj".to_string(), SymbolKind::OBJECT),
        ]
    );
}

#[test]
fn backticked_class_keeps_its_supertype_and_members() {
    let source = "package p\nopen class W\nclass `Sub` : W() { fun own() {} }\n";
    let result = SymbolExtractor::extract(source).unwrap();
    let sub = result
        .symbols
        .iter()
        .find(|s| s.fqn == "p.Sub")
        .expect("Sub is indexed");
    assert_eq!(sub.parent_class.as_deref(), Some("W"));
    assert!(result.symbols.iter().any(|s| s.fqn == "p.Sub.own"));
}
