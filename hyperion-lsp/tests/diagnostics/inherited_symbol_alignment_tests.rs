// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Paired diagnostics and navigation checks for inherited Java members.

use std::{path::Path, sync::Arc};

use hyperion_lsp::diagnostics::semantic_error_to_diagnostic;
use hyperion_parser::{lexer::Lexer, parser::Parser, SyntaxNode};
use hyperion_semantics::{semantic_walker::compute_file_semantics, ResolverBuilder, TypeChecker};
use tower_lsp::lsp_types::{Diagnostic, GotoDefinitionResponse};

use crate::lsp_test_framework::{LspTest, SharedLspContext, TestFile};

fn fixture(
    child_path: &str,
    child_source: &str,
    dependencies: &[(&str, &str)],
) -> (SharedLspContext, Vec<Diagnostic>) {
    let mut test = LspTest::new();
    for (path, source) in dependencies {
        test.add_file(path, source);
    }
    test.add_file(child_path, child_source);

    let path = test.file_path(child_path);
    let source = TestFile::new(child_source).clean_content;
    let context = test
        .into_shared_context_with_options(false)
        .expect("index fixture once for diagnostics and navigation");
    let diagnostics = diagnostics_for(&context, &path, &source);
    (context, diagnostics)
}

fn diagnostics_for(context: &SharedLspContext, path: &Path, source: &str) -> Vec<Diagnostic> {
    let file_id = context.index.get_file_id(path).expect("indexed child file");
    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    assert!(errors.is_empty(), "fixture parse errors: {errors:?}");
    let syntax = SyntaxNode::new_root(green);
    let resolver = ResolverBuilder::with_workspace(file_id, Arc::clone(&context.index))
        .build_from_syntax(&syntax);
    let semantics = Arc::new(compute_file_semantics(
        &syntax,
        file_id,
        resolver.symbol_table(),
        &context.index,
    ));
    let mut errors = semantics.diagnostics().to_vec();
    let mut checker = TypeChecker::new();
    checker.set_file_semantics(semantics);
    errors.extend(checker.check_with_context(&syntax, &[], file_id, Arc::clone(&context.index)));
    errors
        .iter()
        .map(|error| semantic_error_to_diagnostic(error, source))
        .collect()
}

fn assert_no_diagnostics(diagnostics: &[Diagnostic]) {
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
}

fn assert_target(
    context: &SharedLspContext,
    use_file: &str,
    use_marker: &str,
    declaration_file: &str,
    declaration_source: &str,
    declaration_marker: &str,
) {
    let response = context
        .goto_definition(use_file, use_marker)
        .expect("goto definition")
        .expect("inherited member should navigate");
    let GotoDefinitionResponse::Scalar(location) = response else {
        panic!("expected one declaration, got {response:?}");
    };
    let declaration = TestFile::new(declaration_source);
    let expected = declaration
        .find_marker(declaration_marker)
        .expect("declaration marker");
    assert!(
        location.uri.path().ends_with(declaration_file),
        "expected {declaration_file}, got {}",
        location.uri
    );
    assert_eq!(
        location.range.start.line, expected.line,
        "wrong declaration line"
    );
    assert_eq!(
        location.range.start.character, expected.character,
        "wrong declaration column"
    );
}

#[test]
fn inherited_unqualified_field_and_method_agree() {
    const BASE: &str = r"
        package base;
        public class Parent {
            protected int «field»count;
            protected int «method»readCount() { return count; }
        }
    ";
    const CHILD: &str = r"
        package app;
        public class Child extends base.Parent {
            int read() { return «field_use»count + «method_use»readCount(); }
        }
    ";
    let (context, diagnostics) = fixture("app/Child.java", CHILD, &[("base/Parent.java", BASE)]);
    assert_no_diagnostics(&diagnostics);
    assert_target(
        &context,
        "app/Child.java",
        "«field_use»",
        "base/Parent.java",
        BASE,
        "«field»",
    );
    assert_target(
        &context,
        "app/Child.java",
        "«method_use»",
        "base/Parent.java",
        BASE,
        "«method»",
    );
}

#[test]
fn inherited_generic_return_uses_declaring_imports_for_both_paths() {
    const CHILD: &str = r"
        package app;
        import other.CatalogApi;
        import util.ServiceHandle;
        public class Child extends base.Parent {
            void run() {
                try (ServiceHandle<api.CatalogApi.Contract> handle = «factory_use»inheritedFactory()) {}
            }
        }
    ";
    const PARENT: &str = r"
        package base;
        import api.CatalogApi;
        import util.ServiceHandle;
        public class Parent {
            protected ServiceHandle<CatalogApi.Contract> «factory»inheritedFactory() { return null; }
        }
    ";
    let dependencies = [
        ("api/CatalogApi.java", "package api; public class CatalogApi { public interface Contract {} }"),
        ("other/CatalogApi.java", "package other; public class CatalogApi { public interface Contract {} }"),
        ("util/ServiceHandle.java", "package util; public class ServiceHandle<T> implements AutoCloseable { public void close() {} }"),
        ("base/Parent.java", PARENT),
    ];
    let (context, diagnostics) = fixture("app/Child.java", CHILD, &dependencies);
    assert_no_diagnostics(&diagnostics);
    assert_target(
        &context,
        "app/Child.java",
        "«factory_use»",
        "base/Parent.java",
        PARENT,
        "«factory»",
    );
}

#[test]
fn inherited_overload_selects_matching_parameter() {
    const PARENT: &str = r"
        package base;
        public class Parent {
            protected int «string_overload»choose(String value) { return 0; }
            protected int «int_overload»choose(int value) { return value; }
        }
    ";
    const CHILD: &str = r#"
        package app;
        public class Child extends base.Parent {
            int run() { return «int_call»choose(1) + «string_call»choose("one"); }
        }
    "#;
    let (context, diagnostics) = fixture("app/Child.java", CHILD, &[("base/Parent.java", PARENT)]);
    assert_no_diagnostics(&diagnostics);
    assert_target(
        &context,
        "app/Child.java",
        "«int_call»",
        "base/Parent.java",
        PARENT,
        "«int_overload»",
    );
    assert_target(
        &context,
        "app/Child.java",
        "«string_call»",
        "base/Parent.java",
        PARENT,
        "«string_overload»",
    );
}

#[test]
fn inaccessible_parent_members_remain_unresolved() {
    const PARENT: &str = r"
        package base;
        public class Parent {
            private int hidden;
            private int hiddenMethod() { return hidden; }
        }
    ";
    const CHILD: &str = r"
        package app;
        public class Child extends base.Parent {
            int run() { return «field_use»hidden + «method_use»hiddenMethod(); }
        }
    ";
    let (context, diagnostics) = fixture("app/Child.java", CHILD, &[("base/Parent.java", PARENT)]);
    let child = TestFile::new(CHILD);
    for marker in ["«field_use»", "«method_use»"] {
        let use_site = child.find_marker(marker).expect("use marker");
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.range.start.line == use_site.line
                    && diagnostic.range.start.character == use_site.character
                    && matches!(
                        &diagnostic.code,
                        Some(tower_lsp::lsp_types::NumberOrString::String(code))
                            if code == "undefined-symbol"
                    )
            }),
            "expected undefined-symbol at {marker}: {diagnostics:#?}"
        );
    }
    for marker in ["«field_use»", "«method_use»"] {
        assert!(
            context
                .goto_definition("app/Child.java", marker)
                .expect("goto definition")
                .is_none(),
            "private parent member should not navigate from subclass: {marker}"
        );
    }
}

/// A nested type sees every member its enclosing types have, inherited ones
/// included (JLS 6.4.1, 15.12.1). Each lookup used to stop at the innermost
/// type, so these uses were reported as "cannot find symbol" and did not
/// navigate.
#[test]
fn nested_types_see_members_the_enclosing_class_inherits() {
    const BASE: &str = r#"
        package base;
        public class Parent {
            protected static final int «limit»LIMIT = 3;
            protected int «count»count;
            protected static String «helper»helper(String s) { return s; }
            protected String «describe»describe() { return "p"; }
        }
    "#;
    const CHILD: &str = r#"
        package app;
        public class Child extends base.Parent {
            static class StaticNested {
                String a = «static_nested_method»helper("x");
                int b = «static_nested_field»LIMIT;
            }
            class Inner {
                String a = «inner_method»describe();
                int b = «inner_field»count;
                class Deeper {
                    String c = «deeper_method»describe() + «deeper_static_method»helper("y");
                    int d = «deeper_field»count + «deeper_static_field»LIMIT;
                }
            }
            enum Kind {
                A;
                final String s = «enum_method»helper("k");
                final int l = «enum_field»LIMIT;
            }
            interface Api {
                default String v() { return «interface_method»helper("i") + «interface_field»LIMIT; }
            }
            record Rec(int x) {
                String s() { return «record_method»helper("r") + «record_field»LIMIT; }
            }
        }
    "#;
    let (context, diagnostics) = fixture("app/Child.java", CHILD, &[("base/Parent.java", BASE)]);
    assert_no_diagnostics(&diagnostics);
    for (use_marker, declaration_marker) in [
        ("«static_nested_method»", "«helper»"),
        ("«static_nested_field»", "«limit»"),
        ("«inner_method»", "«describe»"),
        ("«inner_field»", "«count»"),
        ("«deeper_method»", "«describe»"),
        ("«deeper_static_method»", "«helper»"),
        ("«deeper_field»", "«count»"),
        ("«deeper_static_field»", "«limit»"),
        ("«enum_method»", "«helper»"),
        ("«enum_field»", "«limit»"),
        ("«interface_method»", "«helper»"),
        ("«interface_field»", "«limit»"),
        ("«record_method»", "«helper»"),
        ("«record_field»", "«limit»"),
    ] {
        assert_target(
            &context,
            "app/Child.java",
            use_marker,
            "base/Parent.java",
            BASE,
            declaration_marker,
        );
    }
}

/// The nearest enclosing type with a member of the name is the one searched:
/// what a nested class inherits hides the enclosing class's member, and the
/// nested class's own declaration hides both.
#[test]
fn nearer_members_hide_those_an_outer_class_inherits() {
    const BASE: &str = r"
        package base;
        public class Parent {
            protected int «parent_count»count;
            protected int «parent_read»read() { return count; }
        }
    ";
    const OTHER: &str = r"
        package base;
        public class Other {
            protected int «other_count»count;
            protected int «other_read»read() { return count; }
        }
    ";
    const CHILD: &str = r"
        package app;
        public class Child extends base.Parent {
            class InheritsOther extends base.Other {
                int a = «inherited_field»count + «inherited_method»read();
            }
            class Declares {
                int «own_count»count;
                int «own_read»read() { return 1; }
                int a = «own_field_use»count + «own_method_use»read();
            }
        }
    ";
    let (context, diagnostics) = fixture(
        "app/Child.java",
        CHILD,
        &[("base/Parent.java", BASE), ("base/Other.java", OTHER)],
    );
    assert_no_diagnostics(&diagnostics);
    for (use_marker, declaration_marker) in [
        ("«inherited_field»", "«other_count»"),
        ("«inherited_method»", "«other_read»"),
    ] {
        assert_target(
            &context,
            "app/Child.java",
            use_marker,
            "base/Other.java",
            OTHER,
            declaration_marker,
        );
    }
    for (use_marker, declaration_marker) in [
        ("«own_field_use»", "«own_count»"),
        ("«own_method_use»", "«own_read»"),
    ] {
        assert_target(
            &context,
            "app/Child.java",
            use_marker,
            "app/Child.java",
            CHILD,
            declaration_marker,
        );
    }
}
