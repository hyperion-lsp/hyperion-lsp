// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `KT-UNNECESSARY-SAFE-CALL` — `?.` on a provably non-null receiver.
//!
//! Only flags receivers whose non-nullability is locally provable with zero false
//! positives (non-null literals, non-extension `this`, explicitly non-nullable
//! parameters/properties, and non-null literal locals). Nullable types, type
//! parameters, chained safe calls, and external/platform calls are never flagged.

use hyperion_kotlin::SyntaxKind;
use rowan::NodeOrToken;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticTag};

use super::non_null::{proven_non_null_type, receiver_before_operator};
use super::{KotlinInspection, KotlinInspectionContext};

pub(crate) struct UnnecessarySafeCall;

pub(crate) const CODE: &str = "KT-UNNECESSARY-SAFE-CALL";

impl KotlinInspection for UnnecessarySafeCall {
    fn code(&self) -> &'static str {
        CODE
    }

    fn run(&self, ctx: &KotlinInspectionContext<'_>) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();

        for node in ctx
            .root()
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::SAFE_ACCESS_EXPR)
        {
            let Some(op_token) = node.children_with_tokens().find_map(|el| match el {
                NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::SAFE_CALL => Some(tok),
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
                format!("Unnecessary safe call on a non-null receiver of type '{non_null_type}'"),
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

    fn safe_call_warnings(source: &str) -> Vec<String> {
        inspect_code(source, CODE)
            .into_iter()
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn flags_safe_call_on_non_null_parameter() {
        let source = r#"
fun greet(name: String): Int {
    return name?.length ?: 0
}
"#;
        let warnings = safe_call_warnings(source);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("String"));
    }

    #[test]
    fn flags_safe_call_on_non_null_literal_and_local() {
        let source = r#"
fun demo() {
    val label = "hello"
    println(label?.length)
    println("world"?.uppercase())
}
"#;
        let warnings = safe_call_warnings(source);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn flags_safe_call_on_class_this() {
        let source = r#"
class Box(val value: Int) {
    fun read(): Int = this?.value ?: 0
}
"#;
        let warnings = safe_call_warnings(source);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn does_not_flag_nullable_parameter_or_local() {
        let source = r#"
fun greet(name: String?) {
    val nick: String? = "hi"
    println(name?.length)
    println(nick?.length)
}
"#;
        assert!(safe_call_warnings(source).is_empty());
    }

    #[test]
    fn does_not_flag_unbounded_type_parameter_or_extension_this() {
        let source = r#"
fun <T> inspect(value: T) {
    println(value?.toString())
}

fun String?.lenOrZero(): Int = this?.length ?: 0
"#;
        assert!(safe_call_warnings(source).is_empty());
    }

    #[test]
    fn does_not_flag_chained_safe_call_or_unknown_call_result() {
        let source = r#"
fun demo(name: String?, items: List<String>) {
    println(name?.trim()?.length)
    println(items.firstOrNull()?.length)
}
"#;
        assert!(safe_call_warnings(source).is_empty());
    }
}
