// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Hover on the name in a Kotlin declaration shows that declaration's own
//! modifiers and its parameters, not those of its siblings.

use crate::lsp_test_framework::{hover_to_text, LspTest};

const SOURCE: &str = r#"
private data class A(val x: Int)
open class C
class H {
    private fun hidden(a: Int, b: String): Boolean = true
    internal suspend fun later(x: Int) {}
    fun pl<|>ain(name: String, n: Int = 0): String = name
    override fun toString() = "H"
}
"#;

fn hover_text(source: &str, name_marker_at: &str) -> String {
    let mut test = LspTest::new();
    test.add_file("Main.kt", source);
    let hover = test
        .hover("Main.kt", name_marker_at)
        .expect("hover request")
        .expect("hover result");
    hover_to_text(&hover)
}

/// Puts the `<|>` marker at the start of `name`, in the first `before + name` of `source`.
fn with_marker(source: &str, before: &str, name: &str) -> String {
    let source = source.replace("<|>", "");
    let at = source
        .find(&format!("{before}{name}"))
        .expect("declaration in source")
        + before.len();
    format!("{}<|>{}", &source[..at], &source[at..])
}

#[test]
fn function_hover_shows_its_own_parameters_and_no_sibling_modifiers() {
    let text = hover_text(SOURCE, "<|>");
    assert!(
        text.contains("fun plain(name: String, n: Int = 0): String"),
        "{text}"
    );
    for leaked in ["private", "internal", "suspend", "override", "data"] {
        assert!(!text.contains(leaked), "{leaked} leaked into {text}");
    }
}

#[test]
fn function_hover_keeps_its_own_modifiers() {
    let text = hover_text(&with_marker(SOURCE, "fun ", "hidden"), "<|>");
    assert!(
        text.contains("private fun hidden(a: Int, b: String): Boolean"),
        "{text}"
    );
    let text = hover_text(&with_marker(SOURCE, "fun ", "later"), "<|>");
    assert!(
        text.contains("internal suspend fun later(x: Int)"),
        "{text}"
    );
    let text = hover_text(&with_marker(SOURCE, "fun ", "toString"), "<|>");
    assert!(text.contains("override fun toString()"), "{text}");
    assert!(!text.contains("private"), "{text}");
}

#[test]
fn class_hover_shows_only_its_own_modifiers() {
    let text = hover_text(&with_marker(SOURCE, "open class ", "C"), "<|>");
    assert!(text.contains("open class C"), "{text}");
    assert!(
        !text.contains("private") && !text.contains("data"),
        "{text}"
    );
    let text = hover_text(&with_marker(SOURCE, "\nclass ", "H"), "<|>");
    assert!(text.contains("class H"), "{text}");
    assert!(
        !text.contains("open") && !text.contains("private"),
        "{text}"
    );
}

#[test]
fn extension_function_hover_shows_receiver_type_parameters_and_wrapped_parameters() {
    let source =
        "inline fun <T> List<T>.sec<|>ond(\n    index: Int,\n    fallback: T,\n): T = fallback\n";
    let text = hover_text(source, "<|>");
    assert!(
        text.contains("inline fun <T> List<T>.second(index: Int, fallback: T): T"),
        "{text}"
    );
}

#[test]
fn function_without_parameters_renders_empty_parentheses() {
    let text = hover_text("fun gre<|>et(): String = \"\"\n", "<|>");
    assert!(text.contains("fun greet(): String"), "{text}");
}

#[test]
fn plain_object_is_not_a_companion_because_another_object_is() {
    let source = "class K {\n    companion object Factory\n    object Pl<|>ain\n}\n";
    let text = hover_text(source, "<|>");
    assert!(text.contains("object Plain"), "{text}");
    assert!(!text.contains("companion"), "{text}");
}
