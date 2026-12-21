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

fn constructor_labels(help: &tower_lsp::lsp_types::SignatureHelp) -> Vec<String> {
    help.signatures
        .iter()
        .map(|signature| signature.label.clone())
        .collect()
}

/// JLS 15.9: the class named after `new` is looked up without its type
/// arguments, so a parameterised or diamond creation lists the same real
/// constructors as a raw one.
#[test]
fn constructor_help_ignores_explicit_type_arguments() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import java.util.ArrayList;
        class Sig {
            void m() { new ArrayList<String>(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let labels = constructor_labels(&help);
    assert_eq!(labels.len(), 3, "{labels:?}");
    assert!(labels.iter().any(|label| label == "ArrayList()"));
    assert!(labels
        .iter()
        .any(|label| label.starts_with("ArrayList(int ") || label.starts_with("ArrayList(int)")));
    assert!(labels
        .iter()
        .any(|label| label.contains("Collection<? extends E>")));
}

#[test]
fn constructor_help_ignores_diamond() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import java.util.ArrayList;
        class Sig {
            void m() { new ArrayList<>(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(help.signatures.len(), 3, "{:?}", constructor_labels(&help));
}

#[test]
fn constructor_help_for_multi_argument_type_arguments() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import java.util.HashMap;
        class Sig {
            void m() { new HashMap<String,Integer>(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let labels = constructor_labels(&help);
    assert!(labels.len() >= 3, "{labels:?}");
    assert!(
        labels.iter().all(|label| label.starts_with("HashMap(")),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label.contains("initialCapacity")),
        "{labels:?}"
    );
}

#[test]
fn constructor_help_for_user_generic_class_lists_its_constructors() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Box<T> {
            Box(T v) {}
            Box(T v, int n) {}
        }
        class Sig {
            void m() { new Box<String>("a", <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let labels = constructor_labels(&help);
    assert_eq!(labels, ["Box(T v)", "Box(T v, int n)"]);
    assert_eq!(help.active_parameter, Some(1));
    let active = help.active_signature.expect("active signature") as usize;
    assert_eq!(help.signatures[active].label, "Box(T v, int n)");
}

/// JLS 8.8.9: a class that declares no constructor has the implicit one.
#[test]
fn constructor_help_shows_the_implicit_constructor_of_a_class_without_any() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Plain<T> {}
        class Sig {
            void m() { new Plain<String>(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["Plain()"]);
}

/// A name that resolves to nothing has no constructors to show; inventing a
/// no-argument one would be a wrong answer.
#[test]
fn constructor_help_for_an_unknown_class_is_empty() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void m() { new NoSuchThing<String>(<|>); }
        }
        ",
    );
    let help = test.signature_help("Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

fn assert_lists_method(help: &tower_lsp::lsp_types::SignatureHelp, name: &str) {
    assert!(
        help.signatures
            .iter()
            .all(|signature| signature.label.contains(&format!(" {name}("))),
        "expected only `{name}` overloads: {:?}",
        constructor_labels(help)
    );
}

/// JLS 15.12 and 15.9: the innermost invocation whose argument list holds the
/// cursor is the one being typed, whatever encloses it.
#[test]
fn call_nested_in_constructor_arguments_wins() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Point { Point(int x, int y) {} }
        class Sig {
            void m() { new Point(Math.abs(<|>), 2); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_lists_method(&help, "abs");
    assert_eq!(help.active_parameter, Some(0));
}

#[test]
fn call_nested_in_second_constructor_argument_counts_its_own_arguments() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Point { Point(int x, int y) {} }
        class Sig {
            void m() { new Point(1, Math.max(2, <|>)); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_lists_method(&help, "max");
    assert_eq!(help.active_parameter, Some(1));
}

#[test]
fn call_inside_anonymous_class_body_wins() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void m() {
                new Runnable() { public void run() { Math.abs(<|>); } };
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_lists_method(&help, "abs");
}

#[test]
fn call_inside_lambda_in_constructor_arguments_wins() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void m() {
                new Thread(() -> { Math.abs(<|>); });
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_lists_method(&help, "abs");
}

#[test]
fn constructor_call_nested_in_constructor_arguments() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        import java.io.File;
        class Sig {
            void m() { new File(new File(<|>), "x"); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert!(help.signatures.iter().all(|s| s.label.starts_with("File(")));
    assert_eq!(help.active_parameter, Some(0));
}

/// The body of an anonymous class is not an argument of the `new`.
#[test]
fn no_signature_help_in_an_anonymous_class_body_outside_a_call() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void m() {
                new Runnable() { <|> };
            }
        }
        ",
    );
    let help = test.signature_help("Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

/// Past the closing parenthesis the call is finished.
#[test]
fn no_signature_help_after_the_closing_parenthesis() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Point { Point(int x, int y) {} }
        class Sig {
            void m() { new Point(1, 2)<|>; }
        }
        ",
    );
    let help = test.signature_help("Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

#[test]
fn no_signature_help_in_an_anonymous_class_body_inside_call_arguments() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void run(Runnable r, int n) {}
            void m() {
                run(new Runnable() { <|> }, 1);
            }
        }
        ",
    );
    let help = test.signature_help("Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

fn active_parameter_in(arguments: &str) -> Option<u32> {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        &format!(
            r#"
        import java.util.*;
        class Sig {{
            static String twice(String a, String b) {{ return a; }}
            static void v(String a, int... r) {{}}
            void m() {{ {arguments} }}
        }}
        "#
        ),
    );
    test.signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help")
        .active_parameter
}

/// The argument index is the number of top-level commas of the argument list
/// before the cursor. Commas inside type arguments, array initializers,
/// comments and nested calls are not separators (JLS 15.12.1).
#[test]
fn active_parameter_ignores_commas_in_generic_type_arguments() {
    assert_eq!(
        active_parameter_in(r#"twice(new HashMap<String, Integer>().toString(), <|>);"#),
        Some(1)
    );
}

#[test]
fn active_parameter_ignores_commas_in_array_initializers() {
    assert_eq!(
        active_parameter_in(r#"twice(new String[]{"a","b"}[0], <|>);"#),
        Some(1)
    );
}

#[test]
fn active_parameter_ignores_commas_in_comments() {
    assert_eq!(
        active_parameter_in(r#"twice("a" /* , , */, <|>);"#),
        Some(1)
    );
    assert_eq!(active_parameter_in("twice(\"a\" // , ,\n, <|>);"), Some(1));
}

#[test]
fn active_parameter_with_less_than_operators() {
    assert_eq!(
        active_parameter_in(r#"int a = 1; int b = 2; twice("" + (a < b), <|>);"#),
        Some(1)
    );
}

#[test]
fn active_parameter_counts_commas_in_the_string_literal_correctly() {
    assert_eq!(active_parameter_in(r#"twice("a,b", <|>);"#), Some(1));
    assert_eq!(active_parameter_in(r#"twice(",", ',', <|>);"#), Some(2));
}

/// JLS 8.4.1 and 15.12.2.4: arguments past the last parameter of a variable
/// arity method belong to that parameter.
#[test]
fn active_parameter_is_clamped_to_the_varargs_parameter() {
    assert_eq!(active_parameter_in(r#"v("a", 1, 2, 3, <|>);"#), Some(1));
}

#[test]
fn active_parameter_is_clamped_for_string_format() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Sig {
            void m() { String.format("%s", 1, 2, <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let active = &help.signatures[help.active_signature.expect("active") as usize];
    let count = active.parameters.as_ref().expect("parameters").len() as u32;
    assert!(
        help.active_parameter.expect("active parameter") < count,
        "{} / {help:?}",
        active.label
    );
}

#[test]
fn active_parameter_for_arrays_as_list_is_the_varargs_parameter() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import java.util.Arrays;
        class Sig {
            void m() { Arrays.asList(new int[]{1,2,3}, <|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(help.active_parameter, Some(0));
}

/// Too many arguments for a method that is not variable arity highlights
/// nothing rather than a parameter that does not exist.
#[test]
fn active_parameter_is_not_clamped_for_fixed_arity() {
    assert_eq!(active_parameter_in(r#"twice("a", "b", <|>);"#), Some(2));
}

/// JLS 6.4.1 and 7.5.3: a single-static-import declaration brings the
/// accessible static methods of that name into scope.
#[test]
fn static_single_import_lists_the_imported_overloads() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import static java.lang.Math.max;
        class Sig {
            void m() { max(1, <|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(help.signatures.len(), 4, "{:?}", constructor_labels(&help));
    assert_lists_method(&help, "max");
    assert_eq!(help.active_parameter, Some(1));
}

/// JLS 7.5.4: static-import-on-demand.
#[test]
fn static_on_demand_import_lists_user_methods() {
    let mut test = LspTest::new();
    test.add_file(
        "app/util/Helper.java",
        r"
        package app.util;
        public class Helper {
            public static String twice(String a, String b) { return a + b; }
            public static String twice(String a) { return a + a; }
            static String hidden(String a) { return a; }
            private static String secret(String a) { return a; }
        }
        ",
    );
    test.add_file(
        "app/Sig.java",
        r#"
        package app;
        import static app.util.Helper.*;
        class Sig {
            void m() { twice("a", <|>); hidden("x"); }
        }
        "#,
    );
    let help = test
        .signature_help("app/Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(
        constructor_labels(&help)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2
    );
    assert_lists_method(&help, "twice");
    assert_eq!(help.active_parameter, Some(1));
    let active = &help.signatures[help.active_signature.expect("active") as usize];
    assert!(active.label.contains("String a, "), "{}", active.label);
}

/// JLS 6.4.1: a method declared in the enclosing class shadows a static
/// import of the same name.
#[test]
fn a_member_method_shadows_the_static_import() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import static java.lang.Math.max;
        class Sig {
            int max(String only) { return 0; }
            void m() { max(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(
        constructor_labels(&help),
        ["int max(java.lang.String only)"]
    );
}

#[test]
fn static_import_of_another_name_does_not_leak() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        import static java.lang.Math.max;
        class Sig {
            void m() { min(<|>); }
        }
        ",
    );
    let help = test.signature_help("Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

#[test]
fn static_on_demand_import_skips_inaccessible_methods() {
    let mut test = LspTest::new();
    test.add_file(
        "app/util/Helper.java",
        r"
        package app.util;
        public class Helper {
            static String hidden(String a) { return a; }
            private static String secret(String a) { return a; }
        }
        ",
    );
    test.add_file(
        "app/Sig.java",
        r#"
        package app;
        import static app.util.Helper.*;
        class Sig {
            void m() { hidden(<|>); }
            void n() { secret("x"); }
        }
        "#,
    );
    let help = test.signature_help("app/Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

/// JLS 8.8.7.1: `this(...)` invokes a constructor of the same class and
/// `super(...)` one of the direct superclass.
#[test]
fn this_constructor_call_lists_the_constructors_of_the_class() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Sig {
            Sig(int a, String b) {}
            Sig(int a) {}
            Sig() { this(1, <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let mut labels = constructor_labels(&help);
    labels.sort();
    assert_eq!(
        labels,
        ["Sig()", "Sig(int a)", "Sig(int a, java.lang.String b)"]
    );
    assert_eq!(help.active_parameter, Some(1));
    let active = &help.signatures[help.active_signature.expect("active") as usize];
    assert_eq!(active.label, "Sig(int a, java.lang.String b)");
}

#[test]
fn super_constructor_call_lists_the_constructors_of_the_superclass() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Base {
            Base(int a, String b) {}
            Base(int a) {}
        }
        class Sig extends Base {
            Sig() { super(1, <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let mut labels = constructor_labels(&help);
    labels.sort();
    assert_eq!(labels, ["Base(int a)", "Base(int a, java.lang.String b)"]);
    assert_eq!(help.active_parameter, Some(1));
}

#[test]
fn super_constructor_call_of_a_jdk_superclass() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Sig extends RuntimeException {
            Sig() { super("x", <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert!(
        help.signatures
            .iter()
            .all(|signature| signature.label.starts_with("RuntimeException(")),
        "{:?}",
        constructor_labels(&help)
    );
    assert!(help.signatures.len() >= 4);
}

/// JLS 8.1.4: a class without an `extends` clause extends `Object`.
#[test]
fn super_constructor_call_defaults_to_object() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            Sig() { super(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["Object()"]);
}

/// In a nested class `this(` belongs to the nested class, not its outer one.
#[test]
fn this_constructor_call_in_a_nested_class_uses_the_nested_class() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            Sig(boolean outer) {}
            static class In {
                In(int a, int b) {}
                In() { this(1, <|>); }
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert!(help
        .signatures
        .iter()
        .all(|signature| signature.label.starts_with("In(")));
}

/// JLS 8.9.1: the arguments of an enum constant select one of the
/// constructors of the enum.
#[test]
fn enum_constant_arguments_list_the_enum_constructors() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        enum Level {
            LOW(1, <|>), HIGH(2, "high");
            Level(int rank, String label) {}
            Level(int rank) {}
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let mut labels = constructor_labels(&help);
    labels.sort();
    assert_eq!(
        labels,
        ["Level(int rank)", "Level(int rank, java.lang.String label)"]
    );
    assert_eq!(help.active_parameter, Some(1));
    let active = &help.signatures[help.active_signature.expect("active") as usize];
    assert_eq!(active.label, "Level(int rank, java.lang.String label)");
}

#[test]
fn enum_constant_with_a_class_body_still_shows_the_enum_constructors() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        enum Level {
            LOW(<|>) { void f() {} };
            Level(int rank) {}
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["Level(int rank)"]);
}

/// JLS 15.12.1: an unqualified method name is searched in each lexically
/// enclosing class, innermost first, and the first class with a member of
/// that name supplies all the candidates.
#[test]
fn outer_class_method_called_from_an_inner_class() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void outer(int a, int b) {}
            class In {
                void m() { outer(1, <|>); }
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["void outer(int a, int b)"]);
    assert_eq!(help.active_parameter, Some(1));
}

#[test]
fn method_the_outer_class_inherits_is_found_from_an_inner_class() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Base { void helper(String s) {} }
        class Sig extends Base {
            class Deep {
                class Deeper { void m() { helper(<|>); } }
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(
        constructor_labels(&help),
        ["void helper(java.lang.String s)"]
    );
}

#[test]
fn inner_class_method_hides_outer_overloads() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        class Sig {
            void pick(int a) {}
            void pick(int a, int b) {}
            class In {
                void pick(String s) {}
                void m() { pick(<|>); }
            }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["void pick(java.lang.String s)"]);
}

/// JLS 8.10.4: a record has a canonical constructor with one parameter per
/// component, whether declared or implicit.
#[test]
fn record_implicit_canonical_constructor() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        record Point(int x, int y) {}
        class Sig {
            void m() { new Point(1, <|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["Point(int x, int y)"]);
    assert_eq!(help.active_parameter, Some(1));
    assert_eq!(
        highlighted_parameters(&help.signatures[0]),
        ["int x", "int y"]
    );
}

#[test]
fn record_extra_constructors_do_not_hide_the_canonical_one() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        record R(String a, int b) {
            R(String a) { this(a, <|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    let mut labels = constructor_labels(&help);
    labels.sort();
    assert_eq!(labels, ["R(String a, int b)", "R(java.lang.String a)"]);
    assert_eq!(help.active_parameter, Some(1));
}

#[test]
fn record_with_declared_canonical_constructor_lists_it_once() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r"
        record P(int x, java.util.List<String> names) {
            P(int x, java.util.List<String> names) { this.x = x; this.names = names; }
        }
        class Sig {
            void m() { new P(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(help.signatures.len(), 1, "{:?}", constructor_labels(&help));
}

#[test]
fn record_with_compact_constructor_lists_the_canonical_one_once() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        record P(int x, int y) {
            P { if (x < 0) throw new IllegalArgumentException("x"); }
        }
        class Sig {
            void m() { new P(<|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["P(int x, int y)"]);
}

#[test]
fn generic_record_canonical_constructor_from_another_file() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Box.java",
        r"
        package p;
        public record Box<T>(T value, int count) {}
        ",
    );
    test.add_file(
        "q/Sig.java",
        r"
        package q;
        import p.Box;
        class Sig {
            void m() { new Box<String>(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("q/Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["Box(T value, int count)"]);
}

/// JLS 15.12.2.1: only accessible methods are potentially applicable, so a
/// method the caller cannot use is not an overload to show (JLS 6.6).
#[test]
fn package_private_jdk_overloads_are_not_listed() {
    let mut test = LspTest::new();
    test.add_file(
        "Sig.java",
        r#"
        class Sig {
            void m() { "".indexOf("x", <|>); }
        }
        "#,
    );
    let help = test
        .signature_help("Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert!(
        help.signatures
            .iter()
            .all(|signature| !signature.label.contains("srcCoder")),
        "{:?}",
        constructor_labels(&help)
    );
    assert!(!help.signatures.is_empty());
    let active = &help.signatures[help.active_signature.expect("active") as usize];
    assert!(!active.label.contains("srcCoder"), "{}", active.label);
}

#[test]
fn private_and_package_private_overloads_are_hidden_from_another_package() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Priv.java",
        r"
        package p;
        public class Priv {
            private void secret(int a) {}
            public void secret(String s) {}
            void pkg(int a) {}
            protected void prot(int a) {}
            public void shown(int a) {}
        }
        ",
    );
    test.add_file(
        "q/Sig.java",
        r"
        package q;
        class Sig {
            void m(p.Priv priv) { priv.secret(<|>); }
            void n(p.Priv priv) { priv.pkg(1); priv.prot(2); }
        }
        ",
    );
    let help = test
        .signature_help("q/Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(
        constructor_labels(&help),
        ["void secret(java.lang.String s)"]
    );
}

#[test]
fn a_method_with_no_accessible_overload_has_no_signature_help() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Priv.java",
        r"
        package p;
        public class Priv {
            void pkg(int a) {}
        }
        ",
    );
    test.add_file(
        "q/Sig.java",
        r"
        package q;
        class Sig {
            void m(p.Priv priv) { priv.pkg(<|>); }
        }
        ",
    );
    let help = test.signature_help("q/Sig.java", "<|>").expect("request");
    assert!(help.is_none(), "{help:?}");
}

/// JLS 6.6.1: private members are accessible anywhere inside the top level
/// type that encloses them, and package-private ones inside the package.
#[test]
fn nestmates_and_package_members_stay_visible() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Sig.java",
        r"
        package p;
        class Other { void pkg(int a) {} }
        class Sig {
            private void secret(int a) {}
            static class In {
                void m(Sig sig, Other other) { sig.secret(<|>); other.pkg(1); }
            }
        }
        ",
    );
    let help = test
        .signature_help("p/Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["void secret(int a)"]);
}

/// JLS 6.6.2.1: a subclass in another package reaches protected members of
/// its superclass.
#[test]
fn protected_methods_are_visible_in_a_subclass_of_another_package() {
    let mut test = LspTest::new();
    test.add_file(
        "p/Base.java",
        r"
        package p;
        public class Base {
            protected void prot(int a) {}
        }
        ",
    );
    test.add_file(
        "q/Sig.java",
        r"
        package q;
        class Sig extends p.Base {
            void m() { prot(<|>); }
        }
        ",
    );
    let help = test
        .signature_help("q/Sig.java", "<|>")
        .expect("request")
        .expect("signature help");
    assert_eq!(constructor_labels(&help), ["void prot(int a)"]);
}
