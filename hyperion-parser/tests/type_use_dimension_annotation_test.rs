// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Type annotations on array dimensions, on varargs and inside qualified
//! names (JLS §9.7.4, §10.2): `int @N [] a`, `String @N ... rest`,
//! `java.util.@N List<String>`.

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse(source: &str) -> (SyntaxNode, Vec<String>) {
    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(
        root.text().to_string(),
        source,
        "the tree must stay lossless"
    );
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

fn count(root: &SyntaxNode, kind: SyntaxKind) -> usize {
    root.descendants().filter(|n| n.kind() == kind).count()
}

fn assert_clean(source: &str) -> SyntaxNode {
    let (root, errors) = parse(source);
    assert!(errors.is_empty(), "{source}\nunexpected errors: {errors:?}");
    root
}

const PRELUDE: &str = "import java.util.*;\nclass T { @interface N {}\n";

fn in_class(member: &str) -> String {
    format!("{PRELUDE}{member}\n}}")
}

#[test]
fn annotated_array_dimension_in_parameter() {
    let root = assert_clean(&in_class("static void c(int @N [] a) {}"));
    assert_eq!(count(&root, SyntaxKind::ARRAY_TYPE), 1);
    assert_eq!(count(&root, SyntaxKind::PARAM), 1);
}

#[test]
fn annotated_array_dimensions_on_class_type_and_multiple_dimensions() {
    assert_clean(&in_class(
        "static void c(String @N [] a, String @N [] @N [] b) {}",
    ));
    assert_clean(&in_class("static void c(@N String @N [][] a) {}"));
}

#[test]
fn annotated_varargs() {
    let root = assert_clean(&in_class(
        "static int b(String @N ... rest) { return rest.length; }",
    ));
    assert_eq!(count(&root, SyntaxKind::PARAM), 1);
    assert_clean(&in_class("static void b(Class<?> @N... types) {}"));
    assert_clean(&in_class("static void b(final @N String @N ... rest) {}"));
}

#[test]
fn annotated_array_dimension_on_field() {
    let root = assert_clean(&in_class("int @N [] fld;"));
    assert_eq!(count(&root, SyntaxKind::FIELD_DECL), 1);
    assert_clean(&in_class("private transient volatile T @N [] interfaces;"));
    assert_clean(&in_class("java.util.List<String> @N [] lists;"));
}

#[test]
fn annotated_array_dimension_on_method_return_type() {
    let root = assert_clean(&in_class("static int @N [] e() { return null; }"));
    assert_eq!(count(&root, SyntaxKind::METHOD_DECL), 1);
}

#[test]
fn annotated_array_dimension_in_local_variable() {
    assert_clean(&in_class(
        "static void c() { int @N [] x = new int @N [2]; }",
    ));
    assert_clean(&in_class("static void c() { String @N [][] y = null; }"));
    assert_clean(&in_class("static void c() { final int @N [] x = null; }"));
    assert_clean(&in_class(
        "static void c() { List<String> @N [] x = null; }",
    ));
}

#[test]
fn annotated_array_creation_dimensions() {
    assert_clean(&in_class("static void c() { Object o = new int @N [2]; }"));
    assert_clean(&in_class(
        "static void c() { Object o = new int @N [2] @N [3]; }",
    ));
    assert_clean(&in_class(
        "static void c() { Object o = new String @N [] { \"a\" }; }",
    ));
    assert_clean(&in_class(
        "static void c() { Object o = new int @N [] @N [] {}; }",
    ));
}

#[test]
fn annotated_array_dimension_in_other_type_positions() {
    assert_clean(&in_class(
        "static void c(Object o) { for (String @N [] s : new String[0][0]) {} }",
    ));
    assert_clean(&in_class(
        "static void c(Object o) { boolean b = o instanceof String @N []; }",
    ));
    assert_clean(&in_class(
        "static void c(Object o) { Object x = (String @N []) o; }",
    ));
    assert_clean(&in_class(
        "static void c() { List<String @N []> l = null; }",
    ));
    assert_clean(&in_class(
        "static void c() { java.util.function.IntFunction<int[]> f = int @N []::new; }",
    ));
}

#[test]
fn annotation_with_arguments_before_dimension() {
    assert_clean(&in_class(
        "static void c(int @N(1) [] a, int @N(x = 1) ... b) {}",
    ));
}

#[test]
fn annotated_qualified_type_name() {
    let root = assert_clean(&in_class(
        "static String d(java.util.@N List<String> l) { return null; }",
    ));
    assert_eq!(count(&root, SyntaxKind::ANNOTATION), 1);
    assert_clean(&in_class("java.util.@N List<String> f;"));
    assert_clean(&in_class(
        "static void c() { java.util.@N List<String> l = null; }",
    ));
    assert_clean(&in_class(
        "static void c() { java.util.@N ArrayList<String> l = new java.util.@N ArrayList<>(); }",
    ));
    assert_clean(&in_class(
        "static void c() { java.util.@N List<String> @N [] l = null; }",
    ));
}

#[test]
fn annotated_qualified_type_name_stays_one_qualified_name() {
    let root = assert_clean(&in_class("java.util.@N List<String> f;"));
    let ty = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::CLASS_TYPE)
        .expect("class type");
    assert_eq!(
        ty.text().to_string().trim_end(),
        "java.util.@N List<String>"
    );
}

#[test]
fn unannotated_forms_still_parse() {
    assert_clean(&in_class("static void c(int[] a, String... b, List<String>[] c) { int[] x = new int[2]; int y = x[0]; x[0] = 1; }"));
}

#[test]
fn malformed_neighbours_still_report_errors_and_round_trip() {
    for member in [
        "static void c(int @ [] a) {}",
        "static void c(int @N [ a) {}",
        "static void c(int @N ... ) {}",
        "static void c(int @N 1) {}",
        "static void c() { int @N x = 1; }",
        "java.util.@ f;",
    ] {
        let (_, errors) = parse(&in_class(member));
        assert!(!errors.is_empty(), "{member} should still be an error");
    }
}
