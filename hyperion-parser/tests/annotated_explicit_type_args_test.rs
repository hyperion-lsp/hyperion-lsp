// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Type annotations inside explicit type arguments (JLS §15.12, §9.7.4):
//! `Util.<String, @Nullable String>where(a, b)`.

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse_body(statements: &str) -> (SyntaxNode, Vec<String>) {
    let source = format!("class T {{ void f() {{ {statements} }} }}");
    let tokens = Lexer::new(&source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

#[test]
fn annotated_type_arguments_of_a_method_call() {
    for statements in [
        "Object o = T.<String, @Nullable String> where(\"a\", \"b\");",
        "Object o = T.<@Nullable String> where(\"a\");",
        "Object o = T.<java.util.@Nullable List<String>> where(null);",
        "Object o = T.<String @Nullable []> where(null);",
        "Object o = this.<@A @B(1) String> where(null);",
        "T.<@Nullable String> where(null);",
        "Object o = java.util.List.<@Nullable String> of();",
    ] {
        let (root, errors) = parse_body(statements);
        assert!(errors.is_empty(), "{statements}\n{errors:?}");
        assert!(
            root.descendants()
                .any(|n| n.kind() == SyntaxKind::METHOD_CALL_EXPR),
            "{statements} must contain a method call"
        );
    }
}

#[test]
fn malformed_annotated_type_arguments_still_report_errors() {
    for statements in [
        "Object o = T.<@> where(null);",
        "Object o = T.<@Nullable> where(null);",
    ] {
        let (_, errors) = parse_body(statements);
        assert!(!errors.is_empty(), "{statements} should be an error");
    }
}
