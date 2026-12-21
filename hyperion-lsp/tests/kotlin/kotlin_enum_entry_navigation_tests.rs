// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definition, hover and references on Kotlin enum entries, from a use and from
//! the entry's own declaration.

use crate::lsp_test_framework::{goto_response_to_locations, hover_to_text, LspTest};

const SOURCE: &str = r#"enum class Color {
    RED,
    GREEN,
    BLUE
}

enum class Level(val n: Int) {
    LOW(1),
    HIGH(2);

    fun twice() = n * 2
}

fun main() {
    val c = Color.RED
    println(Color.GR<|a>EEN)
    println(Level.LO<|b>W.twice())
    when (c) {
        Color.RE<|c>D -> 1
        Color.GREEN -> 2
        Color.BLUE -> 3
    }
}
"#;

fn project(source: &str) -> LspTest {
    let mut test = LspTest::new();
    test.add_file("Main.kt", source);
    test
}

fn definition_line(test: &mut LspTest, marker: &str) -> u32 {
    let locations =
        goto_response_to_locations(test.goto_definition("Main.kt", marker).expect("definition"));
    assert_eq!(locations.len(), 1, "marker {marker}: {locations:?}");
    locations[0].range.start.line
}

#[test]
fn definition_of_an_enum_entry_used_with_its_type() {
    let mut test = project(SOURCE);
    assert_eq!(definition_line(&mut test, "<|a>"), 2, "Color.GREEN");
    assert_eq!(definition_line(&mut test, "<|b>"), 7, "Level.LOW");
}

#[test]
fn definition_of_an_enum_entry_in_a_when_branch() {
    let mut test = project(SOURCE);
    assert_eq!(definition_line(&mut test, "<|c>"), 1, "Color.RED");
}

#[test]
fn hover_on_an_enum_entry_use() {
    let mut test = project(SOURCE);
    let hover = test
        .hover("Main.kt", "<|a>")
        .expect("hover request")
        .expect("hover result");
    let text = hover_to_text(&hover);
    assert!(text.contains("GREEN"), "{text}");
    assert!(text.contains("Color"), "{text}");
}

#[test]
fn hover_on_an_enum_entry_declaration() {
    let mut test = project(&SOURCE.replace("    GREEN,", "    GRE<|d>EN,"));
    let hover = test
        .hover("Main.kt", "<|d>")
        .expect("hover request")
        .expect("hover result");
    let text = hover_to_text(&hover);
    assert!(text.contains("GREEN"), "{text}");
}

#[test]
fn references_from_an_enum_entry_declaration() {
    let mut test = project(&SOURCE.replace("    GREEN,", "    GRE<|d>EN,"));
    let refs = test
        .find_references("Main.kt", "<|d>", false)
        .expect("references");
    let mut lines: Vec<u32> = refs.iter().map(|l| l.range.start.line).collect();
    lines.sort_unstable();
    // `println(Color.GREEN)` and the `when` branch.
    assert_eq!(lines, vec![15, 19], "{refs:?}");
}

#[test]
fn references_from_an_enum_entry_with_constructor_arguments() {
    let mut test = project(&SOURCE.replace("    LOW(1),", "    LO<|d>W(1),"));
    let refs = test
        .find_references("Main.kt", "<|d>", false)
        .expect("references");
    let lines: Vec<u32> = refs.iter().map(|l| l.range.start.line).collect();
    assert_eq!(lines, vec![16], "{refs:?}");
}

#[test]
fn references_of_an_entry_exclude_the_same_name_in_another_enum() {
    let source = "enum class Color { RED, GREEN }\nenum class Light { RE<|d>D, AMBER }\n\nfun main() {\n    println(Color.RED)\n    println(Light.RED)\n    println(Light.RED)\n}\n";
    let mut test = project(source);
    let refs = test
        .find_references("Main.kt", "<|d>", true)
        .expect("references");
    let mut lines: Vec<u32> = refs.iter().map(|l| l.range.start.line).collect();
    lines.sort_unstable();
    // The declaration in `Light` and its two uses, not `Color.RED` or `Color`'s own entry.
    assert_eq!(lines, vec![1, 5, 6], "{refs:?}");
}
