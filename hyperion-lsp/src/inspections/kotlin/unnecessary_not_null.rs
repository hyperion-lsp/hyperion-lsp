// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `KT-UNNECESSARY-NOT-NULL-ASSERTION` — `!!` on a provably non-null receiver.
//!
//! Only flags receivers whose non-nullability is locally provable with zero false
//! positives. Nullable types, type parameters, and calls with unknown nullability
//! are never flagged.

use hyperion_kotlin::SyntaxKind;
use rowan::NodeOrToken;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticTag};

use super::non_null::{proven_non_null_type, receiver_before_operator};
use super::{KotlinInspection, KotlinInspectionContext};

pub(crate) struct UnnecessaryNotNullAssertion;

pub(crate) const CODE: &str = "KT-UNNECESSARY-NOT-NULL-ASSERTION";

impl KotlinInspection for UnnecessaryNotNullAssertion {
    fn code(&self) -> &'static str {
        CODE
    }

    fn run(&self, ctx: &KotlinInspectionContext<'_>) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();

        for node in ctx
            .root()
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::UNARY_EXPR)
        {
            let Some(op_token) = node.children_with_tokens().find_map(|el| match el {
                NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::NOT_NULL => Some(tok),
                _ => None,
            }) else {
                continue;
            };

            let Some(receiver) = receiver_before_operator(&node, op_token.text_range()) else {
                continue;
            };

            let Some(non_null_type) =
                proven_non_null_type(ctx, &receiver, op_token.text_range().start())
            else {
                continue;
            };

            diagnostics.push(ctx.diagnostic(
                op_token.text_range(),
                CODE,
                format!(
                    "Unnecessary non-null assertion (!!) on a non-null receiver of type '{non_null_type}'"
                ),
                Some(vec![DiagnosticTag::UNNECESSARY]),
            ));
        }

        diagnostics
    }
}

#[cfg(test)]
mod tests {
    use super::super::inspect_code;
    use super::CODE;

    fn not_null_warnings(source: &str) -> Vec<String> {
        inspect_code(source, CODE)
            .into_iter()
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn flags_not_null_assertion_on_non_null_parameter() {
        let source = r#"
fun greet(name: String): Int {
    return name!!.length
}
"#;
        let warnings = not_null_warnings(source);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("String"));
    }

    #[test]
    fn flags_double_not_null_assertion_and_elvis_fallback() {
        let source = r#"
fun demo(maybe: String?) {
    val a = maybe!!!!
    val b = (maybe ?: "default")!!
    println("$a $b")
}
"#;
        let warnings = not_null_warnings(source);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn does_not_flag_nullable_receiver_or_call_result() {
        let source = r#"
fun demo(name: String?, items: List<String>) {
    println(name!!.length)
    println(items.firstOrNull()!!.length)
}
"#;
        assert!(not_null_warnings(source).is_empty());
    }

    #[test]
    fn does_not_flag_type_parameter_or_typealias() {
        let source = r#"
typealias MaybeText = String?

fun <T> check(value: T, text: MaybeText) {
    println(value!!)
    println(text!!)
}
"#;
        assert!(not_null_warnings(source).is_empty());
    }
}
