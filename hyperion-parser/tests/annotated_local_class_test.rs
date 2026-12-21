// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Annotations and modifiers in front of a local class, interface, enum or
//! record declaration (JLS §14.3, §8.1.1).

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse_body(statements: &str) -> (SyntaxNode, Vec<String>) {
    let source = format!("class T {{ void f() {{ {statements} }} }}");
    let tokens = Lexer::new(&source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

fn count(root: &SyntaxNode, kind: SyntaxKind) -> usize {
    root.descendants().filter(|n| n.kind() == kind).count()
}

#[test]
fn annotated_local_classes() {
    for (statements, kind) in [
        (
            "@SuppressWarnings(\"unused\") class Other {}",
            SyntaxKind::CLASS_DECL,
        ),
        (
            "@SuppressWarnings(\"unused\") final class Key { int x; }",
            SyntaxKind::CLASS_DECL,
        ),
        (
            "@Deprecated @SuppressWarnings(\"unused\") abstract class Abs {}",
            SyntaxKind::CLASS_DECL,
        ),
        ("final @Deprecated class Key {}", SyntaxKind::CLASS_DECL),
        ("@Deprecated interface I {}", SyntaxKind::INTERFACE_DECL),
        ("@Deprecated enum E { A, B }", SyntaxKind::ENUM_DECL),
        ("@Deprecated record R(int x) {}", SyntaxKind::RECORD_DECL),
        ("@Deprecated static class S {}", SyntaxKind::CLASS_DECL),
    ] {
        let (root, errors) = parse_body(statements);
        assert!(errors.is_empty(), "{statements}\n{errors:?}");
        // The enclosing `class T` is a CLASS_DECL too.
        let expected = if kind == SyntaxKind::CLASS_DECL { 2 } else { 1 };
        assert_eq!(count(&root, kind), expected, "{statements}");
        assert_eq!(count(&root, SyntaxKind::LOCAL_VAR_DECL), 0, "{statements}");
    }
}

#[test]
fn annotated_local_variables_still_parse_as_variables() {
    for statements in [
        "@SuppressWarnings(\"unused\") int x = 1;",
        "@Deprecated final String s = \"a\";",
        "final @Deprecated String s = \"a\";",
        "@Deprecated var v = 1;",
    ] {
        let (root, errors) = parse_body(statements);
        assert!(errors.is_empty(), "{statements}\n{errors:?}");
        assert_eq!(count(&root, SyntaxKind::LOCAL_VAR_DECL), 1, "{statements}");
    }
}

#[test]
fn annotated_local_class_neighbours_report_errors() {
    for statements in ["@Deprecated class {}", "@Deprecated class", "@Deprecated;"] {
        let (_, errors) = parse_body(statements);
        assert!(!errors.is_empty(), "{statements} should be an error");
    }
}
