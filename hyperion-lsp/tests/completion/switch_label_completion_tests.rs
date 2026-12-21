// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Completion in the `case` labels of a switch over an enum. A label names a constant of
//! the selector's type by its simple name (JLS 14.11.1), so the constants are what is
//! offered there, in declaration order and without the ones the switch already handles.

use crate::lsp_test_framework::LspTest;

const COLOR: &str = "package app;\npublic enum Color { RED, GREEN, BLUE }\n";

/// The labels offered at `<cur>` in a method body of `app.Test`, next to `app.Color`.
fn labels_in_body(members: &str, body: &str) -> Vec<String> {
    let mut test = LspTest::new();
    test.add_file("app/Color.java", COLOR);
    test.add_file(
        "app/Test.java",
        &format!(
            "package app;\npublic class Test {{\n{members}\n    int m(Color c, String s) {{\n{body}\n        return 0;\n    }}\n}}\n"
        ),
    );
    let result = test.completion("app/Test.java", "<cur>");
    assert!(result.is_ok(), "Completion failed: {:?}", result.err());
    result.unwrap().into_iter().map(|item| item.label).collect()
}

#[test]
fn an_empty_case_label_offers_every_constant_in_declaration_order() {
    let labels = labels_in_body(
        "",
        "        switch (c) {\n            case <cur>\n        }",
    );
    assert_eq!(labels, ["RED", "GREEN", "BLUE"]);
}

#[test]
fn a_started_case_label_offers_the_matching_constants() {
    let labels = labels_in_body(
        "",
        "        switch (c) {\n            case R<cur>\n        }",
    );
    assert_eq!(labels, ["RED"]);
}

#[test]
fn constants_the_switch_already_handles_are_left_out() {
    let labels = labels_in_body(
        "",
        "        switch (c) {\n            case RED:\n                break;\n            case <cur>\n        }",
    );
    assert_eq!(labels, ["GREEN", "BLUE"]);
}

#[test]
fn a_label_list_continues_with_the_remaining_constants() {
    let labels = labels_in_body(
        "",
        "        switch (c) {\n            case RED, <cur>\n        }",
    );
    assert_eq!(labels, ["GREEN", "BLUE"]);
}

#[test]
fn arrow_cases_of_a_switch_expression_offer_constants() {
    let labels = labels_in_body(
        "",
        "        int x = switch (c) {\n            case RED -> 1;\n            case G<cur>\n        };",
    );
    assert_eq!(labels, ["GREEN"]);
}

#[test]
fn a_selector_that_is_a_call_or_a_field_is_typed_too() {
    let members = "    Color field;\n    Color pick() { return Color.RED; }";
    let from_call = labels_in_body(
        members,
        "        switch (pick()) {\n            case <cur>\n        }",
    );
    assert_eq!(from_call, ["RED", "GREEN", "BLUE"]);
    let from_field = labels_in_body(
        members,
        "        switch (this.field) {\n            case <cur>\n        }",
    );
    assert_eq!(from_field, ["RED", "GREEN", "BLUE"]);
}

/// A member enum of the enclosing class is in scope by its simple name and hides every
/// other type called `State`, of which the JDK has several (JLS 6.4.1).
#[test]
fn a_member_enum_of_the_enclosing_class_is_the_selector_type() {
    let members = "    enum State { NEW, RUNNING, DONE; boolean isTerminal() { return this == DONE; } }\n    State state;";
    let labels = labels_in_body(
        members,
        "        switch (state) {\n            case <cur>\n        }",
    );
    assert_eq!(labels, ["NEW", "RUNNING", "DONE"]);

    let members_after_dot = labels_in_body(members, "        state.<cur>");
    assert!(
        members_after_dot.iter().any(|label| label == "isTerminal"),
        "`state.` should offer the member enum's own method. Got: {members_after_dot:?}"
    );
}

#[test]
fn a_jdk_enum_selector_offers_its_constants() {
    let mut test = LspTest::new();
    test.add_file(
        "app/Test.java",
        "package app;\nimport java.util.concurrent.TimeUnit;\npublic class Test {\n    void m(TimeUnit unit) {\n        switch (unit) {\n            case SEC<cur>\n        }\n    }\n}\n",
    );
    let result = test.completion("app/Test.java", "<cur>");
    assert!(result.is_ok(), "Completion failed: {:?}", result.err());
    let labels: Vec<String> = result.unwrap().into_iter().map(|item| item.label).collect();
    assert_eq!(labels, ["SECONDS"]);
}

/// Only the label takes a constant. The body of a case, and the labels of a switch over
/// something that is not an enum, keep the general completion list.
#[test]
fn case_bodies_and_other_switches_keep_general_completion() {
    let body = labels_in_body(
        "",
        "        switch (c) {\n            case RED:\n                <cur>\n        }",
    );
    assert!(
        body.iter().any(|label| label == "c") && !body.iter().any(|label| label == "GREEN"),
        "A case body completes like any statement. Got: {body:?}"
    );

    let on_string = labels_in_body(
        "",
        "        switch (s) {\n            case <cur>\n        }",
    );
    assert!(
        on_string.iter().any(|label| label == "s") && !on_string.iter().any(|label| label == "RED"),
        "A switch over a String has no constants to offer. Got: {on_string:?}"
    );
}
