// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Code that `javac` accepts must produce no error diagnostics, and the
//! rejected neighbour of each case must still be reported.
//!
//! Every test pairs an accepted file with a nearby rejected variant, so a
//! fix that silences a check altogether fails here.

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::DiagnosticSeverity;

/// Error messages of `target` in a workspace of `files`, in source order.
fn errors(files: &[(&str, &str)], target: &str) -> Vec<String> {
    let mut test = LspTest::new();
    for (path, source) in files {
        test.add_file(path, source);
    }
    let mut found: Vec<_> = test
        .into_shared_context()
        .expect("workspace")
        .diagnostics(target)
        .expect("diagnostics")
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    found.sort_by_key(|diagnostic| {
        (
            diagnostic.range.start.line,
            diagnostic.range.start.character,
        )
    });
    found
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

fn single(source: &str) -> Vec<String> {
    errors(&[("demo/Main.java", source)], "demo/Main.java")
}

fn assert_clean(source: &str) {
    let found = single(source);
    assert!(found.is_empty(), "javac accepts this, got: {found:#?}");
}

/// JLS 15.11.1: `this.x` is always the field, even when a parameter or local
/// named `x` shadows it.
#[test]
fn this_field_assignment_is_checked_against_the_field_not_the_parameter() {
    assert_clean(
        r"package demo;
import java.nio.file.*;
import java.util.*;
public class Main {
    private final List<String> names;
    private final Path path;
    private final long size;
    private Optional<String> maybe;
    private Object boxed;
    private List<String> items;
    private Map<String, Integer> counts = new HashMap<>();
    Main(String[] names, String path, int size, String maybe, String... items) {
        this.names = Arrays.asList(names);
        this.path = Path.of(path);
        this.size = (long) size * 2;
        this.maybe = Optional.of(maybe);
        this.boxed = maybe;
        this.items = new ArrayList<>(Arrays.asList(items));
    }
    void put(String counts) { this.counts = null; }
    void f(int items) { this.items = new ArrayList<>(); }
}
",
    );
}

#[test]
fn this_field_assignment_with_generic_varargs_parameter_is_clean() {
    assert_clean(
        r"package demo;
public class Main<T> {
    interface Handler<T> { void on(T t); }
    private final Handler<T>[] hs;
    @SafeVarargs
    public Main(final Handler<T>... hs) { this.hs = hs; }
}
",
    );
}

#[test]
fn this_field_assignment_with_wrong_type_is_still_reported() {
    let found = single(
        r#"package demo;
public class Main {
    private int count;
    Main(String count) { this.count = "text"; }
}
"#,
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("String"), "{found:#?}");
}

#[test]
fn this_field_assignment_of_the_wrong_type_is_reported_against_the_field() {
    // `label` the int parameter would not be accepted by a String either, but
    // the point is that the field's type is what the right-hand side meets.
    let found = single(
        r"package demo;
public class Main {
    private String label;
    Main(int label) { this.label = label; }
}
",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
}

/// A varargs parameter is an array inside the method body (JLS 8.4.1).
#[test]
fn varargs_parameter_can_be_reassigned_an_array() {
    assert_clean(
        r"package demo;
public class Main {
    void f(String... xs) { xs = new String[0]; }
}
",
    );
    let found = single(
        r#"package demo;
public class Main {
    void f(String... xs) { xs = "one"; }
}
"#,
    );
    assert_eq!(found.len(), 1, "{found:#?}");
}

/// JLS 15.26.2: `E1 op= E2` is `E1 = (T)((E1) op (E2))`, so the narrowing is
/// implicit and `String += anything` is concatenation.
#[test]
fn compound_assignment_narrows_implicitly() {
    assert_clean(
        r#"package demo;
public class Main {
    void f(String s, int sum, long total, short sh, char c, double d, byte b) {
        s += 1;
        s += 'c';
        s += 1.5;
        s += null;
        s += new int[0];
        sum += 1.5;
        sum -= 2L;
        total *= 2.5;
        sh += sum;
        c += 1.0;
        d += total;
        b += sum;
        var vv = 1;
        vv += 1.0;
        sum <<= 2;
        sum >>>= 1L;
        Integer boxed = 1;
        boxed += 1;
        Object o = null;
        o += "text";
    }
    void g(boolean flag) { flag &= true; flag |= false; flag ^= true; }
}
"#,
    );
}

#[test]
fn compound_assignment_with_impossible_operands_is_still_reported() {
    let found = single(
        r"package demo;
public class Main {
    void a(boolean flag) { flag += 1; }
    void b(Object o) { o += 1; }
    void c(int i, boolean flag) { i += flag; }
    void d(int i) { i += new Object().toString(); }
    void e(boolean flag) { flag += true; }
}
",
    );
    assert_eq!(found.len(), 5, "{found:#?}");
}

/// JLS 15.13: `ArrayType :: new` is an array constructor reference.
#[test]
fn array_constructor_references_resolve_their_element_type() {
    assert_clean(
        r"package demo;
import java.util.*;
import java.util.function.*;
import java.util.stream.*;
public class Main {
    void f(List<String> l) {
        String[] a = l.stream().toArray(String[]::new);
        Function<Integer, String[]> g = String[]::new;
        IntFunction<List<String>[]> h = List[]::new;
        IntFunction<int[][]> i = int[][]::new;
        Object[] o = Stream.of(1).toArray(Integer[]::new);
        IntFunction<Class<?>[]> c = Class<?>[]::new;
        IntFunction<String[][]> m = String[][]::new;
        IntFunction<Map.Entry[]> e = Map.Entry[]::new;
        IntFunction<java.util.List[]> q = java.util.List[]::new;
    }
}
",
    );
}

#[test]
fn array_constructor_reference_of_an_unknown_type_is_still_reported() {
    let found = single(
        r"package demo;
import java.util.function.*;
public class Main {
    void f() { IntFunction<Object[]> g = Strng[]::new; }
}
",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("Strng"), "{found:#?}");
}

/// JLS 8.10.3: a record has a private final field for each component, which
/// the record body (and, for a nested record, the whole top-level class,
/// JLS 6.6.1) can read as `o.a`.
#[test]
fn record_component_fields_are_readable_and_assignable_in_the_record() {
    assert_clean(
        r#"package demo;
public class Main {
    record R(int a, String b) {
        boolean same(R o) { return a == o.a && b.equals(o.b); }
        static int get(R r) { return r.a; }
        public boolean equals(Object x) { return x instanceof R r && r.a == a; }
    }
    record G<T>(T v) { boolean eq(G<T> o) { return v.equals(o.v); } }
    record Rd(int a) { Rd(int a) { this.a = a; } }
    record Ro(long total, String name) {
        Ro(long total, String name) { this.total = total * 2; this.name = name.trim(); }
    }
    public static void main(String[] args) {
        R r = new R(1, "x");
        System.out.println(r.a + r.b + new G<>(1).v());
    }
}
"#,
    );
}

#[test]
fn record_component_field_of_the_wrong_type_or_a_missing_one_is_still_reported() {
    let found = single(
        r#"package demo;
public class Main {
    record Rd(int a) { Rd(int a) { this.a = "text"; } }
    record Re(int a) { int f(Re o) { return o.missing; } }
}
"#,
    );
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(
        found[0].contains("String cannot be converted to int"),
        "{found:#?}"
    );
    assert!(found[1].contains("missing"), "{found:#?}");
}

/// Array and varargs components are arrays in the field and the accessor.
#[test]
fn record_array_and_varargs_components_keep_their_array_type() {
    assert_clean(
        r"package demo;
public class Main {
    record Arr(int[] xs, String... names) {
        int total(Arr o) { return o.xs.length + o.names.length + xs[0]; }
        Arr(int[] xs, String... names) { this.xs = xs; this.names = names; }
    }
    int f(Arr a) { return a.xs().length + a.names().length; }
}
",
    );
}

/// The field is private to the top-level class that declares the record.
#[test]
fn record_component_field_is_not_visible_outside_the_declaring_class() {
    let found = errors(
        &[
            (
                "demo/Point.java",
                "package demo;\npublic record Point(int x, int y) {}\n",
            ),
            (
                "other/User.java",
                "package other;\nimport demo.Point;\npublic class User { int f(Point p) { return p.x; } int g(Point p) { return p.x(); } }\n",
            ),
        ],
        "other/User.java",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("private"), "{found:#?}");
}

const PROT: &str = r"package pr1;
public class Prot {
    protected static int sf = 1;
    protected static void sm() {}
    protected int inst = 2;
    protected void im() {}
}
";

/// JLS 6.6.2.1: the rule that the qualifier must be the subclass (or a subclass
/// of it) applies to instance fields and methods only. A protected static
/// member is reachable from a subclass body through any qualifier.
#[test]
fn protected_static_members_are_accessible_through_the_class_name_from_a_subclass() {
    let found = errors(
        &[
            ("pr1/Prot.java", PROT),
            (
                "pr2/ProtUse.java",
                r"package pr2;
import pr1.Prot;
public class ProtUse extends Prot {
    void t(ProtUse o) {
        sm(); Prot.sm(); ProtUse.sm();
        int a = sf + Prot.sf + ProtUse.sf;
        o.im(); o.inst++; this.im(); super.im();
        Runnable r = () -> { Prot.sm(); int b = Prot.sf; };
    }
    class In { void x() { Prot.sm(); int c = Prot.sf; } }
}
",
            ),
        ],
        "pr2/ProtUse.java",
    );
    assert!(found.is_empty(), "javac accepts this, got: {found:#?}");
}

#[test]
fn protected_members_stay_inaccessible_to_unrelated_classes_and_through_a_superclass_receiver() {
    let found = errors(
        &[
            ("pr1/Prot.java", PROT),
            (
                "pr2/Unrelated.java",
                r"package pr2;
import pr1.Prot;
public class Unrelated {
    void t() { Prot.sm(); int a = Prot.sf; }
}
",
            ),
            (
                "pr2/Sub.java",
                r"package pr2;
import pr1.Prot;
public class Sub extends Prot {
    void t(Prot p) { p.im(); int a = p.inst; }
}
",
            ),
        ],
        "pr2/Unrelated.java",
    );
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(
        found.iter().all(|message| message.contains("protected")),
        "{found:#?}"
    );

    let found = errors(
        &[
            ("pr1/Prot.java", PROT),
            (
                "pr2/Sub.java",
                r"package pr2;
import pr1.Prot;
public class Sub extends Prot {
    void t(Prot p) { p.im(); int a = p.inst; }
}
",
            ),
        ],
        "pr2/Sub.java",
    );
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(
        found.iter().all(|message| message.contains("protected")),
        "{found:#?}"
    );
}

/// JLS 18.5.2.1: a method type variable that no argument constrains is
/// inferred from the assignment or return target, and explicit type arguments
/// replace inference (JLS 15.12.2.1).
#[test]
fn bounded_method_type_variable_is_inferred_from_the_target() {
    assert_clean(
        r#"package demo;
import java.util.*;
public class Main {
    @SuppressWarnings("unchecked")
    static <T> T cast(Object o) { return (T) o; }
    @SuppressWarnings("unchecked")
    static <T extends Throwable> T throwAs(Throwable t) throws T { throw (T) t; }
    static <T extends Number> T zero() { return null; }
    static <T extends Comparable<T>> T none() { return null; }
    static RuntimeException a(Throwable t) { return Main.throwAs(t); }
    static String b(Object o) { return cast(o); }
    static Integer d() { Integer i = zero(); return i; }
    static void e(Object o) { Integer j; j = zero(); long k = Main.<Long>zero(); }
    static long f() { return Main.<Long>zero(); }
    static String g() { return none(); }
    static void h() { Double x = Main.<Double>zero(); Number n = zero(); }
}
"#,
    );
}

#[test]
fn method_type_variable_fixed_by_arguments_or_explicit_arguments_is_still_checked() {
    let found = single(
        r"package demo;
import java.util.*;
public class Main {
    static <T extends Number> T zero() { return null; }
    static <T extends Number> T same(T value) { return value; }
    static void f(Integer boxed) {
        Integer a = Main.<Long>zero();
        String b = same(boxed);
        Integer ok = same(boxed);
        Long fine = Main.<Long>zero();
    }
}
",
    );
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(
        found[0].contains("Long cannot be converted to java.lang.Integer"),
        "{found:#?}"
    );
    assert!(
        found[1].contains("Integer cannot be converted to java.lang.String"),
        "{found:#?}"
    );
}

#[test]
fn target_typed_call_as_an_argument_is_not_judged_by_its_bound() {
    assert_clean(
        r"package demo;
public class Main {
    static <T extends Number> T zero() { return null; }
    static void takes(Integer i) {}
    static void f() { takes(zero()); takes((zero())); }
}
",
    );
}
