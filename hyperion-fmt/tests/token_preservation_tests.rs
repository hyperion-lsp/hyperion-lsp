// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Formatting must not change the token sequence of a file, and formatting the
//! output again must change nothing.
//!
//! Tokens are compared with the parser's own lexer, ignoring whitespace. Comments
//! are compared by their words, because the formatter may re-indent a block comment.

use hyperion_fmt::{format_source, FormatConfig};
use hyperion_parser::syntax::SyntaxKind;
use hyperion_parser::Lexer;

fn tokens(source: &str) -> Vec<String> {
    Lexer::new(source)
        .filter(|(kind, _, _)| *kind != SyntaxKind::WHITESPACE)
        .map(|(kind, text, _)| match kind {
            SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT | SyntaxKind::DOC_COMMENT => {
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            }
            _ => text.to_string(),
        })
        .collect()
}

/// Returns a description of what went wrong, or `None` when the snippet is fine.
fn check(source: &str) -> Option<String> {
    let config = FormatConfig::default();
    let once = match format_source(source, &config) {
        Ok(text) => text,
        Err(error) => return Some(format!("does not format: {error:?}")),
    };
    if tokens(source) != tokens(&once) {
        return Some(format!("token sequence changed:\n{once}"));
    }
    match format_source(&once, &config) {
        Ok(twice) if twice == once => None,
        Ok(twice) => Some(format!(
            "not idempotent:\n--- first\n{once}\n--- second\n{twice}"
        )),
        Err(error) => Some(format!("output does not format again: {error:?}\n{once}")),
    }
}

fn assert_all_preserved(snippets: &[(&str, &str)]) {
    let failures: Vec<String> = snippets
        .iter()
        .filter_map(|(name, source)| check(source).map(|problem| format!("[{name}] {problem}")))
        .collect();
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

/// Pattern matching and arrow switches (JLS §14.11, §14.30, §15.20.2).
const PATTERN_SNIPPETS: &[(&str, &str)] = &[
        (
            "arrow switch statement",
            "class A { void a(int x) { switch (x) { case 1 -> System.out.println(1); case 2, 3 -> { System.out.println(2); } default -> System.out.println(0); } } }",
        ),
        (
            "arrow switch expression",
            "class A { String a(int x) { return switch (x) { case 1 -> \"a\"; default -> \"b\"; }; } }",
        ),
        (
            "old switch",
            "class A { void a(int x) { switch (x) { case 1: break; case 2: case 3: x++; break; default: break; } } }",
        ),
        (
            "type patterns in switch",
            "class A { void a(Object o) { switch (o) { case String t -> System.out.println(t); case Integer i when i > 3 -> System.out.println(i); case null, default -> System.out.println(); } } }",
        ),
        (
            "unnamed patterns",
            "class A { void a(Object o) { switch (o) { case String _, Long _ -> System.out.println(); default -> {} } } }",
        ),
        (
            "record patterns",
            "class A { record P(int x, int y) {} String a(Object o) { return switch (o) { case P(int a, int b) -> \"p\"; case P(var a, var b) when a > b -> \"q\"; default -> \"x\"; }; } }",
        ),
        (
            "instanceof patterns",
            "class A { void f(Object o) { if (o instanceof String s) {} if (o instanceof java.util.List<?> l) {} if (o instanceof String[] arr) {} if (o instanceof java.util.Map.Entry<?, ?> e) {} if (o instanceof P(int a, int b)) {} } }",
        ),
        (
            "instanceof without binding",
            "class A { boolean f(Object o) { return o instanceof String && o instanceof Comparable<?>; } }",
        ),
];

/// `Outer.this` and `Outer.super` (JLS §15.8.4, §15.12.1).
const QUALIFIED_RECEIVER_SNIPPETS: &[(&str, &str)] = &[
        (
            "Outer.this",
            "class A { class Inner { void f() { Object o = A.this; Runnable r = () -> A.this.g(); } } void g() {} }",
        ),
        (
            "Outer.super",
            "interface I { default String name() { return \"i\"; } } class A implements I { public String name() { return I.super.name() + \"a\"; } }",
        ),
];

/// Line breaks that the source already has inside an expression.
const LINE_BREAK_SNIPPETS: &[(&str, &str)] = &[
    (
        "comparison chain broken in the source",
        "class A {\n    boolean fits(T type) {\n        return type == T.RETURN\n                || type == T.THROW\n                || type == T.BREAK;\n    }\n}\n",
    ),
    (
        "long comparison chain broken in the source",
        "class A {\n    boolean f(T type) {\n        return type == T.RETURN\n                || type == T.THROW\n                || type == T.BREAK\n                || type == T.CONTINUE\n                || type == T.CONTINUE\n                || type == T.CONTINUE;\n    }\n}\n",
    ),
    (
        "field access operands",
        "class A {\n    boolean f() {\n        return this.alpha != other.alpha\n                && this.beta.gamma == other.beta.gamma\n                && Outer.Inner.CONSTANT != null;\n    }\n}\n",
    ),
];

/// Constructs where a space is the only thing between two tokens.
const SPACING_SNIPPETS: &[(&str, &str)] = &[
        (
            "annotations before types",
            "class A { void f() { java.util.List<@Nullable String> ls = null; java.util.Map<String, @Nullable java.util.List<@Nullable String>> m = null; @Nullable String ns = null; } }",
        ),
        (
            "final and annotated lambda parameters",
            "class A { void f() { BiFunction<Integer, Integer, Integer> bf = (final Integer a, final Integer b) -> a + b; BiFunction<Integer, Integer, Integer> bf2 = (@Nullable Integer a, @Deprecated Integer b) -> a + b; } }",
        ),
        (
            "final locals and parameters",
            "class A {\n void f(final int p, final String... rest) {\n final var q = 1;\n final int[] r = {1};\n for (final String s : rest) {}\n try { } catch (final RuntimeException ex) { }\n try (final java.io.StringReader sr = new java.io.StringReader(\"\")) { }\n }\n}",
        ),
        (
            "do while without block",
            "class A { void f() { int i = 3; do i--; while (i > 0); label: do i++; while (i < 9); } }",
        ),
        (
            "do while with block",
            "class A { void f() { int i = 3; do { i--; } while (i > 0); } }",
        ),
        (
            "brace-less statements",
            "class A { void f(int i) { while (i < 3) i++; if (i > 3) i--; else i++; for (int k = 0; k < 3; k++) i++; } }",
        ),
        (
            "multi-variable fields",
            "class A { static final int A = 1, B = 2; int x, y = 3, z; }",
        ),
        (
            "multi-variable locals",
            "class A { void f() { int a = 1, b = 2, c; } }",
        ),
        (
            "anonymous classes",
            "class A { Runnable r = new Runnable() { @Override public void run() { } }; Object o = new Object() { @Override public String toString() { return \"x\"; } int n; }; }",
        ),
        (
            "enum bodies",
            "enum E { A { @Override void g() {} }, B { void g() {} }, C(1) { @Override void g() {} }; E() {} E(int n) {} void g() {} }",
        ),
        (
            "annotated enum constants",
            "enum E { @Deprecated A, @SuppressWarnings(\"x\") B }",
        ),
];

#[test]
fn patterns_and_arrow_switches_keep_tokens() {
    assert_all_preserved(PATTERN_SNIPPETS);
}

#[test]
fn qualified_this_and_super_keep_tokens() {
    assert_all_preserved(QUALIFIED_RECEIVER_SNIPPETS);
}

#[test]
fn mandatory_spaces_survive_formatting() {
    assert_all_preserved(SPACING_SNIPPETS);
}

#[test]
fn line_breaks_in_the_source_do_not_add_blank_lines() {
    assert_all_preserved(LINE_BREAK_SNIPPETS);
}

#[test]
fn formatting_keeps_tokens_and_is_idempotent() {
    let all: Vec<(&str, &str)> = [
        PATTERN_SNIPPETS,
        QUALIFIED_RECEIVER_SNIPPETS,
        SPACING_SNIPPETS,
        LINE_BREAK_SNIPPETS,
    ]
    .into_iter()
    .flatten()
    .copied()
    .collect();
    assert_all_preserved(&all);
}

#[test]
fn enum_punctuation_and_constructor_wrapping_are_stable() {
    assert_all_preserved(&[
        ("trailing comma", "enum E { A, B, }"),
        ("constant separator", "enum E { A, B,; int x; }"),
        ("constructor assignment", "class C { void f() { LicenseHeaderConfig config = new LicenseHeaderConfig(LicenseHeaderStep.headerDelimiter(licenseHeader, delimiter)); } }"),
    ]);
}
