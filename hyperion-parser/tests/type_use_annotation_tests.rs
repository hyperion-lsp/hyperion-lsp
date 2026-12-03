// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! User-visible contracts for JSR 308 type-use annotation positions.

use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

#[test]
fn type_use_annotations_parse_in_every_declaration_position() {
    let source = r#"
        import org.jspecify.annotations.Nullable;
        import java.util.Map;
        import java.util.function.Function;

        class Test {
            public @Nullable String returnType() { return null; }
            public void parameter(@Nullable String value) {}
            private @Nullable String field;
            private Function<String, @Nullable String> genericArgument;
            private Map.@Nullable Entry<String, String> qualifiedType;
        }
    "#;

    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    assert!(
        errors.is_empty(),
        "type-use annotation forms must parse without recovery: {errors:?}"
    );

    let root = SyntaxNode::new_root(green);
    let annotations = root
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::ANNOTATION)
        .count();
    assert_eq!(
        annotations, 5,
        "every @Nullable type use must remain represented in the syntax tree"
    );
}

#[test]
fn method_return_types_with_type_use_annotations_parse_as_methods() {
    let source = r#"
        import java.util.List;
        import java.util.Map;

        class Test {
            public List<@NonNull String> names() { return List.of(); }
            public Map<@NonNull String, @Size(min = 1) Integer> counts() { return Map.of(); }
            public Outer<String>.@NonNull Inner inner() { return null; }
        }
    "#;

    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    assert!(
        errors.is_empty(),
        "annotated method return types must parse without errors: {errors:?}"
    );

    let root = SyntaxNode::new_root(green);
    let methods = root
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::METHOD_DECL)
        .count();
    let fields = root
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::FIELD_DECL)
        .count();
    assert_eq!(
        methods, 3,
        "all 3 declarations must parse as METHOD_DECL, not FIELD_DECL"
    );
    assert_eq!(fields, 0, "no declaration should fall back to FIELD_DECL");
}
