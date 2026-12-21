// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! A parenthesized expression is not a cast. JLS §15.16 lets a cast to a
//! reference type be followed only by a UnaryExpressionNotPlusMinus, so
//! `(a) + 1` and `(a ^ b) - 1` are binary expressions; only a cast to a
//! primitive type may take a signed operand (`(int) -x`).

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse_body(statements: &str) -> (SyntaxNode, Vec<String>) {
    let source = format!(
        "class T {{ int a, b; boolean c; long l; Object o; int[] arr;\n void f() {{ {statements} }}\n}}"
    );
    let tokens = Lexer::new(&source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

fn casts(root: &SyntaxNode) -> usize {
    root.descendants()
        .filter(|n| n.kind() == SyntaxKind::CAST_EXPR)
        .count()
}

fn assert_no_cast(statements: &str) {
    let (root, errors) = parse_body(statements);
    assert!(errors.is_empty(), "{statements}\n{errors:?}");
    assert_eq!(casts(&root), 0, "{statements} contains no cast");
}

fn assert_casts(statements: &str, expected: usize) {
    let (root, errors) = parse_body(statements);
    assert!(errors.is_empty(), "{statements}\n{errors:?}");
    assert_eq!(casts(&root), expected, "{statements}");
}

#[test]
fn parenthesized_bitwise_operands_are_not_casts() {
    assert_no_cast("int x = (a ^ b) + 1;");
    assert_no_cast("int x = (a | b) - 1;");
    assert_no_cast("int x = (a & b) + 1;");
    assert_no_cast("long x = (l ^ (l >>> 32)) + 1;");
}

#[test]
fn parenthesized_conditional_and_comparison_operands_are_not_casts() {
    assert_no_cast("int x = (a < b ? 1 : 2) + 1;");
    assert_no_cast("int x = (c ? a : b) - 1;");
    assert_no_cast("int x = (a > b ? 1 : 0) + 1;");
    assert_no_cast("int x = (a >= b ? 1 : 0) - 1;");
    assert_no_cast("boolean x = (a < b) == c;");
    assert_no_cast("int x = (a < b) ? 1 : 0;");
}

#[test]
fn parenthesized_name_before_sign_is_a_binary_expression() {
    assert_no_cast("int x = (b) + 1;");
    assert_no_cast("int x = (b) - 1;");
    assert_no_cast("int x = (a.b) + 1;");
    assert_no_cast("int x = (a % b) + 1;");
    assert_no_cast("int x = (a * b) + 1;");
    assert_no_cast("int x = (a << 1) + 1;");
}

#[test]
fn hash_code_idiom_keeps_its_primitive_casts() {
    assert_casts("int h = (int) (l ^ (l >>> 32)) + 1;", 1);
    assert_casts("int h = (int)(l ^ (l >>> 32)) + (int)(l ^ (l >>> 32));", 2);
    assert_casts("int h = (int)(a + b) + (int)(b + a);", 2);
    assert_casts("int h = (int)(a) + (int)(b);", 2);
}

#[test]
fn primitive_casts_take_signed_operands() {
    assert_casts("int x = (int) -a;", 1);
    assert_casts("int x = (int) +a;", 1);
    assert_casts("long x = (long) ++a;", 1);
    assert_casts("int x = (@Deprecated int) -a;", 1);
}

#[test]
fn reference_casts_still_parse_as_casts() {
    assert_casts("String s = (String) o;", 1);
    assert_casts("java.util.List<String> s = (java.util.List<String>) o;", 1);
    assert_casts("Object x = (java.util.List<? extends Number>) o;", 1);
    assert_casts(
        "Object x = (java.util.Map<String, java.util.List<String>>) o;",
        1,
    );
    assert_casts("Object x = (java.util.Map.Entry<String, ?>[]) o;", 1);
    assert_casts("Object x = (int[]) o;", 1);
    assert_casts("Object x = (Runnable & java.io.Serializable) () -> {};", 1);
    assert_casts("Object x = (@Deprecated String) o;", 1);
    assert_casts("Object x = (String) -a;", 0);
    assert_casts("Object x = (String) (o);", 1);
    assert_casts("Object x = (String) !c;", 1);
    assert_casts("Object x = (Object) new Object();", 1);
}

#[test]
fn malformed_parenthesized_forms_still_report_errors() {
    for statements in ["int x = (a ^ ) + 1;", "Object x = (List<) o;"] {
        let (_, errors) = parse_body(statements);
        assert!(!errors.is_empty(), "{statements} should be an error");
    }
}
