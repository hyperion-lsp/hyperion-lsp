// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definition of companion constants and of members reached through the
//! implicit receiver of `with` / `apply` / `run` (Kotlin spec, "Receivers").

use crate::lsp_test_framework::{goto_response_to_locations, LspTest};

const SOURCE: &str = r#"class Svc {
    var level = 0
    companion object {
        const val TAG = "svc"
        val plain = 1
    }
}
object Reg { const val K = 1 }
fun main() {
    val s = Svc()
    println(Svc.<|tag>TAG)
    println(Svc.<|plain>plain)
    println(Reg.<|k>K)
    with(s) { println(<|with>level) }
    s.apply { <|apply>level = 2 }
    s.run { <|run>level }
    s.let { it.<|let>level }
}
"#;

fn definition_line(marker: &str) -> Vec<u32> {
    let mut test = LspTest::new();
    test.add_file("Main.kt", SOURCE);
    goto_response_to_locations(test.goto_definition("Main.kt", marker).expect("definition"))
        .iter()
        .map(|location| location.range.start.line)
        .collect()
}

#[test]
fn companion_const_resolves_through_the_class_name() {
    assert_eq!(definition_line("<|tag>"), vec![3]);
}

#[test]
fn companion_val_and_object_const_still_resolve() {
    assert_eq!(definition_line("<|plain>"), vec![4]);
    assert_eq!(definition_line("<|k>"), vec![7]);
}

#[test]
fn member_through_with_receiver() {
    assert_eq!(definition_line("<|with>"), vec![1]);
}

#[test]
fn member_through_apply_receiver() {
    assert_eq!(definition_line("<|apply>"), vec![1]);
}

#[test]
fn member_through_run_receiver() {
    assert_eq!(definition_line("<|run>"), vec![1]);
}

#[test]
fn member_through_let_parameter_keeps_working() {
    assert_eq!(definition_line("<|let>"), vec![1]);
}

#[test]
fn a_local_variable_still_wins_over_the_receiver_member() {
    let source = "class Svc { var level = 0 }\nfun main() {\n    val s = Svc()\n    val level = 5\n    with(s) { println(<|x>level) }\n}\n";
    let mut test = LspTest::new();
    test.add_file("Main.kt", source);
    let lines: Vec<u32> =
        goto_response_to_locations(test.goto_definition("Main.kt", "<|x>").expect("definition"))
            .iter()
            .map(|location| location.range.start.line)
            .collect();
    assert_eq!(lines, vec![3]);
}

#[test]
fn function_through_a_receiver_and_a_member_of_another_value_after_a_dot() {
    let source = "class Svc {\n    fun ping() {}\n    var level = 0\n}\nclass Other { var level = 1 }\nfun main() {\n    val s = Svc()\n    val o = Other()\n    with(s) {\n        <|call>ping()\n        o.<|dot>level\n    }\n}\n";
    let mut test = LspTest::new();
    test.add_file("Main.kt", source);
    let line = |test: &mut LspTest, marker: &str| {
        goto_response_to_locations(test.goto_definition("Main.kt", marker).expect("definition"))
            .iter()
            .map(|location| location.range.start.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(line(&mut test, "<|call>"), vec![1]);
    // After a dot the name belongs to `o`, not to the receiver of `with`.
    assert_eq!(line(&mut test, "<|dot>"), vec![4]);
}
