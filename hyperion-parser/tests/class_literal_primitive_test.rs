// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `boolean.class.getName()` is legal: the class literal is an ordinary
//! expression that can be selected from (JLS §15.8.2). Selecting a member
//! from the bare primitive type name is still an error.

use hyperion_parser::{Lexer, Parser, SyntaxNode};

fn errors_for(expression: &str) -> Vec<String> {
    let source = format!("class T {{ Object f() {{ return {expression}; }} }}");
    let tokens = Lexer::new(&source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    errors.iter().map(|e| format!("{e:?}")).collect()
}

#[test]
fn members_of_primitive_class_literals() {
    for expression in [
        "boolean.class.getName()",
        "int.class.getName().length()",
        "void.class.getName()",
        "int[].class.getName()",
        "int.class.getName",
        "int.class.<String>cast(null)",
        "java.util.Objects.requireNonNull(int.class)",
        "String.class.getName()",
    ] {
        let errors = errors_for(expression);
        assert!(errors.is_empty(), "{expression}\n{errors:?}");
    }
}

#[test]
fn members_of_bare_primitive_names_are_still_errors() {
    for expression in [
        "boolean.getName()",
        "int.length",
        "void.foo()",
        "int.<String>foo()",
    ] {
        assert!(
            !errors_for(expression).is_empty(),
            "{expression} should be an error"
        );
    }
}
