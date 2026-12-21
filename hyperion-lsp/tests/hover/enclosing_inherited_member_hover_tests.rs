// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! A nested class reaches the members its enclosing classes inherit, so hover
//! on such a simple name describes the declaration in the superclass of the
//! enclosing class (JLS §6.4.1, §15.12.1).

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::HoverContents;

fn hover_text(test: &mut LspTest, marker: &str) -> Option<String> {
    let hover = test.hover("com/example/Outer.java", marker).unwrap()?;
    match hover.contents {
        HoverContents::Markup(markup) => Some(markup.value),
        HoverContents::Scalar(tower_lsp::lsp_types::MarkedString::String(s)) => Some(s),
        other => Some(format!("{other:?}")),
    }
}

fn workspace() -> LspTest {
    let mut test = LspTest::new();
    test.add_file(
        "com/example/Base.java",
        r"
package com.example;

public class Base {
    /** Number of widgets. */
    public int widgets = 1;

    /** Counts the widgets. */
    public int shared() { return widgets; }
}
",
    );
    test.add_file(
        "com/example/Outer.java",
        r"
package com.example;

public class Outer extends Base {
    class Inner {
        int viaMethod() {
            return shared<|m>();
        }
        int viaField() {
            return widgets<|f>;
        }
    }
}
",
    );
    test
}

#[test]
fn method_inherited_by_the_enclosing_class() {
    let mut test = workspace();
    let text = hover_text(&mut test, "<|m>").expect("hover on shared()");
    assert!(text.contains("shared"), "{text}");
    assert!(text.contains("Base"), "{text}");
    assert!(text.contains("Counts the widgets"), "{text}");
}

#[test]
fn field_inherited_by_the_enclosing_class() {
    let mut test = workspace();
    let text = hover_text(&mut test, "<|f>").expect("hover on widgets");
    assert!(text.contains("widgets"), "{text}");
    assert!(text.contains("Number of widgets"), "{text}");
}

#[test]
fn method_inherited_by_the_enclosing_class_from_inside_a_subclassing_nested_class() {
    let mut test = workspace();
    test.add_file(
        "com/example/Other.java",
        r"
package com.example;

public class Other {
    public int unrelated() { return 0; }
}
",
    );
    test.add_file(
        "com/example/Outer.java",
        r"
package com.example;

public class Outer extends Base {
    class Inner extends Other {
        int viaMethod() {
            return shared<|m>() + unrelated();
        }
    }
}
",
    );
    let text = hover_text(&mut test, "<|m>").expect("hover on shared()");
    assert!(text.contains("Counts the widgets"), "{text}");
}

#[test]
fn method_inherited_by_the_enclosing_class_from_an_anonymous_class() {
    let mut test = workspace();
    test.add_file(
        "com/example/Outer.java",
        r"
package com.example;

public class Outer extends Base {
    Runnable make() {
        return new Runnable() {
            public void run() {
                shared<|m>();
            }
        };
    }
}
",
    );
    let text = hover_text(&mut test, "<|m>").expect("hover on shared()");
    assert!(text.contains("Counts the widgets"), "{text}");
}
