// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Legal but rarely written syntax must neither produce errors nor change the
//! meaning of the code around it.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::DiagnosticSeverity;

fn error_messages(source: &str) -> Vec<String> {
    let mut test = LspTest::new();
    test.add_file("pkg/Main.java", source);
    test.into_shared_context()
        .expect("workspace")
        .diagnostics("pkg/Main.java")
        .expect("diagnostics")
        .into_iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .map(|d| d.message)
        .collect()
}

/// JLS §8.4: `int[] arrf()[]` declares a method that returns `int[][]`.
#[test]
fn dimensions_after_the_parameter_list_belong_to_the_return_type() {
    let errors = error_messages(
        r#"package pkg;

public class Main {
    static int[] arrf()[] { return new int[1][1]; }

    static int total() {
        int[][] grid = arrf();
        return grid[0][0] + arrf()[0][0];
    }
}
"#,
    );
    assert!(errors.is_empty(), "{errors:?}");
}

/// JLS §15.9: explicit constructor type arguments precede the class name.
#[test]
fn explicit_constructor_type_arguments_are_accepted() {
    let errors = error_messages(
        r#"package pkg;

public class Main {
    static class G<T> {
        <U> G(U u, T t) {}
    }

    G<String> g = new <Integer>G<String>(1, "s");
}
"#,
    );
    assert!(errors.is_empty(), "{errors:?}");
}

/// JLS §6.1, §15.27.1: `_` declares no variable, so lambda parameters,
/// locals and catch parameters named `_` can repeat.
#[test]
fn unnamed_variables_can_repeat() {
    let errors = error_messages(
        r#"package pkg;

import java.util.List;
import java.util.function.BiFunction;

public class Main {
    int f(List<String> xs) {
        BiFunction<Integer, Integer, Integer> add = (_, _) -> 1;
        int count = 0;
        for (var _ : xs) {
            count++;
        }
        for (var _ : xs) {
            count++;
        }
        try {
            count++;
        } catch (RuntimeException _) {
            count--;
        }
        return add.apply(1, 2) + count;
    }
}
"#,
    );
    assert!(errors.is_empty(), "{errors:?}");
}
