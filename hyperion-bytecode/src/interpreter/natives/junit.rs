// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Built-in native implementations of JUnit 5 (`org.junit.jupiter.api.Assertions`),
//! JUnit 4 (`org.junit.Assert`), and Kotlin test (`kotlin.test.AssertionsKt`)
//! assertions for zero-dependency in-process test execution.

use crate::interpreter::heap::ClassRef;
use crate::interpreter::natives::NativeRegistry;
use crate::interpreter::{Heap, HeapId, ObjectRef, VMError, VMResult, Value};

const OPENTEST_ASSERTION_FAILED: &str = "org/opentest4j/AssertionFailedError";
const OPENTEST_TEST_ABORTED: &str = "org/opentest4j/TestAbortedException";
const JUNIT4_ASSUMPTION_VIOLATED: &str = "org/junit/AssumptionViolatedException";
const JAVA_ASSERTION_ERROR: &str = "java/lang/AssertionError";

pub(crate) fn register(registry: &mut NativeRegistry) {
    register_junit5(registry);
    register_junit4(registry);
    register_assumptions(registry);
    register_kotlin_test(registry);
}

fn register_junit5(r: &mut NativeRegistry) {
    const CLS: &str = "org/junit/jupiter/api/Assertions";

    // assertEquals (2-arg and 3-arg with String message)
    for desc in [
        "(II)V",
        "(IILjava/lang/String;)V",
        "(JJ)V",
        "(JJLjava/lang/String;)V",
        "(DD)V",
        "(DDLjava/lang/String;)V",
        "(FF)V",
        "(FFLjava/lang/String;)V",
        "(ZZ)V",
        "(ZZLjava/lang/String;)V",
        "(CC)V",
        "(CCLjava/lang/String;)V",
        "(SS)V",
        "(SSLjava/lang/String;)V",
        "(BB)V",
        "(BBLjava/lang/String;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertEquals", desc, j5_assert_equals);
    }
    for desc in [
        "(DDD)V",
        "(DDDLjava/lang/String;)V",
        "(FFF)V",
        "(FFFLjava/lang/String;)V",
    ] {
        r.register(CLS, "assertEquals", desc, j5_assert_equals_delta);
    }

    // assertNotEquals
    for desc in [
        "(II)V",
        "(IILjava/lang/String;)V",
        "(JJ)V",
        "(JJLjava/lang/String;)V",
        "(DD)V",
        "(DDLjava/lang/String;)V",
        "(FF)V",
        "(FFLjava/lang/String;)V",
        "(ZZ)V",
        "(ZZLjava/lang/String;)V",
        "(CC)V",
        "(CCLjava/lang/String;)V",
        "(SS)V",
        "(SSLjava/lang/String;)V",
        "(BB)V",
        "(BBLjava/lang/String;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertNotEquals", desc, j5_assert_not_equals);
    }

    // assertTrue / assertFalse
    for desc in ["(Z)V", "(ZLjava/lang/String;)V"] {
        r.register(CLS, "assertTrue", desc, j5_assert_true);
        r.register(CLS, "assertFalse", desc, j5_assert_false);
    }

    // assertNull / assertNotNull
    for desc in [
        "(Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertNull", desc, j5_assert_null);
        r.register(CLS, "assertNotNull", desc, j5_assert_not_null);
    }

    // assertSame / assertNotSame
    for desc in [
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertSame", desc, j5_assert_same);
        r.register(CLS, "assertNotSame", desc, j5_assert_not_same);
    }

    // assertArrayEquals
    for desc in [
        "([I[I)V",
        "([I[ILjava/lang/String;)V",
        "([J[J)V",
        "([J[JLjava/lang/String;)V",
        "([B[B)V",
        "([B[BLjava/lang/String;)V",
        "([Z[Z)V",
        "([Z[ZLjava/lang/String;)V",
        "([C[C)V",
        "([C[CLjava/lang/String;)V",
        "([S[S)V",
        "([S[SLjava/lang/String;)V",
        "([D[D)V",
        "([D[DLjava/lang/String;)V",
        "([F[F)V",
        "([F[FLjava/lang/String;)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertArrayEquals", desc, j5_assert_array_equals);
    }

    // fail
    for desc in [
        "()V",
        "()Ljava/lang/Object;",
        "(Ljava/lang/String;)V",
        "(Ljava/lang/String;)Ljava/lang/Object;",
        "(Ljava/lang/Throwable;)V",
        "(Ljava/lang/Throwable;)Ljava/lang/Object;",
        "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        "(Ljava/lang/String;Ljava/lang/Throwable;)Ljava/lang/Object;",
    ] {
        r.register(CLS, "fail", desc, j5_fail);
    }
}

fn register_junit4(r: &mut NativeRegistry) {
    const CLS: &str = "org/junit/Assert";

    // JUnit 4 puts the optional String message FIRST.
    for desc in [
        "(JJ)V",
        "(Ljava/lang/String;JJ)V",
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;)V",
    ] {
        r.register(CLS, "assertEquals", desc, j4_assert_equals);
    }
    for desc in [
        "(DDD)V",
        "(Ljava/lang/String;DDD)V",
        "(FFF)V",
        "(Ljava/lang/String;FFF)V",
    ] {
        r.register(CLS, "assertEquals", desc, j4_assert_equals_delta);
    }
    for desc in [
        "(JJ)V",
        "(Ljava/lang/String;JJ)V",
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;)V",
    ] {
        r.register(CLS, "assertNotEquals", desc, j4_assert_not_equals);
    }
    for desc in ["(Z)V", "(Ljava/lang/String;Z)V"] {
        r.register(CLS, "assertTrue", desc, j4_assert_true);
        r.register(CLS, "assertFalse", desc, j4_assert_false);
    }
    for desc in [
        "(Ljava/lang/Object;)V",
        "(Ljava/lang/String;Ljava/lang/Object;)V",
    ] {
        r.register(CLS, "assertNull", desc, j4_assert_null);
        r.register(CLS, "assertNotNull", desc, j4_assert_not_null);
    }
    for desc in [
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/String;Ljava/lang/Object;Ljava/lang/Object;)V",
    ] {
        r.register(CLS, "assertSame", desc, j4_assert_same);
        r.register(CLS, "assertNotSame", desc, j4_assert_not_same);
    }
    for desc in [
        "([I[I)V",
        "(Ljava/lang/String;[I[I)V",
        "([J[J)V",
        "(Ljava/lang/String;[J[J)V",
        "([B[B)V",
        "(Ljava/lang/String;[B[B)V",
        "([Z[Z)V",
        "(Ljava/lang/String;[Z[Z)V",
        "([C[C)V",
        "(Ljava/lang/String;[C[C)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;)V",
        "(Ljava/lang/String;[Ljava/lang/Object;[Ljava/lang/Object;)V",
    ] {
        r.register(CLS, "assertArrayEquals", desc, j4_assert_array_equals);
    }
    for desc in ["()V", "(Ljava/lang/String;)V"] {
        r.register(CLS, "fail", desc, j4_fail);
    }
}

fn register_kotlin_test(r: &mut NativeRegistry) {
    const CLS: &str = "kotlin/test/AssertionsKt";

    for desc in [
        "(Ljava/lang/Object;Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertEquals", desc, kt_assert_equals);
        r.register(CLS, "assertNotEquals", desc, kt_assert_not_equals);
        r.register(CLS, "assertSame", desc, kt_assert_same);
        r.register(CLS, "assertNotSame", desc, kt_assert_not_same);
    }
    r.register(
        CLS,
        "assertEquals$default",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ILjava/lang/Object;)V",
        kt_assert_equals_default,
    );
    r.register(
        CLS,
        "assertNotEquals$default",
        "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/String;ILjava/lang/Object;)V",
        kt_assert_not_equals_default,
    );
    for desc in ["(Z)V", "(ZLjava/lang/String;)V"] {
        r.register(CLS, "assertTrue", desc, kt_assert_true);
        r.register(CLS, "assertFalse", desc, kt_assert_false);
    }
    r.register(
        CLS,
        "assertTrue$default",
        "(ZLjava/lang/String;ILjava/lang/Object;)V",
        kt_assert_true_default,
    );
    r.register(
        CLS,
        "assertFalse$default",
        "(ZLjava/lang/String;ILjava/lang/Object;)V",
        kt_assert_false_default,
    );
    for desc in [
        "(Ljava/lang/Object;)V",
        "(Ljava/lang/Object;Ljava/lang/String;)V",
    ] {
        r.register(CLS, "assertNull", desc, kt_assert_null);
    }
    for desc in [
        "(Ljava/lang/Object;)Ljava/lang/Object;",
        "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;",
    ] {
        r.register(CLS, "assertNotNull", desc, kt_assert_not_null);
    }
    r.register(
        CLS,
        "assertNotNull$default",
        "(Ljava/lang/Object;Ljava/lang/String;ILjava/lang/Object;)Ljava/lang/Object;",
        kt_assert_not_null_default,
    );
    r.register(
        CLS,
        "assertNull$default",
        "(Ljava/lang/Object;Ljava/lang/String;ILjava/lang/Object;)V",
        kt_assert_null_default,
    );
    for desc in [
        "(Ljava/lang/String;)Ljava/lang/Void;",
        "(Ljava/lang/String;Ljava/lang/Throwable;)Ljava/lang/Void;",
    ] {
        r.register(CLS, "fail", desc, kt_fail);
    }
    r.register(
        CLS,
        "fail$default",
        "(Ljava/lang/String;ILjava/lang/Object;)Ljava/lang/Void;",
        kt_fail_default,
    );
    for desc in [
        "(Ljava/lang/Iterable;Ljava/lang/Iterable;)V",
        "(Ljava/lang/Iterable;Ljava/lang/Iterable;Ljava/lang/String;)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;)V",
        "([I[I)V",
        "([I[ILjava/lang/String;)V",
    ] {
        r.register(CLS, "assertContentEquals", desc, kt_assert_equals);
    }
    for desc in [
        "(Ljava/lang/Iterable;Ljava/lang/Iterable;Ljava/lang/String;ILjava/lang/Object;)V",
        "([Ljava/lang/Object;[Ljava/lang/Object;Ljava/lang/String;ILjava/lang/Object;)V",
        "([I[ILjava/lang/String;ILjava/lang/Object;)V",
    ] {
        r.register(
            CLS,
            "assertContentEquals$default",
            desc,
            kt_assert_equals_default,
        );
    }
}

fn register_assumptions(r: &mut NativeRegistry) {
    const J5: &str = "org/junit/jupiter/api/Assumptions";
    for desc in ["(Z)V", "(ZLjava/lang/String;)V"] {
        r.register(J5, "assumeTrue", desc, j5_assume_true);
        r.register(J5, "assumeFalse", desc, j5_assume_false);
    }
    for desc in [
        "()V",
        "()Ljava/lang/Object;",
        "(Ljava/lang/String;)V",
        "(Ljava/lang/String;)Ljava/lang/Object;",
    ] {
        r.register(J5, "abort", desc, j5_abort);
    }

    const J4: &str = "org/junit/Assume";
    for desc in ["(Z)V", "(Ljava/lang/String;Z)V"] {
        r.register(J4, "assumeTrue", desc, j4_assume_true);
        r.register(J4, "assumeFalse", desc, j4_assume_false);
    }
    r.register(
        J4,
        "assumeNotNull",
        "([Ljava/lang/Object;)V",
        j4_assume_not_null,
    );
}

// ---------------------------------------------------------------------------
// Failure helpers & deep equality
// ---------------------------------------------------------------------------

fn throw_assertion_error(heap: &mut Heap, class_name: &str, message: &str) -> VMError {
    let msg_ref = heap.intern_string(message).unwrap_or(ObjectRef::Null);
    match heap.allocate_throwable(
        ClassRef {
            name: class_name.to_string(),
            instance_field_count: 0,
            static_field_count: 0,
        },
        msg_ref,
        None,
    ) {
        Ok(err_ref) => VMError::ThrownException(err_ref),
        Err(e) => e,
    }
}

fn opt_string(heap: &Heap, val: Option<&Value>) -> Option<String> {
    let Value::Reference(ObjectRef::Object(id)) = val? else {
        return None;
    };
    heap.get_string(*id).ok()
}

fn format_failure(prefix: Option<String>, detail: &str) -> String {
    match prefix {
        Some(p) if !p.is_empty() => format!("{p} ==> {detail}"),
        _ => detail.to_string(),
    }
}

pub(crate) fn value_equals(heap: &Heap, expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Long(a), Value::Long(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits() || a == b,
        (Value::Double(a), Value::Double(b)) => a.to_bits() == b.to_bits() || a == b,
        (Value::Reference(ObjectRef::Null), Value::Reference(ObjectRef::Null)) => true,
        (Value::Reference(ObjectRef::Null), _) | (_, Value::Reference(ObjectRef::Null)) => false,
        (Value::Reference(ObjectRef::Object(a)), Value::Reference(ObjectRef::Object(b))) => {
            if a == b {
                return true;
            }
            // String equality
            if let (Ok(sa), Ok(sb)) = (heap.get_string(*a), heap.get_string(*b)) {
                return sa == sb;
            }
            // Boxed numeric / boolean / char equality
            let class_a = heap.get_object_class_name(*a).ok();
            let class_b = heap.get_object_class_name(*b).ok();
            if let (Some(ca), Some(cb)) = (class_a.as_deref(), class_b.as_deref()) {
                if ca == cb {
                    if let (Ok(Some(fa)), Ok(Some(fb))) =
                        (heap.get_field(*a, 0), heap.get_field(*b, 0))
                    {
                        if matches!(
                            ca,
                            "java/lang/Integer"
                                | "java/lang/Long"
                                | "java/lang/Short"
                                | "java/lang/Byte"
                                | "java/lang/Boolean"
                                | "java/lang/Character"
                                | "java/lang/Float"
                                | "java/lang/Double"
                        ) {
                            return value_equals(heap, &fa, &fb);
                        }
                    }
                }
                // List / Set collection equality
                if let (Ok(items_a), Ok(items_b)) =
                    (heap.collection_snapshot(*a), heap.collection_snapshot(*b))
                {
                    if items_a.len() == items_b.len() {
                        return items_a
                            .iter()
                            .zip(items_b.iter())
                            .all(|(x, y)| value_equals(heap, x, y));
                    }
                    return false;
                }
            }
            false
        }
        (Value::Reference(ObjectRef::Array(a)), Value::Reference(ObjectRef::Array(b))) => {
            arrays_equal(heap, *a, *b)
        }
        _ => false,
    }
}

fn arrays_equal(heap: &Heap, a: HeapId, b: HeapId) -> bool {
    if a == b {
        return true;
    }
    let (Ok(len_a), Ok(len_b)) = (heap.array_length(a), heap.array_length(b)) else {
        return false;
    };
    if len_a != len_b {
        return false;
    }
    for i in 0..len_a {
        let (Ok(va), Ok(vb)) = (heap.array_load(a, i), heap.array_load(b, i)) else {
            return false;
        };
        if !value_equals(heap, &va, &vb) {
            return false;
        }
    }
    true
}

fn value_same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Reference(ra), Value::Reference(rb)) => ra == rb,
        _ => false,
    }
}

fn check_equals(
    heap: &mut Heap,
    err_class: &str,
    expected: &Value,
    actual: &Value,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    if value_equals(heap, expected, actual) {
        Ok(None)
    } else {
        let exp = heap.render_value(expected);
        let act = heap.render_value(actual);
        let full = format_failure(msg, &format!("expected: <{exp}> but was: <{act}>"));
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_equals_delta(
    heap: &mut Heap,
    err_class: &str,
    expected: &Value,
    actual: &Value,
    delta: &Value,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    let ok = match (expected, actual, delta) {
        (Value::Double(e), Value::Double(a), Value::Double(d)) => {
            (e.is_nan() && a.is_nan()) || (e - a).abs() <= *d
        }
        (Value::Float(e), Value::Float(a), Value::Float(d)) => {
            (e.is_nan() && a.is_nan()) || (e - a).abs() <= *d
        }
        _ => value_equals(heap, expected, actual),
    };
    if ok {
        Ok(None)
    } else {
        let exp = heap.render_value(expected);
        let act = heap.render_value(actual);
        let full = format_failure(msg, &format!("expected: <{exp}> but was: <{act}>"));
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_not_equals(
    heap: &mut Heap,
    err_class: &str,
    unexpected: &Value,
    actual: &Value,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    if !value_equals(heap, unexpected, actual) {
        Ok(None)
    } else {
        let act = heap.render_value(actual);
        let full = format_failure(msg, &format!("expected: not equal but was: <{act}>"));
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_bool(
    heap: &mut Heap,
    err_class: &str,
    condition: &Value,
    expect_true: bool,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    let actual = condition.as_int().unwrap_or(0) != 0;
    if actual == expect_true {
        Ok(None)
    } else {
        let detail = if expect_true {
            "expected: <true> but was: <false>"
        } else {
            "expected: <false> but was: <true>"
        };
        let full = format_failure(msg, detail);
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_null(
    heap: &mut Heap,
    err_class: &str,
    val: &Value,
    expect_null: bool,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    let is_null = matches!(val, Value::Reference(ObjectRef::Null));
    if is_null == expect_null {
        Ok(None)
    } else {
        let detail = if expect_null {
            format!("expected: <null> but was: <{}>", heap.render_value(val))
        } else {
            "expected: not <null>".to_string()
        };
        let full = format_failure(msg, &detail);
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_same(
    heap: &mut Heap,
    err_class: &str,
    expected: &Value,
    actual: &Value,
    expect_same: bool,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    if value_same(expected, actual) == expect_same {
        Ok(None)
    } else {
        let exp = heap.render_value(expected);
        let act = heap.render_value(actual);
        let detail = if expect_same {
            format!("expected same: <{exp}> was not: <{act}>")
        } else {
            format!("expected not same: <{act}>")
        };
        let full = format_failure(msg, &detail);
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

fn check_array_equals(
    heap: &mut Heap,
    err_class: &str,
    expected: &Value,
    actual: &Value,
    msg: Option<String>,
) -> VMResult<Option<Value>> {
    let eq = match (expected, actual) {
        (Value::Reference(ObjectRef::Null), Value::Reference(ObjectRef::Null)) => true,
        (Value::Reference(ObjectRef::Array(a)), Value::Reference(ObjectRef::Array(b))) => {
            arrays_equal(heap, *a, *b)
        }
        _ => false,
    };
    if eq {
        Ok(None)
    } else {
        let exp = heap.render_value(expected);
        let act = heap.render_value(actual);
        let full = format_failure(
            msg,
            &format!("array contents differ: expected <{exp}> but was <{act}>"),
        );
        Err(throw_assertion_error(heap, err_class, &full))
    }
}

// ---------------------------------------------------------------------------
// JUnit 5 entry points
// ---------------------------------------------------------------------------

fn j5_assert_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_equals(heap, OPENTEST_ASSERTION_FAILED, &args[0], &args[1], msg)
}

fn j5_assert_equals_delta(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 3 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(3));
    check_equals_delta(
        heap,
        OPENTEST_ASSERTION_FAILED,
        &args[0],
        &args[1],
        &args[2],
        msg,
    )
}

fn j5_assert_not_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_not_equals(heap, OPENTEST_ASSERTION_FAILED, &args[0], &args[1], msg)
}

fn j5_assert_true(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_bool(heap, OPENTEST_ASSERTION_FAILED, cond, true, msg)
}

fn j5_assert_false(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_bool(heap, OPENTEST_ASSERTION_FAILED, cond, false, msg)
}

fn j5_assert_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(val) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_null(heap, OPENTEST_ASSERTION_FAILED, val, true, msg)
}

fn j5_assert_not_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(val) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_null(heap, OPENTEST_ASSERTION_FAILED, val, false, msg)
}

fn j5_assert_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_same(
        heap,
        OPENTEST_ASSERTION_FAILED,
        &args[0],
        &args[1],
        true,
        msg,
    )
}

fn j5_assert_not_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_same(
        heap,
        OPENTEST_ASSERTION_FAILED,
        &args[0],
        &args[1],
        false,
        msg,
    )
}

fn j5_assert_array_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_array_equals(heap, OPENTEST_ASSERTION_FAILED, &args[0], &args[1], msg)
}

fn j5_fail(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let msg = opt_string(heap, args.first()).unwrap_or_else(|| "Assertion failed".to_string());
    Err(throw_assertion_error(heap, OPENTEST_ASSERTION_FAILED, &msg))
}

// ---------------------------------------------------------------------------
// JUnit 4 entry points (message is FIRST when present)
// ---------------------------------------------------------------------------

fn j4_assert_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [expected, actual] => check_equals(heap, JAVA_ASSERTION_ERROR, expected, actual, None),
        [msg, expected, actual] => {
            let msg = opt_string(heap, Some(msg));
            check_equals(heap, JAVA_ASSERTION_ERROR, expected, actual, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_equals_delta(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [expected, actual, delta] => {
            check_equals_delta(heap, JAVA_ASSERTION_ERROR, expected, actual, delta, None)
        }
        [msg, expected, actual, delta] => {
            let msg = opt_string(heap, Some(msg));
            check_equals_delta(heap, JAVA_ASSERTION_ERROR, expected, actual, delta, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_not_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [unexpected, actual] => {
            check_not_equals(heap, JAVA_ASSERTION_ERROR, unexpected, actual, None)
        }
        [msg, unexpected, actual] => {
            let msg = opt_string(heap, Some(msg));
            check_not_equals(heap, JAVA_ASSERTION_ERROR, unexpected, actual, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_true(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [cond] => check_bool(heap, JAVA_ASSERTION_ERROR, cond, true, None),
        [msg, cond] => {
            let msg = opt_string(heap, Some(msg));
            check_bool(heap, JAVA_ASSERTION_ERROR, cond, true, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_false(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [cond] => check_bool(heap, JAVA_ASSERTION_ERROR, cond, false, None),
        [msg, cond] => {
            let msg = opt_string(heap, Some(msg));
            check_bool(heap, JAVA_ASSERTION_ERROR, cond, false, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [val] => check_null(heap, JAVA_ASSERTION_ERROR, val, true, None),
        [msg, val] => {
            let msg = opt_string(heap, Some(msg));
            check_null(heap, JAVA_ASSERTION_ERROR, val, true, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_not_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [val] => check_null(heap, JAVA_ASSERTION_ERROR, val, false, None),
        [msg, val] => {
            let msg = opt_string(heap, Some(msg));
            check_null(heap, JAVA_ASSERTION_ERROR, val, false, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [expected, actual] => check_same(heap, JAVA_ASSERTION_ERROR, expected, actual, true, None),
        [msg, expected, actual] => {
            let msg = opt_string(heap, Some(msg));
            check_same(heap, JAVA_ASSERTION_ERROR, expected, actual, true, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_not_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [expected, actual] => check_same(heap, JAVA_ASSERTION_ERROR, expected, actual, false, None),
        [msg, expected, actual] => {
            let msg = opt_string(heap, Some(msg));
            check_same(heap, JAVA_ASSERTION_ERROR, expected, actual, false, msg)
        }
        _ => Ok(None),
    }
}

fn j4_assert_array_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    match args {
        [expected, actual] => {
            check_array_equals(heap, JAVA_ASSERTION_ERROR, expected, actual, None)
        }
        [msg, expected, actual] => {
            let msg = opt_string(heap, Some(msg));
            check_array_equals(heap, JAVA_ASSERTION_ERROR, expected, actual, msg)
        }
        _ => Ok(None),
    }
}

fn j4_fail(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let msg = opt_string(heap, args.first()).unwrap_or_else(|| "Assertion failed".to_string());
    Err(throw_assertion_error(heap, JAVA_ASSERTION_ERROR, &msg))
}

// ---------------------------------------------------------------------------
// kotlin.test.AssertionsKt entry points
// ---------------------------------------------------------------------------

fn kt_assert_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_equals(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], msg)
}

fn kt_assert_equals_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 4 {
        return Ok(None);
    }
    let mask = args[3].as_int().unwrap_or(0);
    let msg = if (mask & 4) != 0 {
        None
    } else {
        opt_string(heap, args.get(2))
    };
    check_equals(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], msg)
}

fn kt_assert_not_equals(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_not_equals(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], msg)
}

fn kt_assert_not_equals_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 4 {
        return Ok(None);
    }
    let mask = args[3].as_int().unwrap_or(0);
    let msg = if (mask & 4) != 0 {
        None
    } else {
        opt_string(heap, args.get(2))
    };
    check_not_equals(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], msg)
}

fn kt_assert_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_same(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], true, msg)
}

fn kt_assert_not_same(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 2 {
        return Ok(None);
    }
    let msg = opt_string(heap, args.get(2));
    check_same(heap, JAVA_ASSERTION_ERROR, &args[0], &args[1], false, msg)
}

fn kt_assert_true(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_bool(heap, JAVA_ASSERTION_ERROR, cond, true, msg)
}

fn kt_assert_true_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 3 {
        return Ok(None);
    }
    let mask = args[2].as_int().unwrap_or(0);
    let msg = if (mask & 2) != 0 {
        None
    } else {
        opt_string(heap, args.get(1))
    };
    check_bool(heap, JAVA_ASSERTION_ERROR, &args[0], true, msg)
}

fn kt_assert_false(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_bool(heap, JAVA_ASSERTION_ERROR, cond, false, msg)
}

fn kt_assert_false_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 3 {
        return Ok(None);
    }
    let mask = args[2].as_int().unwrap_or(0);
    let msg = if (mask & 2) != 0 {
        None
    } else {
        opt_string(heap, args.get(1))
    };
    check_bool(heap, JAVA_ASSERTION_ERROR, &args[0], false, msg)
}

fn kt_assert_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(val) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_null(heap, JAVA_ASSERTION_ERROR, val, true, msg)
}

fn kt_assert_not_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(val) = args.first() else {
        return Ok(None);
    };
    let msg = opt_string(heap, args.get(1));
    check_null(heap, JAVA_ASSERTION_ERROR, val, false, msg)?;
    Ok(Some(val.clone()))
}

fn kt_assert_not_null_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 3 {
        return Ok(None);
    }
    let mask = args[2].as_int().unwrap_or(0);
    let msg = if (mask & 2) != 0 {
        None
    } else {
        opt_string(heap, args.get(1))
    };
    check_null(heap, JAVA_ASSERTION_ERROR, &args[0], false, msg)?;
    Ok(Some(args[0].clone()))
}

fn kt_assert_null_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    if args.len() < 3 {
        return Ok(None);
    }
    let mask = args[2].as_int().unwrap_or(0);
    let msg = if (mask & 2) != 0 {
        None
    } else {
        opt_string(heap, args.get(1))
    };
    check_null(heap, JAVA_ASSERTION_ERROR, &args[0], true, msg)
}

fn kt_fail(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let msg = opt_string(heap, args.first()).unwrap_or_else(|| "Assertion failed".to_string());
    Err(throw_assertion_error(heap, JAVA_ASSERTION_ERROR, &msg))
}

fn kt_fail_default(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let mask = args.get(1).and_then(|v| v.as_int().ok()).unwrap_or(0);
    let msg = if (mask & 1) != 0 {
        "Assertion failed".to_string()
    } else {
        opt_string(heap, args.first()).unwrap_or_else(|| "Assertion failed".to_string())
    };
    Err(throw_assertion_error(heap, JAVA_ASSERTION_ERROR, &msg))
}

fn j5_assume_true(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let actual = cond.as_int().unwrap_or(0) != 0;
    if actual {
        Ok(None)
    } else {
        let msg = format_failure(
            opt_string(heap, args.get(1)),
            "Assumption failed: assumption is not true",
        );
        Err(throw_assertion_error(heap, OPENTEST_TEST_ABORTED, &msg))
    }
}

fn j5_assume_false(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(cond) = args.first() else {
        return Ok(None);
    };
    let actual = cond.as_int().unwrap_or(0) != 0;
    if !actual {
        Ok(None)
    } else {
        let msg = format_failure(
            opt_string(heap, args.get(1)),
            "Assumption failed: assumption is not false",
        );
        Err(throw_assertion_error(heap, OPENTEST_TEST_ABORTED, &msg))
    }
}

fn j5_abort(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let msg = opt_string(heap, args.first()).unwrap_or_else(|| "Test aborted".to_string());
    Err(throw_assertion_error(heap, OPENTEST_TEST_ABORTED, &msg))
}

fn j4_assume_true(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let (msg, cond) = if args.len() >= 2 {
        (opt_string(heap, args.first()), &args[1])
    } else if let Some(c) = args.first() {
        (None, c)
    } else {
        return Ok(None);
    };
    if cond.as_int().unwrap_or(0) != 0 {
        Ok(None)
    } else {
        let full = format_failure(msg, "got: <false>, expected: is <true>");
        Err(throw_assertion_error(
            heap,
            JUNIT4_ASSUMPTION_VIOLATED,
            &full,
        ))
    }
}

fn j4_assume_false(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let (msg, cond) = if args.len() >= 2 {
        (opt_string(heap, args.first()), &args[1])
    } else if let Some(c) = args.first() {
        (None, c)
    } else {
        return Ok(None);
    };
    if cond.as_int().unwrap_or(0) == 0 {
        Ok(None)
    } else {
        let full = format_failure(msg, "got: <true>, expected: is <false>");
        Err(throw_assertion_error(
            heap,
            JUNIT4_ASSUMPTION_VIOLATED,
            &full,
        ))
    }
}

fn j4_assume_not_null(heap: &mut Heap, args: &[Value]) -> VMResult<Option<Value>> {
    let Some(Value::Reference(ObjectRef::Array(arr_id))) = args.first() else {
        return Ok(None);
    };
    let len = heap.array_length(*arr_id)?;
    for i in 0..len {
        let val = heap.array_load(*arr_id, i)?;
        if matches!(val, Value::Reference(ObjectRef::Null)) {
            return Err(throw_assertion_error(
                heap,
                JUNIT4_ASSUMPTION_VIOLATED,
                "got: <null>, expected: not null",
            ));
        }
    }
    Ok(None)
}
