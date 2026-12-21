// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Anonymous functions are valid Kotlin: no error of any kind, and no phantom
//! declaration in the outline.

use super::kotlin_clean_code_tests::project_diagnostics;
use hyperion_lsp::semantic_host::SemanticHost;
use hyperion_lsp::symbols::SymbolsProvider;
use hyperion_semantics::db::{FileId, Language, SourceDatabase};
use std::sync::Arc;
use tower_lsp::lsp_types::DiagnosticSeverity;

async fn errors(source: &str) -> Vec<String> {
    project_diagnostics(&[("Main.kt", source)], "Main.kt")
        .await
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .map(|d| format!("{}: {}", d.range.start.line + 1, d.message))
        .collect()
}

#[tokio::test]
async fn anonymous_functions_report_no_errors_and_see_their_parameters() {
    let source = r#"
val twice = fun(x: Int): Int { return x * 2 }
val inc = fun(x: Int) = x + 1

fun use(): List<Int> {
    val scale = 3
    return listOf(1, 2).map(fun(v: Int): Int { return v * scale })
}
"#;
    assert_eq!(errors(source).await, Vec::<String>::new());
}

#[test]
fn anonymous_function_is_not_an_outline_entry() {
    let source = "val f = fun(x: Int): Int { return x }\nfun real() {}\n";
    let host = SemanticHost::for_tests();
    let file_id = FileId::new(0);
    host.with_db(|db| {
        db.set_file_text(file_id, Arc::new(source.to_string()));
        db.set_file_language(file_id, Language::Kotlin);
    });
    let symbols = SymbolsProvider::new()
        .document_symbols(&host.read_now(), file_id, source)
        .unwrap();
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["f", "real"], "{symbols:#?}");
}

#[tokio::test]
async fn an_unknown_name_inside_an_anonymous_function_is_still_reported() {
    let source = "val f = fun(x: Int): Int { return x + missingName }\n";
    let found = errors(source).await;
    assert!(
        found.iter().any(|e| e.contains("missingName")),
        "the body must still be checked: {found:#?}"
    );
}
