// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Member completion through a method whose declared return type comes from an on-demand
//! import. The receiver's type is `java.util.List`, not a class in the file's package.

use crate::lsp_test_framework::LspTest;

#[test]
fn members_of_a_call_result_typed_through_a_wildcard_import_are_offered() {
    let mut test = LspTest::new();
    test.add_file(
        "Test.java",
        r"
            import java.util.*;
            class Test {
                List<String> names() { return null; }
                void m() {
                    names().<cur>
                }
            }
        ",
    );

    let result = test.completion("Test.java", "<cur>");
    assert!(result.is_ok(), "Completion failed: {:?}", result.err());
    let labels: Vec<String> = result.unwrap().into_iter().map(|item| item.label).collect();
    assert!(
        labels.iter().any(|label| label == "size"),
        "List members should be offered. Got: {labels:?}"
    );
}

/// The labels offered at `<cur>` in `body`, a method body of a class in package `app`
/// whose file has only the on-demand imports in `imports`.
fn labels_with_wildcard_imports(imports: &str, parameters: &str, body: &str) -> Vec<String> {
    let mut test = LspTest::new();
    test.add_file(
        "app/Test.java",
        &format!(
            "package app;\n{imports}\npublic class Test {{\n    void m({parameters}) {{\n        {body}\n    }}\n}}\n"
        ),
    );
    let result = test.completion("app/Test.java", "<cur>");
    assert!(result.is_ok(), "Completion failed: {:?}", result.err());
    result.unwrap().into_iter().map(|item| item.label).collect()
}

/// Several JDK classes share the simple names `Map`, `List`, `Scanner` and `Iterator`. A
/// variable whose declared type is named through `import java.util.*;` has the `java.util`
/// type, whatever else in the index carries the same simple name.
#[test]
fn a_variable_typed_through_a_wildcard_import_offers_the_imported_types_members() {
    let cases = [
        ("Map<String, String> mm", "mm.<cur>", "containsKey"),
        ("Scanner sc", "sc.<cur>", "nextLine"),
        ("Iterator<String> it", "it.<cur>", "hasNext"),
        ("Deque<String> dq", "dq.<cur>", "peekFirst"),
        ("Collection<String> co", "co.<cur>", "removeIf"),
    ];
    for (parameters, body, expected) in cases {
        let labels = labels_with_wildcard_imports("import java.util.*;", parameters, body);
        assert!(
            labels.iter().any(|label| label == expected),
            "`{body}` with `{parameters}` should offer `{expected}`. Got: {labels:?}"
        );
    }
}

#[test]
fn wildcard_imports_of_other_packages_type_local_variables_too() {
    let cases = [
        (
            "import java.nio.file.*;",
            "Path p = null; p.<cur>",
            "getFileName",
        ),
        (
            "import java.util.concurrent.*;",
            "ExecutorService ex = null; ex.<cur>",
            "shutdownNow",
        ),
        (
            "import java.util.function.*;",
            "Function<String, String> f = null; f.<cur>",
            "andThen",
        ),
        (
            "import java.io.*;",
            "Reader r = null; r.<cur>",
            "transferTo",
        ),
    ];
    for (imports, body, expected) in cases {
        let labels = labels_with_wildcard_imports(imports, "", body);
        assert!(
            labels.iter().any(|label| label == expected),
            "`{body}` under `{imports}` should offer `{expected}`. Got: {labels:?}"
        );
    }
}

/// A type of the file's own package hides a type that is only imported on demand
/// (JLS 6.4.1), so the wildcard import must not win there.
#[test]
fn a_same_package_type_hides_a_wildcard_imported_one() {
    let mut test = LspTest::new();
    test.add_file(
        "app/Scanner.java",
        "package app;\npublic class Scanner {\n    public void scanLocally() {}\n}\n",
    );
    test.add_file(
        "app/Test.java",
        "package app;\nimport java.util.*;\npublic class Test {\n    void m(Scanner sc) {\n        sc.<cur>\n    }\n}\n",
    );
    let result = test.completion("app/Test.java", "<cur>");
    assert!(result.is_ok(), "Completion failed: {:?}", result.err());
    let labels: Vec<String> = result.unwrap().into_iter().map(|item| item.label).collect();
    assert!(
        labels.iter().any(|label| label == "scanLocally"),
        "The same-package Scanner should be the receiver type. Got: {labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label == "nextLine"),
        "java.util.Scanner is hidden by app.Scanner. Got: {labels:?}"
    );
}
