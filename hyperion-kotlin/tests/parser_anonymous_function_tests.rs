// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Anonymous function expressions (`fun(x: Int): Int { .. }`). Valid forms parse
//! without errors, the tree stays lossless, and malformed neighbours still
//! terminate with an error.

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
fn anonymous_function_with_block_body() {
    assert_parses_cleanly("val f = fun(x: Int): Int { return x }\n");
}

#[test]
fn anonymous_function_with_expression_body() {
    assert_parses_cleanly("val g = fun(x: Int) = x + 1\n");
}

#[test]
fn anonymous_function_as_call_argument() {
    assert_parses_cleanly("fun t() {\n    listOf(1).map(fun(v: Int): Int { return v * 2 })\n}\n");
}

#[test]
fn anonymous_function_without_parameters_or_return_type() {
    assert_parses_cleanly("val h = fun() { println(1) }\n");
}

#[test]
fn anonymous_function_with_receiver() {
    assert_parses_cleanly("val r = fun String.(n: Int): String = repeat(n)\n");
}

#[test]
fn anonymous_function_invoked_immediately_and_followed_by_a_statement() {
    assert_parses_cleanly("fun t() {\n    val x = (fun(a: Int) = a)(1)\n    val y = 2\n}\n");
}

#[test]
fn named_local_function_after_an_anonymous_one_still_parses() {
    assert_parses_cleanly("fun t() {\n    val f = fun(a: Int) = a\n    fun local(b: Int) = b\n}\n");
}

#[test]
fn unfinished_anonymous_function_terminates_with_an_error() {
    assert_fails_cleanly("val f = fun(");
    assert_fails_cleanly("val f = fun(x: Int");
    assert_fails_cleanly("val f = fun(x: Int): ");
    assert_fails_cleanly("fun t() { run(fun( }\n");
}
