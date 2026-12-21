// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Two rarely written but legal forms:
//! - explicit type arguments of a constructor, `new <Integer>G<String>(1, "s")`
//!   (JLS §15.9);
//! - array dimensions after a method's parameter list, `int[] f()[]` (JLS §8.4,
//!   a legacy spelling of the result type `int[][]`).

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse(source: &str) -> (SyntaxNode, Vec<String>) {
    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

fn count(root: &SyntaxNode, kind: SyntaxKind) -> usize {
    root.descendants().filter(|n| n.kind() == kind).count()
}

#[test]
fn constructor_with_explicit_type_arguments() {
    for expression in [
        "new <Integer>G<String>(1, \"s\")",
        "new <Integer, String>G<String>(1, \"s\")",
        "new <@Nullable Integer>G<String>(1, \"s\")",
        "new <Integer>G<>(1, \"s\")",
        "new <Integer>p.G<String>(1, \"s\")",
        "outer.new <Integer>Inner(1)",
        "new <Integer>G<String>(1, \"s\") { }",
    ] {
        let source = format!("class T {{ Object o = {expression}; }}");
        let (root, errors) = parse(&source);
        assert!(errors.is_empty(), "{expression}\n{errors:?}");
        assert_eq!(count(&root, SyntaxKind::NEW_EXPR), 1, "{expression}");
    }
}

#[test]
fn constructor_type_arguments_in_statement_position() {
    let (_, errors) = parse("class T { void f() { G<String> g = new <Integer>G<String>(1, \"s\"); var h = new <String>G<String>(\"a\", \"b\"); } }");
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn array_dimensions_after_the_parameter_list() {
    for member in [
        "static int[] arrf()[] { return new int[1][1]; }",
        "int f()[] { return null; }",
        "int f()[][] { return null; }",
        "int f(int a)[] throws Exception { return null; }",
        "abstract String[] f()[];",
        "int f() @N [] { return null; }",
    ] {
        let source = format!("class T {{ @interface N {{}} {member} }}");
        let (root, errors) = parse(&source);
        assert!(errors.is_empty(), "{member}\n{errors:?}");
        assert_eq!(count(&root, SyntaxKind::METHOD_DECL), 1, "{member}");
    }
}

#[test]
fn array_dimensions_after_the_parameter_list_in_interfaces() {
    let (root, errors) = parse("interface I { int[] f()[]; default int g()[] { return null; } }");
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count(&root, SyntaxKind::METHOD_DECL), 2);
}

#[test]
fn malformed_neighbours_still_report_errors() {
    for source in [
        "class T { Object o = new <Integer> (1); }",
        "class T { Object o = new <>G(); }",
        "class T { int f()[ { return null; } }",
    ] {
        let (_, errors) = parse(source);
        assert!(!errors.is_empty(), "{source} should be an error");
    }
}
