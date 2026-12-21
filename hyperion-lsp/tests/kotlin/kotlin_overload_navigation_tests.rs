// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definition and hover on a call to an overloaded Kotlin function. The
//! overload is chosen by arity, named arguments and defaults first, then by
//! the types of literal and inferable arguments. Where that does not decide,
//! definition lists every candidate and hover stays silent.

use crate::lsp_test_framework::{hover_to_text, LspTest};

const SOURCE: &str = r#"fun greet(name: String): String = "hi $name"
fun greet(name: String, times: Int): String = name.repeat(times)
fun show(x: Int) = "i"
fun show(x: String) = "s"
fun conf(a: Int, b: Int = 0) = a + b
fun conf(a: String) = a
class Svc {
    fun run(x: Int): Int = x
    fun run(x: String): String = x
    fun run(x: Int, y: Int): Int = x + y
}
class Other {
    fun run(x: Int, y: Int, z: Int): Int = x
}
fun main(unknown: Any) {
    val s = Svc()
    <|g1>greet("x")
    <|g2>greet("x", 2)
    <|s1>show(1)
    <|s2>show("a")
    s.<|r1>run(1)
    s.<|r2>run("a")
    s.<|r3>run(1, 2)
    <|c1>conf(1)
    <|c2>conf("x")
    <|n1>greet(name = "x", times = 2)
    <|u1>show(unknown)
    s.<|u2>run(unknown)
}
"#;

fn project() -> LspTest {
    let mut test = LspTest::new();
    test.add_file("Main.kt", SOURCE);
    test
}

fn lines(test: &mut LspTest, marker: &str) -> Vec<u32> {
    let mut found: Vec<u32> = test
        .goto_definition_all("Main.kt", marker)
        .expect("definition")
        .iter()
        .map(|location| location.range.start.line)
        .collect();
    found.sort_unstable();
    found
}

#[test]
fn top_level_overloads_are_chosen_by_argument_count() {
    let mut test = project();
    assert_eq!(lines(&mut test, "<|g1>"), vec![0]);
    assert_eq!(lines(&mut test, "<|g2>"), vec![1]);
}

#[test]
fn top_level_overloads_are_chosen_by_literal_type() {
    let mut test = project();
    assert_eq!(lines(&mut test, "<|s1>"), vec![2]);
    assert_eq!(lines(&mut test, "<|s2>"), vec![3]);
}

#[test]
fn member_overloads_are_chosen_by_count_and_type() {
    let mut test = project();
    assert_eq!(lines(&mut test, "<|r1>"), vec![7]);
    assert_eq!(lines(&mut test, "<|r2>"), vec![8]);
    assert_eq!(lines(&mut test, "<|r3>"), vec![9]);
}

#[test]
fn a_same_named_member_of_another_class_is_not_a_candidate() {
    let mut test = project();
    assert!(!lines(&mut test, "<|u2>").contains(&12));
}

#[test]
fn default_parameters_and_named_arguments_count() {
    let mut test = project();
    assert_eq!(lines(&mut test, "<|c1>"), vec![4]);
    assert_eq!(lines(&mut test, "<|c2>"), vec![5]);
    assert_eq!(lines(&mut test, "<|n1>"), vec![1]);
}

#[test]
fn undecidable_call_lists_every_candidate_that_fits() {
    let mut test = project();
    assert_eq!(lines(&mut test, "<|u1>"), vec![2, 3]);
    assert_eq!(lines(&mut test, "<|u2>"), vec![7, 8]);
}

#[test]
fn hover_shows_the_chosen_overload() {
    let mut test = project();
    let mut text = |marker: &str| {
        test.hover("Main.kt", marker)
            .expect("hover request")
            .map(|hover| hover_to_text(&hover))
            .unwrap_or_default()
    };
    let run = text("<|r2>");
    assert!(run.contains("fun run(x: String): String"), "{run}");
    let greet = text("<|g2>");
    assert!(greet.contains("greet(name: String, times: Int)"), "{greet}");
    assert!(!greet.contains("Local function"), "{greet}");
    assert!(
        text("<|u1>").is_empty(),
        "undecidable overloads must not be guessed"
    );
}

#[test]
fn hover_on_a_call_to_a_same_file_function_shows_its_signature() {
    let mut test = LspTest::new();
    test.add_file(
        "Main.kt",
        "fun helper(a: Int, b: String = \"\"): Int = a\n\nfun main() {\n    fun inner(c: Int) = c\n    <|h>helper(1)\n    <|i>inner(2)\n}\n",
    );
    let mut text = |marker: &str| {
        let hover = test
            .hover("Main.kt", marker)
            .expect("hover")
            .expect("hover result");
        hover_to_text(&hover)
    };
    let helper = text("<|h>");
    assert!(
        helper.contains("fun helper(a: Int, b: String = \"\"): Int"),
        "{helper}"
    );
    assert!(!helper.contains("Local function"), "{helper}");
    let inner = text("<|i>");
    assert!(inner.contains("fun inner(c: Int)"), "{inner}");
    assert!(inner.contains("Local function"), "{inner}");
}

#[test]
fn definition_on_an_overload_declaration_stays_on_that_declaration() {
    let mut test = LspTest::new();
    test.add_file(
        "Main.kt",
        "class C {\n fun <first>read(n: Int) = n\n fun <second>read(s: String) = s\n}",
    );
    assert_eq!(lines(&mut test, "<first>"), [1]);
    assert_eq!(lines(&mut test, "<second>"), [2]);
}
