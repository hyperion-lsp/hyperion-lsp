// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Call hierarchy on the members of a record, which is a type declaration
//! like a class (JLS §8.10).

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::Position;

fn position_of(source: &str, needle: &str) -> Position {
    let offset = source.find(needle).expect("fixture marker");
    let prefix = &source[..offset];
    Position::new(
        prefix.bytes().filter(|byte| *byte == b'\n').count() as u32,
        prefix
            .rsplit_once('\n')
            .map_or(prefix, |(_, line)| line)
            .len() as u32,
    )
}

const CIRCLE: &str = r"
package com.example;

public record Circle(double radius) {
    public double diameter() {
        return radius * 2;
    }

    public double describe() {
        return diameter();
    }
}
";

const USE: &str = r"
package com.example;

public class Use {
    double run(Circle c) {
        return c.diameter();
    }
}
";

#[test]
fn prepare_on_a_record_method_returns_the_method() {
    let mut test = LspTest::new();
    test.add_file("com/example/Circle.java", CIRCLE);

    let items = test
        .prepare_call_hierarchy(
            "com/example/Circle.java",
            position_of(CIRCLE, "diameter() {"),
        )
        .expect("prepare request")
        .expect("an item for the record method");

    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "diameter");
    assert_eq!(items[0].detail.as_deref(), Some("Circle"));
}

#[test]
fn incoming_calls_to_a_record_method_list_its_callers() {
    let mut test = LspTest::new();
    test.add_file("com/example/Circle.java", CIRCLE);
    test.add_file("com/example/Use.java", USE);

    let items = test
        .prepare_call_hierarchy(
            "com/example/Circle.java",
            position_of(CIRCLE, "diameter() {"),
        )
        .expect("prepare request")
        .expect("an item for the record method");
    let incoming = test
        .incoming_calls(items[0].clone())
        .expect("incoming request")
        .unwrap_or_default();

    let mut callers = incoming
        .iter()
        .map(|call| call.from.name.clone())
        .collect::<Vec<_>>();
    callers.sort();
    assert_eq!(callers, ["describe", "run"]);
}

#[test]
fn outgoing_calls_from_a_record_method_list_its_callees() {
    let mut test = LspTest::new();
    test.add_file("com/example/Circle.java", CIRCLE);

    let items = test
        .prepare_call_hierarchy(
            "com/example/Circle.java",
            position_of(CIRCLE, "describe() {"),
        )
        .expect("prepare request")
        .expect("an item for the record method");
    let outgoing = test
        .outgoing_calls(items[0].clone())
        .expect("outgoing request")
        .unwrap_or_default();

    let callees = outgoing
        .iter()
        .map(|call| call.to.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(callees, vec!["diameter".to_owned()]);
}
