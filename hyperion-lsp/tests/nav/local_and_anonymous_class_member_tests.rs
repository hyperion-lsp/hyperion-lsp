// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Members of anonymous classes (JLS §15.9.5), methods of local classes
//! (JLS §14.3) and the `name()`/`ordinal()` an enum inherits from
//! `java.lang.Enum` (JLS §8.9.3) are resolved by simple name inside their class
//! body or through a local variable of the local class's type.

use crate::lsp_test_framework::{goto_response_to_locations, LspTest};

fn assert_definition(source: &str, from: &str, to: &str) {
    let mut test = LspTest::new();
    test.add_file("com/example/Subject.java", source);
    let expected = test
        .get_marker_position("com/example/Subject.java", to)
        .unwrap();
    let found = goto_response_to_locations(
        test.goto_definition("com/example/Subject.java", from)
            .unwrap(),
    );
    let starts: Vec<(u32, u32)> = found
        .iter()
        .map(|l| (l.range.start.line, l.range.start.character))
        .collect();
    assert_eq!(starts, vec![(expected.line, expected.character)]);
}

#[test]
fn field_of_anonymous_class_used_in_its_own_method() {
    assert_definition(
        r"
package com.example;

public class Subject {
    void make() {
        Object o = new Object() {
            int <def>radius = 3;
            int get() {
                return radius<|>;
            }
        };
    }
}
",
        "<|>",
        "<def>",
    );
}

#[test]
fn method_of_anonymous_class_called_from_a_sibling_method() {
    assert_definition(
        r"
package com.example;

public class Subject {
    void make() {
        Object o = new Object() {
            int <def>base() { return 3; }
            int get() {
                return base<|>();
            }
        };
    }
}
",
        "<|>",
        "<def>",
    );
}

#[test]
fn method_of_local_class_called_through_a_local_variable() {
    assert_definition(
        r"
package com.example;

public class Subject {
    int run() {
        class Local {
            int <def>twice() { return 2; }
        }
        Local l = new Local();
        return l.twice<|>();
    }
}
",
        "<|>",
        "<def>",
    );
}

#[test]
fn method_of_local_class_called_inside_the_class() {
    assert_definition(
        r"
package com.example;

public class Subject {
    int run() {
        class Local {
            int <def>one() { return 1; }
            int two() { return one<|>() + 1; }
        }
        return new Local().two();
    }
}
",
        "<|>",
        "<def>",
    );
}

#[test]
fn field_and_method_of_anonymous_class_in_a_return_statement() {
    let source = r"
package com.example;

public class Subject {
    Object make() {
        return new Object() {
            int <field>radius = 3;
            int <method>base() { return 3; }
            int get() {
                return radius<|f> + base<|m>();
            }
        };
    }
}
";
    assert_definition(source, "<|f>", "<field>");
    assert_definition(source, "<|m>", "<method>");
}

#[test]
fn anonymous_class_member_is_not_visible_outside_the_body() {
    let mut test = LspTest::new();
    test.add_file(
        "com/example/Subject.java",
        r"
package com.example;

public class Subject {
    void make() {
        Object o = new Object() {
            int radius = 3;
        };
        int n = radius<|>;
    }
}
",
    );
    let found = goto_response_to_locations(
        test.goto_definition("com/example/Subject.java", "<|>")
            .unwrap(),
    );
    assert!(found.is_empty(), "radius is not in scope here: {found:?}");
}

#[test]
fn method_of_local_class_called_on_a_fresh_instance() {
    assert_definition(
        r"
package com.example;

public class Subject {
    int run() {
        class Local {
            int <def>twice() { return 2; }
        }
        return new Local().twice<|>();
    }
}
",
        "<|>",
        "<def>",
    );
}

#[test]
fn local_class_overloads_are_told_apart_by_argument_count() {
    assert_definition(
        r"
package com.example;

public class Subject {
    int run() {
        class Local {
            int add(int a) { return a; }
            int <def>add(int a, int b) { return a + b; }
        }
        Local l = new Local();
        return l.add<|>(1, 2);
    }
}
",
        "<|>",
        "<def>",
    );
}

const ENUM_STUB: &str = r"
package java.lang;

public abstract class Enum<E extends Enum<E>> implements Comparable<E> {
    public final String <name>name() { return null; }
    public final int <ordinal>ordinal() { return 0; }
}
";

fn enum_definition(body: &str, from: &str, to: &str) {
    let mut test = LspTest::new();
    test.add_file("java/lang/Enum.java", ENUM_STUB);
    test.add_file(
        "com/example/Subject.java",
        &format!("package com.example;\n\npublic enum Subject {{\n    A, B;\n{body}\n}}\n"),
    );
    let found = goto_response_to_locations(
        test.goto_definition("com/example/Subject.java", from)
            .unwrap(),
    );
    let expected = test.get_marker_position("java/lang/Enum.java", to).unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].uri.as_str().ends_with("java/lang/Enum.java"));
    assert_eq!(
        (found[0].range.start.line, found[0].range.start.character),
        (expected.line, expected.character)
    );
}

#[test]
fn enum_name_is_inherited_from_java_lang_enum() {
    enum_definition(
        "    String nm() {\n        return name<|>();\n    }",
        "<|>",
        "<name>",
    );
}

#[test]
fn enum_ordinal_is_inherited_from_java_lang_enum() {
    enum_definition(
        "    int idx() {\n        return ordinal<|>();\n    }",
        "<|>",
        "<ordinal>",
    );
}

#[test]
fn enum_name_called_through_this() {
    enum_definition(
        "    String nm() {\n        return this.name<|>();\n    }",
        "<|>",
        "<name>",
    );
}
