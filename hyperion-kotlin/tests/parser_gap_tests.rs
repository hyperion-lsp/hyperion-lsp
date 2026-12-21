// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Valid Kotlin that the parser used to reject, and the lexer forms behind it.
//!
//! Each construct is checked three ways: the valid forms give no parse errors and the
//! tree round-trips the source, a malformed neighbour (the construct cut off halfway)
//! gives an error, and every input terminates within a wall-clock budget.

use hyperion_kotlin::lexer::Lexer;
use hyperion_kotlin::parser::Parser;
use hyperion_kotlin::syntax::SyntaxKind;
use hyperion_kotlin::SyntaxNode;
use std::sync::mpsc;
use std::time::Duration;

const BUDGET: Duration = Duration::from_millis(1000);

struct Outcome {
    errors: Vec<String>,
    root: SyntaxNode,
}

/// Parse on a worker thread so a parser that loops forever fails the test instead of
/// hanging it.
fn parse_guarded(src: &str) -> Outcome {
    let owned = src.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let tokens = Lexer::new(&owned).collect();
        let (green, errors) = Parser::parse(tokens);
        let errors = errors.iter().map(ToString::to_string).collect();
        // `SyntaxNode` is not `Send`, so only the green node crosses the channel.
        let _ = tx.send((green, errors));
    });
    match rx.recv_timeout(BUDGET) {
        Ok((green, errors)) => Outcome {
            errors,
            root: SyntaxNode::new_root(green),
        },
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("parser did not terminate within {BUDGET:?} on {src:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("parser panicked on {src:?}"),
    }
}

/// Valid code: no errors, and the tree's text equals the input.
fn assert_clean(src: &str) -> SyntaxNode {
    let outcome = parse_guarded(src);
    assert_eq!(
        outcome.root.text().to_string(),
        src,
        "tree must round-trip {src:?}"
    );
    assert!(
        outcome.errors.is_empty(),
        "unexpected parse errors for {src:?}: {:?}",
        outcome.errors
    );
    outcome.root
}

/// Broken code: must terminate, round-trip and report at least one error.
fn assert_broken(src: &str) {
    let outcome = parse_guarded(src);
    assert_eq!(
        outcome.root.text().to_string(),
        src,
        "tree must round-trip {src:?}"
    );
    assert!(
        !outcome.errors.is_empty(),
        "expected a parse error for {src:?}"
    );
}

fn tokens(src: &str) -> Vec<(SyntaxKind, String)> {
    Lexer::new(src)
        .filter(|(kind, _, _)| !kind.is_trivia())
        .map(|(kind, text, _)| (kind, text.to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// Unsigned integer literals (Kotlin spec, "Unsigned integer literals")
// ---------------------------------------------------------------------------

#[test]
fn unsigned_literals_are_one_token() {
    for (src, kind) in [
        ("5u", SyntaxKind::INT_LITERAL),
        ("5U", SyntaxKind::INT_LITERAL),
        ("0xFFU", SyntaxKind::INT_LITERAL),
        ("0xce94U", SyntaxKind::INT_LITERAL),
        ("0b1010u", SyntaxKind::INT_LITERAL),
        ("1_000u", SyntaxKind::INT_LITERAL),
        ("10UL", SyntaxKind::LONG_LITERAL),
        ("12uL", SyntaxKind::LONG_LITERAL),
        ("0xFFuL", SyntaxKind::LONG_LITERAL),
        ("0b11UL", SyntaxKind::LONG_LITERAL),
        ("1_000_000uL", SyntaxKind::LONG_LITERAL),
    ] {
        assert_eq!(tokens(src), vec![(kind, src.to_string())], "lexing {src:?}");
    }
}

#[test]
fn signed_literals_keep_their_kinds() {
    assert_eq!(tokens("5")[0].0, SyntaxKind::INT_LITERAL);
    assert_eq!(tokens("5L")[0].0, SyntaxKind::LONG_LITERAL);
    assert_eq!(tokens("0xFFL")[0].0, SyntaxKind::LONG_LITERAL);
    assert_eq!(tokens("5.0f")[0].0, SyntaxKind::FLOAT_LITERAL);
}

#[test]
fn unsigned_literal_stops_before_a_member_call() {
    let toks = tokens("200U.toUByte()");
    assert_eq!(toks[0], (SyntaxKind::INT_LITERAL, "200U".to_string()));
    assert_eq!(toks[1].0, SyntaxKind::DOT);
}

#[test]
fn unsigned_literals_parse_in_every_position() {
    for src in [
        "val a = 0xce94U",
        "val b = 200U.toUByte()",
        "val c = 5u",
        "val d = 10UL",
        "val e = 0b101u",
        "val f = 1_000u",
        "val g: ULong = 12uL",
        "annotation class ValueTags(val t: ULong)\n@ValueTags(12uL)\nval a: ULong = 1u\n",
        "fun f(x: UInt = 3u) = x + 1u",
        "fun f() { for (i in 0u..10u) {} }",
    ] {
        assert_clean(src);
    }
}

#[test]
fn unsigned_literal_cut_off_halfway_is_an_error() {
    assert_broken("@ValueTags(12uL");
}

// ---------------------------------------------------------------------------
// Callable references at the start of an expression (`::foo`, `!::l.isInitialized`)
// ---------------------------------------------------------------------------

#[test]
fn callable_reference_after_prefix_operator_parses() {
    for src in [
        "class V {\n    lateinit var l: String\n    var data: Any? = null\n    fun f(event: Any): Boolean {\n        if (!::l.isInitialized || data == null) return false\n        return true\n    }\n}\n",
        "fun f() { if (!::l.isInitialized) return }",
        "fun f() = !::l.isInitialized",
        "fun f() = !::l.isInitialized && ready",
    ] {
        assert_clean(src);
    }
}

#[test]
fn bare_callable_references_parse() {
    for src in [
        "val r = ::foo",
        "fun f() { run(::foo) }",
        "fun f() = xs.map(::transform)",
        "fun f() { val g = ::Foo }",
        "fun f() { if (::l.isInitialized) {} }",
        "fun f() { val p = ::prop.name }",
        "val r = this::foo",
        "val r = Foo::bar",
    ] {
        assert_clean(src);
    }
}

#[test]
fn callable_reference_without_target_is_an_error() {
    assert_broken("val r = ::");
    assert_broken("fun f() = !::");
    assert_broken("fun f() { if (!::");
}

// ---------------------------------------------------------------------------
// Collection literals as annotation parameter defaults and annotation arguments
// ---------------------------------------------------------------------------

#[test]
fn collection_literal_parameter_defaults_parse() {
    for src in [
        "annotation class A(val kinds: Array<String> = [])",
        "annotation class A(val kinds: Array<String> = [\"a\", \"b\"])",
        "annotation class A(val kinds: Array<String> = [\"a\",], val n: Int = 1)",
        "annotation class A(val types: Array<KClass<*>> = [X::class, Y::class])",
        "annotation class A(val xs: IntArray = [1, 2, 3], val flag: Boolean = false)",
        "annotation class A(\n    val kinds: Array<String> = [],\n    val other: Array<String> = [],\n)",
    ] {
        assert_clean(src);
    }
}

#[test]
fn collection_literal_annotation_arguments_parse() {
    for src in [
        "@A(kinds = [\"a\", \"b\"])\nclass C",
        "@A(kinds = [])\nclass C",
        "@A([\"a\", \"b\"])\nclass C",
        "@A(kinds = [X::class], other = [[\"a\"]])\nclass C",
    ] {
        assert_clean(src);
    }
}

#[test]
fn collection_literal_cut_off_halfway_is_an_error() {
    assert_broken("annotation class A(val kinds: Array<String> = [");
    assert_broken("annotation class A(val kinds: Array<String> = [\"a\", )");
    assert_broken("@A(kinds = [\"a\"");
}

// ---------------------------------------------------------------------------
// Annotated type parameters (`fun <@TA T> bar(input: T)`)
// ---------------------------------------------------------------------------

#[test]
fn annotated_type_parameters_parse() {
    for src in [
        "@Target(AnnotationTarget.TYPE_PARAMETER)\nannotation class TA\nfun <@TA T> bar(input: T): T = input\n",
        "fun <@TA T, @TB U> f(a: T, b: U) {}",
        "fun <@TA @TB T> f(a: T) {}",
        "fun <@TA(1) T : Comparable<T>> f(a: T) {}",
        "fun <@TA out T> f(a: List<T>) {}",
        "inline fun <@TA reified T> f() {}",
        "class C<@TA T, in @TB U>",
        "interface I<@pkg.TA T>",
        "val <@TA T> List<T>.first: T get() = this[0]",
        "fun <T, @TA U> f(a: T, b: U) {}",
    ] {
        assert_clean(src);
    }
}

#[test]
fn annotated_type_parameter_keeps_its_name() {
    // The annotation's identifier must not be taken for the parameter's name.
    let root = assert_clean("fun <@TA T> bar(input: T) {}");
    let param = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::TYPE_PARAMETER)
        .expect("a type parameter node");
    let name = param
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| token.kind() == SyntaxKind::IDENT)
        .map(|token| token.text().to_string());
    assert_eq!(name.as_deref(), Some("T"));
}

#[test]
fn annotated_type_parameter_cut_off_halfway_is_an_error() {
    assert_broken("fun <@TA");
    assert_broken("fun <@TA T");
    assert_broken("fun <@");
    assert_broken("class C<@TA T,");
}

// ---------------------------------------------------------------------------
// `suspend` applied to a parenthesised function type
// ---------------------------------------------------------------------------

#[test]
fn suspend_parenthesised_function_type_with_receiver_parses() {
    for src in [
        "fun testCancellation(\n    execute: suspend (CircuitBreaker.(suspend () -> Unit) -> Unit),\n    n: Int\n) {}\nclass CircuitBreaker\n",
        "fun f(g: suspend (String.() -> Unit)) {}",
        "fun f(g: suspend ((Int) -> Int)) {}",
        "fun f(g: suspend (() -> Unit)?) {}",
        "val g: suspend (CircuitBreaker.(suspend () -> Unit) -> Unit) = x",
        "fun f(g: List<suspend (Int) -> Unit>) {}",
    ] {
        assert_clean(src);
    }
}

#[test]
fn plain_suspend_function_types_still_parse() {
    for src in [
        "fun f(g: suspend () -> Unit) {}",
        "fun f(g: suspend (Int, String) -> Unit) {}",
        "fun f(g: suspend CoroutineScope.() -> Unit) {}",
        "fun f(g: suspend (Int) -> Unit, h: Int) {}",
        "fun f(g: (suspend () -> Unit) -> Unit) {}",
    ] {
        assert_clean(src);
    }
}

#[test]
fn suspend_parenthesised_type_cut_off_halfway_is_an_error() {
    assert_broken("fun f(g: suspend (");
    assert_broken("fun f(g: suspend (String.(");
    assert_broken("fun f(g: suspend (CircuitBreaker.(suspend () -> Unit) -> Unit");
}

// ---------------------------------------------------------------------------
// `when` guard conditions (Kotlin 2.2: `is String if flag -> 1`)
// ---------------------------------------------------------------------------

fn when_guards(root: &SyntaxNode) -> Vec<String> {
    root.descendants()
        .filter(|n| n.kind() == SyntaxKind::WHEN_GUARD)
        // The node keeps the whitespace that follows the expression.
        .map(|n| n.text().to_string().trim_end().to_string())
        .collect()
}

#[test]
fn when_guard_parses_into_the_entry() {
    let root = assert_clean(
        "fun g(s: Any, flag: Boolean) = when (s) {\n    is String if flag -> 1\n    else -> 0\n}\n",
    );
    assert_eq!(when_guards(&root), vec!["if flag".to_string()]);
    // The guard belongs to its entry, not to the `when`.
    let entry = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::WHEN_ENTRY)
        .expect("a when entry");
    assert!(entry
        .children()
        .any(|child| child.kind() == SyntaxKind::WHEN_GUARD));
}

#[test]
fn when_guard_forms_parse() {
    for (src, guard) in [
        (
            "fun f(x: Any) = when (x) { is String if x.length > 3 -> 1 else -> 0 }",
            "if x.length > 3",
        ),
        (
            "fun f(x: Any, a: Boolean, b: Boolean) = when (x) { is Int if a && b -> 1 else -> 0 }",
            "if a && b",
        ),
        (
            "fun f(x: Any) = when (x) { is String if check(x) -> 1 else -> 0 }",
            "if check(x)",
        ),
        (
            "fun f(x: Any) = when (x) { is String if (x.isEmpty()) -> 1 else -> 0 }",
            "if (x.isEmpty())",
        ),
        (
            "fun f(x: Any) = when (x) { 1 if flag -> 1 else -> 0 }",
            "if flag",
        ),
        (
            "fun f(x: Int) = when (x) { in 1..5 if flag -> 1 else -> 0 }",
            "if flag",
        ),
        (
            "fun f(x: Any) = when (x) { !is String if flag -> 1 else -> 0 }",
            "if flag",
        ),
        (
            "fun f(x: Any) = when (x) {\n    is String\n        if flag -> 1\n    else -> 0\n}",
            "if flag",
        ),
        (
            "fun f(x: Any) = when (x) { is String if flag -> { 1 } else -> 0 }",
            "if flag",
        ),
        (
            "fun f(x: Any) = when { x is String if flag -> 1 else -> 0 }",
            "if flag",
        ),
    ] {
        let root = assert_clean(src);
        assert_eq!(
            when_guards(&root),
            vec![guard.to_string()],
            "guard of {src:?}"
        );
    }
}

#[test]
fn when_without_guards_has_no_guard_nodes() {
    let root = assert_clean(
        "fun f(x: Any) = when (x) {\n    is String -> if (x.isEmpty()) 1 else 2\n    1, 2 -> 3\n    else -> 0\n}\n",
    );
    assert!(when_guards(&root).is_empty());
}

#[test]
fn if_still_starts_an_expression_elsewhere() {
    for src in [
        "fun f(x: Boolean) = if (x) 1 else 2",
        "fun f(x: Any) = when (x) { is String -> if (flag) 1 else 2 else -> 0 }",
        "fun f(x: Any) = when (x) { flag -> if (a) 1 else 2 else -> 0 }",
        "fun f(x: Any) = when (x) { if (a) 1 else 2 -> 3 else -> 0 }",
    ] {
        let root = assert_clean(src);
        assert!(when_guards(&root).is_empty(), "no guard in {src:?}");
    }
}

#[test]
fn when_guard_cut_off_halfway_is_an_error() {
    assert_broken("fun g(s: Any) = when (s) { is String if");
    assert_broken("fun g(s: Any) = when (s) { is String if -> 1 else -> 0 }");
    assert_broken("fun g(s: Any, flag: Boolean) = when (s) { is String if flag");
}
