// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definitely non-null types (`T & Any`). Valid forms parse without errors, the
//! tree stays lossless, and malformed neighbours still terminate with an error.

use hyperion_kotlin::lexer::Lexer;
use hyperion_kotlin::parser::Parser;
use hyperion_kotlin::SyntaxNode;
use std::sync::mpsc;
use std::time::Duration;

struct Outcome {
    errors: Vec<String>,
    text: String,
}

/// Parses on a worker thread so a parser that loops fails the test instead of hanging it.
fn parse(source: &str) -> Outcome {
    let owned = source.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let tokens = Lexer::new(&owned).collect();
        let (green, errors) = Parser::parse(tokens);
        let _ = tx.send(Outcome {
            errors: errors.iter().map(|e| format!("{e:?}")).collect(),
            text: SyntaxNode::new_root(green).text().to_string(),
        });
    });
    rx.recv_timeout(Duration::from_millis(500))
        .unwrap_or_else(|_| panic!("parser did not terminate on {source:?}"))
}

fn assert_parses_cleanly(source: &str) {
    let outcome = parse(source);
    assert!(
        outcome.errors.is_empty(),
        "unexpected errors for {source:?}: {:#?}",
        outcome.errors
    );
    assert_eq!(outcome.text, source, "tree is not lossless");
}

fn assert_fails_cleanly(source: &str) {
    let outcome = parse(source);
    assert!(
        !outcome.errors.is_empty(),
        "expected an error for {source:?}"
    );
    assert_eq!(outcome.text, source, "tree is not lossless");
}

#[test]
fn definitely_non_null_type_argument() {
    assert_parses_cleanly("class A<T> { fun nonNull(): JsonAdapter<T & Any> = this }\n");
}

#[test]
fn definitely_non_null_parameter_and_return_types() {
    assert_parses_cleanly("fun <X> id(x: X & Any): X & Any = x\n");
}

#[test]
fn definitely_non_null_with_nullable_neighbours() {
    assert_parses_cleanly("fun <T> f(a: T & Any, b: List<T & Any>?, c: T?): T & Any = a\n");
}

#[test]
fn intersection_ampersands_in_expressions_are_untouched() {
    assert_parses_cleanly("fun f(a: Boolean, b: Boolean) = a && b\n");
}

#[test]
fn dangling_ampersand_in_a_type_terminates_with_an_error() {
    assert_fails_cleanly("fun <T> f(x: T &");
    assert_fails_cleanly("class A<T> { val x: T & }\n");
    assert_fails_cleanly("val v: List<T & > = x\n");
}
