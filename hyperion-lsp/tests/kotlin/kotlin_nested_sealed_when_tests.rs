// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `when` over a sealed hierarchy with more than one level.
//!
//! Kotlin spec, "Exhaustive when expressions": a sealed subtype that is itself
//! sealed (or an enum) is covered when every one of its own subtypes (entries)
//! is covered. `kotlinc` accepts all the clean fixtures here.

use super::kotlin_clean_code_tests::project_diagnostics;
use tower_lsp::lsp_types::DiagnosticSeverity;

async fn exhaustiveness_errors(source: &str) -> Vec<String> {
    project_diagnostics(&[("Main.kt", source)], "Main.kt")
        .await
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .filter(|d| d.message.contains("must be exhaustive"))
        .map(|d| d.message.clone())
        .collect()
}

#[tokio::test]
async fn leaves_of_a_nested_sealed_class_cover_it() {
    let source = r#"
sealed class Expr {
    data class Num(val v: Int) : Expr()
    sealed class Neg : Expr() {
        object A : Neg()
        class B(val x: Int) : Neg()
    }
}

fun eval(e: Expr): Int = when (e) {
    is Expr.Num -> e.v
    Expr.Neg.A -> 0
    is Expr.Neg.B -> e.x
}
"#;
    assert_eq!(exhaustiveness_errors(source).await, Vec::<String>::new());
}

#[tokio::test]
async fn leaves_of_a_sealed_interface_that_extends_another_cover_it() {
    let source = r#"
sealed interface S
sealed interface T : S
data class T1(val a: Int) : T
data class T2(val a: Int) : T
data class S1(val a: Int) : S

fun ev(s: S): Int = when (s) {
    is T1 -> 1
    is T2 -> 2
    is S1 -> 3
}
"#;
    assert_eq!(exhaustiveness_errors(source).await, Vec::<String>::new());
}

#[tokio::test]
async fn entries_of_an_enum_that_implements_a_sealed_interface_cover_it() {
    let source = r#"
sealed interface Shape
enum class Kind : Shape { ROUND, FLAT }
class Blob : Shape

fun f(s: Shape): Int = when (s) {
    Kind.ROUND -> 1
    Kind.FLAT -> 2
    is Blob -> 3
}
"#;
    assert_eq!(exhaustiveness_errors(source).await, Vec::<String>::new());
}

#[tokio::test]
async fn naming_the_intermediate_type_still_covers_it() {
    let source = r#"
sealed interface S
sealed interface T : S
class T1 : T
class S1 : S

fun ev(s: S): Int = when (s) {
    is T -> 1
    is S1 -> 3
}
"#;
    assert_eq!(exhaustiveness_errors(source).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_missing_leaf_of_a_nested_sealed_class_is_still_reported() {
    let source = r#"
sealed class Expr {
    data class Num(val v: Int) : Expr()
    sealed class Neg : Expr() {
        object A : Neg()
        class B(val x: Int) : Neg()
    }
}

fun eval(e: Expr): Int = when (e) {
    is Expr.Num -> e.v
    Expr.Neg.A -> 0
}
"#;
    let errors = exhaustiveness_errors(source).await;
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0].ends_with("Missing branches: B"), "{errors:#?}");
}

#[tokio::test]
async fn a_missing_direct_subtype_next_to_a_covered_intermediate_is_still_reported() {
    let source = r#"
sealed interface S
sealed interface T : S
class T1 : T
class T2 : T
class S1 : S

fun ev(s: S): Int = when (s) {
    is T1 -> 1
    is T2 -> 2
}
"#;
    let errors = exhaustiveness_errors(source).await;
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0].ends_with("Missing branches: S1"), "{errors:#?}");
}
