// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Signature help: label offsets, constructor lookup, call nesting, argument
//! counting and call forms that have no receiver.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::{ParameterLabel, SignatureInformation};

/// The text each parameter's label offsets select, measured in UTF-16 code
/// units as LSP 3.17 requires for `ParameterInformation.label`.
fn highlighted_parameters(signature: &SignatureInformation) -> Vec<String> {
    let units: Vec<u16> = signature.label.encode_utf16().collect();
    let open = units
        .iter()
        .position(|unit| *unit == u16::from(b'('))
        .expect("label has a parameter list") as u32;
    signature
        .parameters
        .as_ref()
        .expect("parameters")
        .iter()
        .map(|parameter| match &parameter.label {
            ParameterLabel::LabelOffsets([start, end]) => {
                assert!(
                    *start > open,
                    "parameter span starts in the name part of {:?}",
                    signature.label
                );
                String::from_utf16(&units[*start as usize..*end as usize]).expect("valid utf-16")
            }
            ParameterLabel::Simple(text) => text.clone(),
        })
        .collect()
}

/// JLS 8.4.1: a parameter is `Type name`. The client underlines the span the
/// offsets select, so it must be the parameter and not the same text in the
/// return type or method name.
#[test]
fn parameter_offsets_skip_return_type_and_method_name() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            int get(int g) { return g; }
            String str(String s) { return s; }
            void m() { get(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let signature = &help.signatures[0];
    assert_eq!(signature.label, "int get(int g)");
    assert_eq!(highlighted_parameters(signature), ["int g"]);
    assert_eq!(
        signature.parameters.as_ref().expect("parameters")[0].label,
        ParameterLabel::LabelOffsets([8, 13])
    );
}

#[test]
fn parameter_offsets_for_math_abs_select_the_parameter() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void m() { Math.abs(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let abs_double = help
        .signatures
        .iter()
        .find(|signature| signature.label.contains("(double"))
        .expect("abs(double)");
    assert_eq!(highlighted_parameters(abs_double), ["double a"]);
}

#[test]
fn parameter_offsets_for_string_format_skip_the_qualified_return_type() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Sig {
            void m() { String.format("x", <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    for signature in &help.signatures {
        let open = signature
            .label
            .encode_utf16()
            .position(|unit| unit == u16::from(b'('))
            .expect("paren") as u32;
        let ParameterLabel::LabelOffsets([start, _]) =
            signature.parameters.as_ref().expect("parameters")[0].label
        else {
            panic!("offsets expected: {signature:?}")
        };
        assert!(
            start > open,
            "first parameter starts inside the name part: {}",
            signature.label
        );
    }
    let two_params = help
        .signatures
        .iter()
        .find(|signature| {
            signature.label.contains("Object... args") && !signature.label.contains("Locale")
        })
        .expect("format(String, Object...)");
    assert_eq!(
        highlighted_parameters(two_params),
        ["java.lang.String format", "java.lang.Object... args"]
    );
}

/// Offsets count UTF-16 code units, not UTF-8 bytes.
#[test]
fn parameter_offsets_count_utf16_units_for_non_ascii_names() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void größe(int größe, int é) {}
            void m() { größe(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let signature = &help.signatures[0];
    assert_eq!(signature.label, "void größe(int größe, int é)");
    assert_eq!(highlighted_parameters(signature), ["int größe", "int é"]);
    assert_eq!(
        signature.parameters.as_ref().expect("parameters")[1].label,
        ParameterLabel::LabelOffsets([22, 27])
    );
}

/// Constructor labels have no return type, but the same rule applies: a
/// parameter whose text repeats the class name must not match inside it.
#[test]
fn constructor_parameter_offsets_skip_the_class_name() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            Sig(Sig other) {}
            void m() { new Sig(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let signature = help
        .signatures
        .iter()
        .find(|signature| signature.label.contains("other"))
        .expect("Sig(Sig other)");
    assert_eq!(highlighted_parameters(signature), ["Sig other"]);
}
