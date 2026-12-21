// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! `obj.` completion on a Kotlin class declared in the workspace: functions
//! are methods that insert a call, properties stay properties.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, InsertTextFormat};

fn members(source: &str) -> Vec<CompletionItem> {
    let mut test = LspTest::new();
    test.add_file("Main.kt", source);
    test.completion("Main.kt", "<|>").expect("completion")
}

fn item<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    items
        .iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("no completion item {label:?}"))
}

const SOURCE: &str = "class Foo {\n    fun bar(x: Int, label: String) = x\n    val v = 1\n    fun baz() {}\n}\n\nfun use(f: Foo) {\n    f.<|>\n}\n";

#[test]
fn member_functions_are_methods() {
    let items = members(SOURCE);
    assert_eq!(item(&items, "bar").kind, Some(CompletionItemKind::METHOD));
    assert_eq!(item(&items, "baz").kind, Some(CompletionItemKind::METHOD));
    assert_eq!(item(&items, "v").kind, Some(CompletionItemKind::PROPERTY));
}

#[test]
fn member_functions_insert_a_call_with_parameter_placeholders() {
    let items = members(SOURCE);
    let bar = item(&items, "bar");
    assert_eq!(
        bar.insert_text.as_deref(),
        Some("bar(${1:x}, ${2:label})$0")
    );
    assert_eq!(bar.insert_text_format, Some(InsertTextFormat::SNIPPET));
    let baz = item(&items, "baz");
    assert_eq!(baz.insert_text.as_deref(), Some("baz()"));
}

#[test]
fn properties_insert_just_their_name() {
    let items = members(SOURCE);
    let v = item(&items, "v");
    assert_eq!(v.insert_text.as_deref(), Some("v"));
    assert_eq!(v.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
}
