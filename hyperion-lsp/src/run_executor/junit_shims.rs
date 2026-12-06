// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Zero-dependency compile-time shims for JUnit 5, JUnit 4, and `kotlin.test`.
//!
//! When a standalone test file is compiled without JUnit JARs on the project
//! classpath, these lightweight Java/Kotlin source stubs let `javac`/`kotlinc`
//! type-check annotations and assertion calls. The compiled shim `.class` files
//! are removed before execution so [`hyperion_bytecode::interpreter::VirtualMachine`]
//! dispatches assertions directly to Hyperion's built-in native implementations.

use std::fs;
use std::path::{Path, PathBuf};

/// Materialize JUnit 5 + JUnit 4 compile-time Java shims under `root`.
pub(super) fn write_junit_compile_shims(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let files: &[(&str, &str)] = &[
        (
            "org/junit/jupiter/api/Test.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface Test {}\n",
        ),
        (
            "org/junit/jupiter/api/BeforeEach.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface BeforeEach {}\n",
        ),
        (
            "org/junit/jupiter/api/AfterEach.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface AfterEach {}\n",
        ),
        (
            "org/junit/jupiter/api/BeforeAll.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface BeforeAll {}\n",
        ),
        (
            "org/junit/jupiter/api/AfterAll.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface AfterAll {}\n",
        ),
        (
            "org/junit/jupiter/api/Disabled.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target({ElementType.TYPE, ElementType.METHOD})\n\
             public @interface Disabled { String value() default \"\"; }\n",
        ),
        (
            "org/junit/jupiter/api/DisplayName.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target({ElementType.TYPE, ElementType.METHOD})\n\
             public @interface DisplayName { String value(); }\n",
        ),
        (
            "org/junit/jupiter/api/Nested.java",
            "package org.junit.jupiter.api;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.TYPE)\n\
             public @interface Nested {}\n",
        ),
        (
            "org/junit/jupiter/api/function/Executable.java",
            "package org.junit.jupiter.api.function;\n\
             @FunctionalInterface\n\
             public interface Executable { void execute() throws Throwable; }\n",
        ),
        (
            "org/junit/jupiter/api/function/ThrowingSupplier.java",
            "package org.junit.jupiter.api.function;\n\
             @FunctionalInterface\n\
             public interface ThrowingSupplier<T> { T get() throws Throwable; }\n",
        ),
        (
            "org/junit/jupiter/api/Assumptions.java",
            r"package org.junit.jupiter.api;
import java.util.function.BooleanSupplier;
import java.util.function.Supplier;
import org.junit.jupiter.api.function.Executable;
public class Assumptions {
    public static void assumeTrue(boolean assumption) {}
    public static void assumeTrue(boolean assumption, String message) {}
    public static void assumeTrue(boolean assumption, Supplier<String> messageSupplier) {}
    public static void assumeFalse(boolean assumption) {}
    public static void assumeFalse(boolean assumption, String message) {}
    public static void assumeFalse(boolean assumption, Supplier<String> messageSupplier) {}
    public static void assumingThat(boolean assumption, Executable executable) {}
    public static void assumingThat(BooleanSupplier assumptionSupplier, Executable executable) {}
    public static <V> V abort() { return null; }
    public static <V> V abort(String message) { return null; }
}
",
        ),
        (
            "org/junit/jupiter/api/Assertions.java",
            r"package org.junit.jupiter.api;
import java.util.Collection;
import org.junit.jupiter.api.function.Executable;
import org.junit.jupiter.api.function.ThrowingSupplier;
public class Assertions {
    public static void assertEquals(int expected, int actual) {}
    public static void assertEquals(int expected, int actual, String message) {}
    public static void assertEquals(long expected, long actual) {}
    public static void assertEquals(long expected, long actual, String message) {}
    public static void assertEquals(double expected, double actual) {}
    public static void assertEquals(double expected, double actual, String message) {}
    public static void assertEquals(double expected, double actual, double delta) {}
    public static void assertEquals(double expected, double actual, double delta, String message) {}
    public static void assertEquals(float expected, float actual) {}
    public static void assertEquals(float expected, float actual, String message) {}
    public static void assertEquals(float expected, float actual, float delta) {}
    public static void assertEquals(float expected, float actual, float delta, String message) {}
    public static void assertEquals(boolean expected, boolean actual) {}
    public static void assertEquals(boolean expected, boolean actual, String message) {}
    public static void assertEquals(char expected, char actual) {}
    public static void assertEquals(char expected, char actual, String message) {}
    public static void assertEquals(short expected, short actual) {}
    public static void assertEquals(short expected, short actual, String message) {}
    public static void assertEquals(byte expected, byte actual) {}
    public static void assertEquals(byte expected, byte actual, String message) {}
    public static void assertEquals(Object expected, Object actual) {}
    public static void assertEquals(Object expected, Object actual, String message) {}
    public static void assertNotEquals(int unexpected, int actual) {}
    public static void assertNotEquals(int unexpected, int actual, String message) {}
    public static void assertNotEquals(long unexpected, long actual) {}
    public static void assertNotEquals(long unexpected, long actual, String message) {}
    public static void assertNotEquals(double unexpected, double actual) {}
    public static void assertNotEquals(double unexpected, double actual, String message) {}
    public static void assertNotEquals(Object unexpected, Object actual) {}
    public static void assertNotEquals(Object unexpected, Object actual, String message) {}
    public static void assertTrue(boolean condition) {}
    public static void assertTrue(boolean condition, String message) {}
    public static void assertFalse(boolean condition) {}
    public static void assertFalse(boolean condition, String message) {}
    public static void assertNull(Object actual) {}
    public static void assertNull(Object actual, String message) {}
    public static void assertNotNull(Object actual) {}
    public static void assertNotNull(Object actual, String message) {}
    public static void assertSame(Object expected, Object actual) {}
    public static void assertSame(Object expected, Object actual, String message) {}
    public static void assertNotSame(Object unexpected, Object actual) {}
    public static void assertNotSame(Object unexpected, Object actual, String message) {}
    public static void assertArrayEquals(int[] expected, int[] actual) {}
    public static void assertArrayEquals(int[] expected, int[] actual, String message) {}
    public static void assertArrayEquals(long[] expected, long[] actual) {}
    public static void assertArrayEquals(long[] expected, long[] actual, String message) {}
    public static void assertArrayEquals(byte[] expected, byte[] actual) {}
    public static void assertArrayEquals(byte[] expected, byte[] actual, String message) {}
    public static void assertArrayEquals(Object[] expected, Object[] actual) {}
    public static void assertArrayEquals(Object[] expected, Object[] actual, String message) {}
    public static <T extends Throwable> T assertThrows(Class<T> expectedType, Executable executable) { return null; }
    public static <T extends Throwable> T assertThrows(Class<T> expectedType, Executable executable, String message) { return null; }
    public static <T extends Throwable> T assertThrowsExactly(Class<T> expectedType, Executable executable) { return null; }
    public static <T extends Throwable> T assertThrowsExactly(Class<T> expectedType, Executable executable, String message) { return null; }
    public static void assertDoesNotThrow(Executable executable) {}
    public static void assertDoesNotThrow(Executable executable, String message) {}
    public static <T> T assertDoesNotThrow(ThrowingSupplier<T> supplier) { return null; }
    public static <T> T assertDoesNotThrow(ThrowingSupplier<T> supplier, String message) { return null; }
    public static void assertAll(Executable... executables) {}
    public static void assertAll(String heading, Executable... executables) {}
    public static void assertAll(Collection<Executable> executables) {}
    public static void assertAll(String heading, Collection<Executable> executables) {}
    public static <V> V fail() { return null; }
    public static <V> V fail(String message) { return null; }
    public static <V> V fail(Throwable cause) { return null; }
    public static <V> V fail(String message, Throwable cause) { return null; }
}
",
        ),
        (
            "org/junit/jupiter/params/ParameterizedTest.java",
            "package org.junit.jupiter.params;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface ParameterizedTest {\n\
                 String DEFAULT_DISPLAY_NAME = \"[{index}] {argumentsWithNames}\";\n\
                 String name() default DEFAULT_DISPLAY_NAME;\n\
             }\n",
        ),
        (
            "org/junit/jupiter/params/provider/ValueSource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface ValueSource {\n\
                 short[] shorts() default {};\n\
                 byte[] bytes() default {};\n\
                 int[] ints() default {};\n\
                 long[] longs() default {};\n\
                 float[] floats() default {};\n\
                 double[] doubles() default {};\n\
                 char[] chars() default {};\n\
                 boolean[] booleans() default {};\n\
                 String[] strings() default {};\n\
                 Class<?>[] classes() default {};\n\
             }\n",
        ),
        (
            "org/junit/jupiter/params/provider/CsvSource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface CsvSource {\n\
                 String[] value() default {};\n\
                 String textBlock() default \"\";\n\
                 char delimiter() default ',';\n\
                 String delimiterString() default \"\";\n\
                 String[] nullValues() default {};\n\
             }\n",
        ),
        (
            "org/junit/jupiter/params/provider/EnumSource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface EnumSource {\n\
                 Class<? extends Enum<?>> value() default NullEnum.class;\n\
                 String[] names() default {};\n\
                 Mode mode() default Mode.INCLUDE;\n\
                 enum Mode { INCLUDE, EXCLUDE, MATCH_ALL, MATCH_ANY }\n\
                 enum NullEnum {}\n\
             }\n",
        ),
        (
            "org/junit/jupiter/params/provider/NullSource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface NullSource {}\n",
        ),
        (
            "org/junit/jupiter/params/provider/EmptySource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface EmptySource {}\n",
        ),
        (
            "org/junit/jupiter/params/provider/NullAndEmptySource.java",
            "package org.junit.jupiter.params.provider;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface NullAndEmptySource {}\n",
        ),
        (
            "org/junit/Test.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface Test {\n\
                 class None extends Throwable {}\n\
                 Class<? extends Throwable> expected() default None.class;\n\
                 long timeout() default 0L;\n\
             }\n",
        ),
        (
            "org/junit/Before.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface Before {}\n",
        ),
        (
            "org/junit/After.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface After {}\n",
        ),
        (
            "org/junit/BeforeClass.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface BeforeClass {}\n",
        ),
        (
            "org/junit/AfterClass.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target(ElementType.METHOD)\n\
             public @interface AfterClass {}\n",
        ),
        (
            "org/junit/Ignore.java",
            "package org.junit;\n\
             import java.lang.annotation.*;\n\
             @Retention(RetentionPolicy.RUNTIME)\n\
             @Target({ElementType.TYPE, ElementType.METHOD})\n\
             public @interface Ignore { String value() default \"\"; }\n",
        ),
        (
            "org/junit/Assume.java",
            r"package org.junit;
public class Assume {
    public static void assumeTrue(boolean b) {}
    public static void assumeTrue(String message, boolean b) {}
    public static void assumeFalse(boolean b) {}
    public static void assumeFalse(String message, boolean b) {}
    public static void assumeNotNull(Object... objects) {}
}
",
        ),
        (
            "org/junit/Assert.java",
            r"package org.junit;
public class Assert {
    public static void assertEquals(long expected, long actual) {}
    public static void assertEquals(String message, long expected, long actual) {}
    public static void assertEquals(double expected, double actual, double delta) {}
    public static void assertEquals(String message, double expected, double actual, double delta) {}
    public static void assertEquals(Object expected, Object actual) {}
    public static void assertEquals(String message, Object expected, Object actual) {}
    public static void assertNotEquals(long unexpected, long actual) {}
    public static void assertNotEquals(String message, long unexpected, long actual) {}
    public static void assertNotEquals(Object unexpected, Object actual) {}
    public static void assertNotEquals(String message, Object unexpected, Object actual) {}
    public static void assertTrue(boolean condition) {}
    public static void assertTrue(String message, boolean condition) {}
    public static void assertFalse(boolean condition) {}
    public static void assertFalse(String message, boolean condition) {}
    public static void assertNull(Object actual) {}
    public static void assertNull(String message, Object actual) {}
    public static void assertNotNull(Object actual) {}
    public static void assertNotNull(String message, Object actual) {}
    public static void assertSame(Object expected, Object actual) {}
    public static void assertSame(String message, Object expected, Object actual) {}
    public static void assertNotSame(Object unexpected, Object actual) {}
    public static void assertNotSame(String message, Object unexpected, Object actual) {}
    public static void assertArrayEquals(int[] expected, int[] actual) {}
    public static void assertArrayEquals(String message, int[] expected, int[] actual) {}
    public static void assertArrayEquals(Object[] expected, Object[] actual) {}
    public static void assertArrayEquals(String message, Object[] expected, Object[] actual) {}
    public static void fail() {}
    public static void fail(String message) {}
}
",
        ),
    ];

    write_files(root, files)
}

/// Materialize lightweight `kotlin.test` compile-time shims for `kotlinc`.
pub(super) fn write_kotlin_test_compile_shims(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let files: &[(&str, &str)] = &[(
        "kotlin/test/Assertions.kt",
        r#"@file:JvmName("AssertionsKt")
package kotlin.test

import kotlin.reflect.KClass

@Retention(AnnotationRetention.RUNTIME)
@Target(AnnotationTarget.FUNCTION)
annotation class Test

@Retention(AnnotationRetention.RUNTIME)
@Target(AnnotationTarget.FUNCTION)
annotation class BeforeTest

@Retention(AnnotationRetention.RUNTIME)
@Target(AnnotationTarget.FUNCTION)
annotation class AfterTest

@Retention(AnnotationRetention.RUNTIME)
@Target(AnnotationTarget.CLASS, AnnotationTarget.FUNCTION)
annotation class Ignore

fun <T> assertEquals(expected: T, actual: T, message: String? = null) {}
fun <T> assertNotEquals(illegal: T, actual: T, message: String? = null) {}
fun assertTrue(actual: Boolean, message: String? = null) {}
fun assertFalse(actual: Boolean, message: String? = null) {}
fun assertNull(actual: Any?, message: String? = null) {}
fun <T : Any> assertNotNull(actual: T?, message: String? = null): T = actual!!
fun <T> assertSame(expected: T, actual: T, message: String? = null) {}
fun <T> assertNotSame(illegal: T, actual: T, message: String? = null) {}
fun <T> assertContentEquals(expected: Iterable<T>?, actual: Iterable<T>?, message: String? = null) {}
fun assertFails(message: String? = null, block: () -> Unit): Throwable = RuntimeException()
fun <T : Throwable> assertFailsWith(exceptionClass: KClass<T>, message: String? = null, block: () -> Unit): T {
    throw RuntimeException()
}
fun <T> expect(expected: T, message: String? = null, block: () -> T) {}
fun fail(message: String? = null): Nothing { throw AssertionError(message) }
"#,
    )];
    write_files(root, files)
}

fn write_files(root: &Path, files: &[(&str, &str)]) -> std::io::Result<Vec<PathBuf>> {
    let mut written = Vec::with_capacity(files.len());
    for (rel, content) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        written.push(path);
    }
    Ok(written)
}
