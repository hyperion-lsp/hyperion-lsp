// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definitely non-null types (`T & Any`) are valid Kotlin: no error of any kind.

use super::kotlin_clean_code_tests::project_diagnostics;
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
async fn definitely_non_null_types_report_no_errors() {
    let source = r#"
class Adapter<T>(val value: T) {
    fun nonNull(): Adapter<T & Any> = Adapter(value!!)
}

fun <X> id(x: X & Any): X & Any = x
"#;
    assert_eq!(errors(source).await, Vec::<String>::new());
}
