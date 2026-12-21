// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Regression tests for the native Kotlin formatter.
//!
//! The property that matters most: formatting never changes the token
//! sequence of a file (comments and string literal text included), and
//! formatting a second time changes nothing.

use hyperion_fmt::{format_kotlin_source, FormatConfig};
use hyperion_kotlin::SyntaxKind as K;

fn fmt(source: &str) -> String {
    format_kotlin_source(source, &FormatConfig::default())
        .unwrap_or_else(|err| panic!("format failed: {err:?}\n{source}"))
}

/// Non-whitespace tokens of `source`. Block comments are compared word by word
/// because the formatter re-indents their continuation lines.
fn tokens(source: &str) -> Vec<(K, String)> {
    let parsed = hyperion_kotlin::parse(source);
    let root = hyperion_kotlin::SyntaxNode::new_root(parsed.green_node);
    root.descendants_with_tokens()
        .filter_map(|el| match el {
            rowan::NodeOrToken::Token(t) if !matches!(t.kind(), K::WHITESPACE | K::EOF) => {
                let text = if t.kind() == K::BLOCK_COMMENT {
                    t.text().split_whitespace().collect::<Vec<_>>().join(" ")
                } else if t.kind() == K::LINE_COMMENT {
                    t.text().trim_end().to_string()
                } else {
                    t.text().to_string()
                };
                Some((t.kind(), text))
            }
            _ => None,
        })
        .collect()
}

/// Asserts that formatting keeps the token sequence and is idempotent.
fn assert_lossless_and_stable(source: &str) -> String {
    let once = fmt(source);
    assert_eq!(
        tokens(source),
        tokens(&once),
        "token sequence changed\n--- input ---\n{source}\n--- output ---\n{once}"
    );
    let twice = fmt(&once);
    assert_eq!(
        once, twice,
        "second format changed the text\n--- input ---\n{source}"
    );
    once
}

#[test]
fn parameter_modifiers_keep_their_separator() {
    let source = "fun a(vararg xs: String) = xs.size\n\
                  inline fun b(crossinline f: () -> Unit, noinline g: () -> Unit) {\n    f()\n    g()\n}\n";
    let out = assert_lossless_and_stable(source);
    assert!(out.contains("fun a(vararg xs: String)"), "{out}");
    assert!(out.contains("crossinline f: () -> Unit"), "{out}");
    assert!(out.contains("noinline g: () -> Unit"), "{out}");
}

#[test]
fn adjacent_word_tokens_keep_their_separator() {
    let source = "\
const val LIMIT = 10
tailrec fun gcd(a: Int, b: Int): Int = if (b == 0) a else gcd(b, a % b)
inline fun <reified T> typed(value: Any) = value is T
@JvmInline
value class Id(val raw: Int)
fun f(a: Int, b: Int) = a in 0..b
fun g(x: Any) = x is String && x !is CharSequence
val u = 5u
val v = 0xFFu
val w = 10UL
";
    let out = assert_lossless_and_stable(source);
    assert!(out.contains("const val LIMIT"), "{out}");
    assert!(out.contains("tailrec fun gcd"), "{out}");
    assert!(out.contains("inline fun <reified T> typed"), "{out}");
    assert!(out.contains("value class Id"), "{out}");
    // A numeric literal's suffix stays glued to the literal.
    assert!(out.contains("= 5u\n"), "{out}");
    assert!(out.contains("= 0xFFu\n"), "{out}");
    assert!(out.contains("= 10UL\n"), "{out}");
}

/// The text of a raw string is its value: trailing spaces, whitespace-only
/// lines and tabs inside `"""` must come out byte for byte.
#[test]
fn raw_string_text_is_unchanged() {
    let source =
        "val sql = \"\"\"\n    SELECT a, b   \n    FROM t\n      \n    WHERE x = 1\n    \"\"\"\n\
                  fun f() = \"\"\"\n\tindented\t\n\"\"\".trimIndent()\n";
    let out = assert_lossless_and_stable(source);
    assert!(
        out.contains("SELECT a, b   \n"),
        "trailing spaces lost: {out:?}"
    );
    assert!(
        out.contains("FROM t\n      \n"),
        "whitespace-only line lost: {out:?}"
    );
    assert!(out.contains("\tindented\t\n"), "tab line changed: {out:?}");
}

/// Kotlin coding conventions: a list that ends in a trailing comma keeps one
/// element per line, and `, )` is never printed.
#[test]
fn trailing_comma_keeps_one_element_per_line() {
    let source = "\
fun pairs(
    a: Int,
    b: Int,
): Int = a + b

fun use() {
    pairs(
        1,
        2,
    )
    val xs = listOf(
        1,
        2,
    )
}

class P(
    val x: Int,
    val y: Int,
)
";
    let out = assert_lossless_and_stable(source);
    assert!(!out.contains(", )"), "{out}");
    assert_eq!(out.trim_end(), source.trim_end(), "{out}");
}

#[test]
fn list_without_trailing_comma_still_collapses_when_it_fits() {
    let out = assert_lossless_and_stable(
        "fun f(\n    a: Int,\n    b: Int\n) = a\n\nval x = listOf(\n    1,\n    2\n)\n",
    );
    assert!(out.contains("fun f(a: Int, b: Int) = a"), "{out}");
    assert!(out.contains("val x = listOf(1, 2)"), "{out}");
}

/// A label and its loop, or a loose modifier and its declaration, stay on one
/// line: a newline before `@` would turn `outer` into a separate statement.
#[test]
fn labels_and_local_modifiers_stay_attached() {
    let source = "\
fun l(xs: List<Int>) {
    outer@
    while (true) {
        for (x in xs) {
            if (x > 1) break@outer
        }
    }
    loop@ for (i in 1..3) {
        for (j in 1..3) {
            if (j == 2) continue@loop
        }
    }
    lateinit var late: String
    val g = run lambda@{ return@lambda 1 }
    xs.forEach { x ->
        inner@ for (y in xs) {
            if (y == x) continue@inner
        }
        lateinit var z: String
    }
}
";
    let out = assert_lossless_and_stable(source);
    assert!(out.contains("outer@ while (true) {"), "{out}");
    assert!(out.contains("loop@ for (i in 1..3) {"), "{out}");
    assert!(out.contains("lateinit var late: String"), "{out}");
    assert!(out.contains("        inner@ for (y in xs) {"), "{out}");
    assert!(out.contains("        lateinit var z: String"), "{out}");
    assert!(out.contains("break@outer"), "{out}");
    assert!(out.contains("continue@loop"), "{out}");
    assert!(out.contains("return@lambda"), "{out}");
}

/// Snippets for the constructs the formatter has corrupted before. Each must
/// keep its token sequence and format to a fixed point.
#[test]
fn snippets_keep_their_tokens_and_are_idempotent() {
    let snippets = [
        "fun a(vararg xs: String) = xs.size\n",
        "inline fun b(crossinline f: () -> Unit, noinline g: () -> Unit) {\n    f()\n    g()\n}\n",
        "class C {\n    lateinit var name: String\n    private lateinit var other: Int\n    companion object {\n        const val ID = 1\n    }\n}\n",
        "tailrec fun fact(n: Int, acc: Long = 1): Long = if (n <= 1) acc else fact(n - 1, acc * n)\n",
        "inline fun <reified T> isA(x: Any) = x is T\n",
        "@JvmInline\nvalue class Name(val raw: String)\n",
        "fun f(xs: List<Int>) {\n    loop@ for (x in xs) {\n        if (x == 1) continue@loop\n        if (x == 2) break@loop\n    }\n    xs.forEach lit@{ if (it == 0) return@lit }\n}\n",
        "fun g() {\n    outer@\n    while (true) {\n        break@outer\n    }\n}\n",
        "val sql = \"\"\"\n    select *   \n\n      \n    from t   \n\"\"\".trimIndent()\n",
        "val x = \"\"\"   \"\"\"\nval y = \"\"\"a \n b\t\n\"\"\"\n",
        "fun p(\n    a: Int,\n    b: String,\n) = Unit\n",
        "fun q() {\n    foo(\n        1,\n        2,\n    )\n    val l = listOf(\n        \"a\",\n        \"b\",\n    )\n}\n",
        "class D(\n    val a: Int,\n    val b: Int,\n)\n",
        "fun r(a: Int, b: Int) = a + b\nval s = r(1, 2)\n",
    ];
    for source in snippets {
        assert_lossless_and_stable(source);
    }
}

/// A formatted file formats to itself and keeps its tokens.
fn assert_fixed_point(source: &str) {
    let out = assert_lossless_and_stable(source);
    assert_eq!(out, source, "formatting changed an already formatted file");
}

#[test]
fn kdoc_stays_directly_above_its_declaration() {
    assert_fixed_point(
        "\
class A {
    fun a() {}

    /**
     * Doc one.
     */
    fun b() {}

    val p = 1

    /**
     * Doc two.
     */
    val q = 2

    /**
     * Doc three.
     */
    fun c() {}

    val r = 3
    /** No blank line in the source, none in the output. */
    val s = 4
}
",
    );
}

#[test]
fn blank_line_after_a_trailing_line_comment_is_kept() {
    assert_fixed_point(
        "\
class A {
    val x = 1 // one

    val y = 2 // two
    val z = 3
}

fun f() {
    val a = 1 // one

    val b = 2
}
",
    );
}

#[test]
fn comments_in_parameter_and_argument_lists_keep_the_indentation() {
    assert_fixed_point(
        "\
class A {
    fun g(
        p: Int, // param comment
        q: String,
    ) {}
}

fun h() = A(
    a = 1, // a
    b = 2,
)

val list = listOf(
    1, // one
    2, // two
)

class Foo(
    val a: Int, // first
    val b: Int, /* second */
)
",
    );
}

#[test]
fn blank_lines_around_the_package_and_imports_follow_the_source() {
    assert_fixed_point(
        "\
package demo // pkg

import kotlin.math.max // imp

/** KDoc for [Foo]. */
class Foo

// license-style comment

// second block
val x = 1
",
    );
}

#[test]
fn trailing_comments_in_when_arms_keep_the_closing_brace() {
    assert_fixed_point(
        "\
fun f(z: Int): Int {
    return when (z) {
        1 -> 10 // ten
        // before two
        2 -> 20
        else -> 0 // other
    }
}
",
    );
}

/// The parameters of a lambda stay on the line of its opening brace.
#[test]
fn lambda_parameters_stay_on_the_opening_line() {
    assert_fixed_point(
        "\
fun a() {
    f(x) { p ->
        println(p)
    }
    g { q, r ->
        println(q)
        println(r)
    }
}
",
    );
    let out = assert_lossless_and_stable("fun a() {\n    h { x ->\n    }\n}\n");
    assert!(out.contains("h { x -> }"), "{out}");
}

/// Calls with lambda arguments wrap like any other call: one argument per line
/// when they do not fit, and a second pass changes nothing.
#[test]
fn argument_lists_with_lambdas_wrap_and_are_idempotent() {
    let source = "\
fun a(modifier: Modifier, onBack: () -> Unit) {
    Scaffold(
        modifier = modifier.fillMaxSize(),
        snackbarHost = { SnackbarHost(snackbarHostState) },
        topBar = { TaskDetailTopAppBar(onBack = onBack, onDelete = viewModel::deleteTask) },
        floatingActionButton = {
            SmallFloatingActionButton(onClick = { onEditTask(viewModel.taskId) }) {
                Icon(Icons.Filled.Edit, stringResource(id = R.string.edit_task))
            }
        },
    ) { paddingValues ->
        println(paddingValues)
    }
}
";
    let out = assert_lossless_and_stable(source);
    assert_eq!(out, source);
    assert!(out.lines().all(|line| line.chars().count() <= 100), "{out}");
}

/// The angle brackets of a type in `is Array<*> ->` must not be spaced like
/// comparison operators: `Array < * >` does not parse.
#[test]
fn type_arguments_in_when_type_tests_stay_tight() {
    assert_fixed_point(
        "\
fun f(x: Any) = when (x) {
    is Array<*> -> 1
    is List<String> -> 2
    is Map<String, List<Int>> -> 3
    else -> 4
}
",
    );
}

#[test]
fn annotated_function_type_does_not_turn_into_annotation_arguments() {
    let result = assert_lossless_and_stable("fun run(input: @A (@B Int) -> String) {}");
    assert!(result.contains("@A (@B Int) -> String"), "{result}");
}

#[test]
fn long_lambda_breaks_before_its_nested_call_and_indents_its_block() {
    let result = assert_lossless_and_stable("fun demo() { collectionOfValues.forEach { currentValue -> reallyLongFunctionName(firstParameter, secondParameter, currentValue, lastParameter) } }");
    assert!(
        result.contains("currentValue ->\n        reallyLongFunctionName("),
        "{result}"
    );
    assert_lossless_and_stable("fun demo() { values.map { if (it) { 1 } else { 2 } } }");
    assert_lossless_and_stable("class Outer { inner\n// note\nclass Inner }");
}

#[test]
fn property_bodies_cannot_become_infix_calls_or_loose_tokens() {
    let result = assert_lossless_and_stable("class C {\nvar ready = false\nget() = field && active\nprivate set\nval items: List<Int>\nfield = mutableListOf(1)\n}");
    assert!(
        result.contains("false\n        get() = field && active\n        private set"),
        "{result}"
    );
    assert!(
        result.contains("List<Int>\n        field = mutableListOf(1)"),
        "{result}"
    );
}

#[test]
fn jump_expressions_prefix_operators_and_when_conditions_keep_their_boundaries() {
    let result = assert_lossless_and_stable("fun f() {\nval x = if (flag) a ?: return else b\nnext.run()\ns += 'x'\n++index\n--count\nwhen (x) {\nin 1..3 -> x - 1\nin 4..6 -> x + 1\n!in 7..8 -> 0\nelse -> 2\n}\n}");
    assert!(result.contains("return else b\n    next.run()"), "{result}");
    assert!(result.contains("'x'\n    ++index\n    --count"), "{result}");
    assert!(
        result.contains("x - 1\n        in 4..6") && result.contains("x + 1\n        !in"),
        "{result}"
    );
}
