// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definition on `this(...)` and `super(...)` is the constructor that overload
//! resolution picks for the arguments (JLS §8.8.7.1, §15.12.2).

use crate::lsp_test_framework::{goto_response_to_locations, LspTest};

const BASE: &str = r"
package com.example;

public class Base {
    public <zero>Base() { this(0); }
    public <int>Base(int v) { }
    public <str>Base(String s) { }
}
";

fn definition_of(files: &[(&str, &str)], file: &str, cursor: &str, expected: &str) {
    let mut test = LspTest::new();
    for (path, content) in files {
        test.add_file(path, content);
    }
    let expected_file = files
        .iter()
        .find(|(path, content)| {
            test.get_marker_position(path, expected).is_some() && content.contains(expected)
        })
        .map(|(path, _)| *path)
        .expect("expected marker is in one of the files");
    let expected = test.get_marker_position(expected_file, expected).unwrap();

    let found = goto_response_to_locations(test.goto_definition(file, cursor).expect("request"));

    let found = found
        .iter()
        .map(|location| (location.range.start.line, location.range.start.character))
        .collect::<Vec<_>>();
    assert_eq!(found, vec![(expected.line, expected.character)]);
}

#[test]
fn this_call_goes_to_the_overload_for_its_arguments() {
    let base = BASE.replace("this(0)", "th<|>is(0)");
    definition_of(
        &[("com/example/Base.java", &base)],
        "com/example/Base.java",
        "<|>",
        "<int>",
    );
}

#[test]
fn this_call_picks_between_overloads_by_argument_type() {
    let base = BASE.replace("this(0)", "th<|>is(\"s\")");
    definition_of(
        &[("com/example/Base.java", &base)],
        "com/example/Base.java",
        "<|>",
        "<str>",
    );
}

#[test]
fn super_call_goes_to_the_superclass_constructor() {
    let derived = r"
package com.example;

public class Derived extends Base {
    public Derived() { su<|>per(5); }
}
";
    definition_of(
        &[
            ("com/example/Base.java", BASE),
            ("com/example/Derived.java", derived),
        ],
        "com/example/Derived.java",
        "<|>",
        "<int>",
    );
}

#[test]
fn super_call_without_arguments_goes_to_the_no_argument_constructor() {
    let derived = r"
package com.example;

public class Derived extends Base {
    public Derived(String s) { su<|>per(); }
}
";
    definition_of(
        &[
            ("com/example/Base.java", BASE),
            ("com/example/Derived.java", derived),
        ],
        "com/example/Derived.java",
        "<|>",
        "<zero>",
    );
}

#[test]
fn super_call_with_no_matching_constructor_resolves_to_nothing() {
    let mut test = LspTest::new();
    test.add_file("com/example/Base.java", BASE);
    test.add_file(
        "com/example/Derived.java",
        r"
package com.example;

public class Derived extends Base {
    public Derived() { su<|>per(1.5, true); }
}
",
    );

    let found = goto_response_to_locations(
        test.goto_definition("com/example/Derived.java", "<|>")
            .expect("request"),
    );

    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn super_call_to_a_class_without_declared_constructors_stays_on_the_class() {
    let derived = r"
package com.example;

public class Derived extends Plain {
    public Derived() { su<|>per(); }
}
";
    let plain = r"
package com.example;

public class <class>Plain {
}
";
    let mut test = LspTest::new();
    test.add_file("com/example/Plain.java", plain);
    test.add_file("com/example/Derived.java", derived);
    let expected = test
        .get_marker_position("com/example/Plain.java", "<class>")
        .unwrap();

    let found = goto_response_to_locations(
        test.goto_definition("com/example/Derived.java", "<|>")
            .expect("request"),
    );

    let found = found
        .iter()
        .map(|location| (location.range.start.line, location.range.start.character))
        .collect::<Vec<_>>();
    assert_eq!(found, vec![(expected.line, expected.character)]);
}
