// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `import module java.base;` (JLS §7.5.5, final in Java 25) imports on demand
//! every package that the module exports.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

fn diagnostics(source: &str) -> Vec<Diagnostic> {
    let mut test = LspTest::new();
    test.add_file("pkg/Main.java", source);
    test.into_shared_context()
        .expect("workspace")
        .diagnostics("pkg/Main.java")
        .expect("diagnostics")
}

fn error_messages(source: &str) -> Vec<String> {
    diagnostics(source)
        .into_iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .map(|d| d.message)
        .collect()
}

#[test]
fn module_import_is_not_an_error() {
    let errors = error_messages(
        r#"package pkg;

import module java.base;

public class Main {
    void f() {
        System.out.println("hi");
    }
}
"#,
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn types_of_the_imported_module_resolve() {
    let errors = error_messages(
        r#"package pkg;

import module java.base;

public class Main {
    List<String> xs = new ArrayList<>();
    Map<String, Integer> counts = new HashMap<>();

    int f() {
        xs.add("a");
        counts.put("a", 1);
        return Stream.of(1, 2).map(Integer::intValue).reduce(0, Integer::sum)
            + Optional.of(3).get();
    }
}
"#,
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn unknown_names_are_still_reported_with_a_module_import() {
    let errors = error_messages(
        r#"package pkg;

import module java.base;

public class Main {
    NoSuchType value;
}
"#,
    );
    assert!(
        errors.iter().any(|message| message.contains("NoSuchType")),
        "{errors:?}"
    );
}

#[test]
fn module_import_does_not_report_the_module_name_as_a_symbol() {
    let diagnostics = diagnostics(
        r#"package pkg;

import module java.base;

public class Main {}
"#,
    );
    let messages: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert!(
        messages
            .iter()
            .all(|message| !message.contains("module") && !message.contains("java.base")),
        "{messages:?}"
    );
}
