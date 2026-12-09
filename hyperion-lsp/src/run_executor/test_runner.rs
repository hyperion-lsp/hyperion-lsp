// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Zero-JVM in-process JUnit 5, JUnit 4, and `kotlin.test` test runner.
//!
//! Compiles (or reuses fresh Gradle/Maven compiled classes for) a test class
//! and executes `@BeforeAll`, `@BeforeEach`, `@Test`, `@ParameterizedTest`,
//! `@Nested`, `@DisplayName`, `@Disabled`/`@Ignore`, `Assumptions`,
//! `@AfterEach`, and `@AfterAll` directly inside [`VirtualMachine`].
//! Standalone Java tests run with zero external JUnit JARs via lightweight
//! compile-time shims backed by Hyperion's built-in native JUnit/OpenTest4J
//! assertions; standalone Kotlin tests fall back to `kotlinc` when available.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use hyperion_bytecode::descriptor::{DescriptorType, MethodDescriptor};
use hyperion_bytecode::interpreter::heap::ArrayElementType;
use hyperion_bytecode::interpreter::{MemoryConfig, ObjectRef, VMError, Value, VirtualMachine};
use hyperion_bytecode::junit_metadata::{
    parse_class_junit_metadata, split_csv_row, ClassJUnitMetadata, EnumSourceMode,
    MethodJUnitMetadata, ParamArgSource, ParamLiteral,
};
use hyperion_kotlin::syntax::SyntaxKind as KtKind;
use hyperion_parser::syntax::{SyntaxKind as JKind, SyntaxNode as JNode};
use tower_lsp::lsp_types::MessageType;

use super::junit_shims::{write_junit_compile_shims, write_kotlin_test_compile_shims};
use super::{
    absolute_paths, compiler_command, dedupe_paths, find_module_project_with_cache_in,
    is_non_java_source, load_vm_classes_for_generation, plan_project_run_with_project_classpaths,
    receive_reader, resolve_sources, run_output_dir_for, source_differs_from_disk,
    spawn_bounded_reader, verified_project_output_dirs_in, write_source_override,
    GenerationBoundClassLoadError, InvocationCleanup, ProcessSupervisor, ProjectRunDecision,
    DEFAULT_TIMEOUT_MS,
};
use crate::project_classpath;

/// Outcome of executing a single `@Test` or `@ParameterizedTest` invocation.
#[derive(Debug, Clone)]
pub struct TestCaseResult {
    pub class_name: String,
    pub method_name: String,
    pub display_name: Option<String>,
    pub passed: bool,
    pub skipped: bool,
    pub duration_ms: u64,
    pub failure_class: Option<String>,
    pub failure_message: Option<String>,
    pub stack_trace: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Aggregated result of running one or more tests in a class (and its `@Nested` classes).
#[derive(Debug, Clone)]
pub struct TestRunOutcome {
    pub class_name: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub results: Vec<TestCaseResult>,
    pub log_lines: Vec<(MessageType, String)>,
    pub summary_type: MessageType,
    pub summary: String,
}

impl TestRunOutcome {
    fn error(class_name: impl Into<String>, message: impl Into<String>) -> Self {
        let class_name = class_name.into();
        let message = message.into();
        Self {
            class_name,
            total: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
            results: Vec::new(),
            log_lines: vec![(MessageType::ERROR, message.clone())],
            summary_type: MessageType::ERROR,
            summary: message,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct DiscoveredTestPlan {
    class_name: String,
    before_all: Vec<String>,
    before_each: Vec<String>,
    tests: Vec<String>,
    after_each: Vec<String>,
    after_all: Vec<String>,
    requested_method: Option<String>,
    include_nested: bool,
}

/// Compile (or reuse fresh project outputs for) and execute JUnit / `kotlin.test`
/// tests in-process inside Hyperion's bytecode VM.
///
/// When `method_name` is `Some`, only that test method is run (still wrapped in
/// `@BeforeAll` / `@BeforeEach` / `@AfterEach` / `@AfterAll`, including enclosing
/// `@Nested` lifecycles). When `None`, all `@Test` / `@ParameterizedTest` methods
/// in the target class and its `@Nested` inner classes are run (with `@Disabled`
/// / `@Ignore` tests reported as skipped).
///
/// Never executes `main(String[])` as a substitute for a test.
pub(crate) fn compile_and_run_tests_with_project_classpaths(
    file_path: &Path,
    source_text: &str,
    requested_class_name: Option<&str>,
    requested_method_name: Option<&str>,
    workspace_root: Option<&Path>,
    project_classpaths: &project_classpath::ProjectClasspathStore,
) -> TestRunOutcome {
    let plan = match discover_test_plan(
        file_path,
        source_text,
        requested_class_name,
        requested_method_name,
    ) {
        Ok(plan) => plan,
        Err(msg) => {
            return TestRunOutcome::error(requested_class_name.unwrap_or(""), msg);
        }
    };

    let (source_root, sources) = match resolve_sources(file_path, source_text) {
        Ok(v) => v,
        Err(e) => return TestRunOutcome::error(&plan.class_name, format!("Cannot run tests: {e}")),
    };

    let has_unsaved_edits = source_differs_from_disk(file_path, source_text);
    let decision = if has_unsaved_edits {
        ProjectRunDecision::Fallback {
            reason: "source has unsaved in-memory edits".to_string(),
        }
    } else {
        plan_project_run_with_project_classpaths(
            &source_root,
            &sources,
            &plan.class_name,
            workspace_root,
            project_classpaths,
        )
    };

    match decision {
        ProjectRunDecision::Run {
            classpath,
            generation,
        } => {
            let mut log_lines = vec![(
                MessageType::INFO,
                format!("Mode: project classpath ({} entries)", classpath.len()),
            )];
            let classes = match load_vm_classes_for_generation(
                &classpath,
                generation.as_deref(),
                || {},
            ) {
                Ok(classes) => classes,
                Err(GenerationBoundClassLoadError::Classpath(err)) => {
                    return TestRunOutcome::error(
                        &plan.class_name,
                        format!("Cannot run tests: {err}"),
                    );
                }
                Err(GenerationBoundClassLoadError::GenerationChanged) => {
                    return TestRunOutcome::error(
                        &plan.class_name,
                        "Cannot run tests: project dependency generation changed while VM classes were loading",
                    );
                }
            };
            execute_test_plan_in_vm(&plan, &classpath, &classes, &mut log_lines)
        }
        ProjectRunDecision::Fallback { reason } => {
            if is_kotlin_file(file_path) {
                return compile_kotlin_single_file_and_run_tests(
                    &plan,
                    &source_root,
                    sources,
                    file_path,
                    source_text,
                    has_unsaved_edits,
                    workspace_root,
                    project_classpaths,
                    reason,
                );
            }
            if is_non_java_source(file_path, &source_root) {
                return TestRunOutcome::error(
                    &plan.class_name,
                    format!(
                        "Cannot run Scala/Groovy tests with single-file javac: {reason}. \
                         Build the project first so its compiled output can be reused."
                    ),
                );
            }
            compile_single_file_and_run_tests(
                &plan,
                &source_root,
                sources,
                file_path,
                source_text,
                has_unsaved_edits,
                workspace_root,
                project_classpaths,
                Some(reason),
            )
        }
    }
}

fn is_kotlin_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("kt") || e.eq_ignore_ascii_case("kts"))
}

/// When `source_root` is a standard test source root (`.../src/test/java`,
/// `.../src/integrationTest/java`, or `.../src/it/java`), return its sibling
/// `.../src/main/java` directory if present so single-file `javac` can compile
/// referenced main classes on demand without requiring a prior Maven/Gradle build.
fn sibling_main_java_source_root(source_root: &Path) -> Option<PathBuf> {
    let lang = source_root.file_name()?.to_str()?;
    if !lang.eq_ignore_ascii_case("java") {
        return None;
    }
    let test_dir = source_root.parent()?;
    let test_name = test_dir.file_name()?.to_str()?;
    if !matches!(test_name, "test" | "integrationTest" | "it") {
        return None;
    }
    let src_dir = test_dir.parent()?;
    if src_dir.file_name()?.to_str()? != "src" {
        return None;
    }
    let main_root = src_dir.join("main").join("java");
    main_root.is_dir().then_some(main_root)
}

fn collect_dependency_classpaths(
    source_root: &Path,
    source_files_for_validation: &[PathBuf],
    workspace_root: Option<&Path>,
    project_classpaths: &project_classpath::ProjectClasspathStore,
) -> (
    Vec<PathBuf>,
    Vec<PathBuf>,
    Option<project_classpath::ExecutionClasspathSnapshot>,
) {
    let project =
        find_module_project_with_cache_in(source_root, workspace_root, project_classpaths);
    let generation = workspace_root.and_then(|workspace| {
        let project = project
            .as_ref()
            .map(|(root, _, _, source_set)| (root.as_path(), source_set.as_str()));
        project_classpaths.execution_classpath_snapshot(workspace, project)
    });
    let (verified_compile_outputs, verified_runtime_outputs) = verified_project_output_dirs_in(
        workspace_root,
        source_root,
        source_files_for_validation,
        project_classpaths,
        generation.as_ref(),
    );
    let mut compile_cp = verified_compile_outputs;
    let mut runtime_cp = verified_runtime_outputs;
    if project.is_some() {
        if let Some(cached) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.project.clone())
        {
            compile_cp.extend(cached.compile_dependency_jars);
            runtime_cp.extend(cached.dependency_jars);
        } else {
            if let Some(jars) = generation
                .as_ref()
                .and_then(|snapshot| snapshot.dependency_jars.clone())
            {
                compile_cp.extend(jars);
            }
            if let Some(jars) = generation
                .as_ref()
                .and_then(|snapshot| snapshot.runtime_dependency_jars.clone())
            {
                runtime_cp.extend(jars);
            }
        }
    } else {
        if let Some(jars) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.dependency_jars.clone())
        {
            compile_cp.extend(jars);
        }
        if let Some(jars) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.runtime_dependency_jars.clone())
        {
            runtime_cp.extend(jars);
        }
    }
    (
        dedupe_paths(compile_cp),
        dedupe_paths(runtime_cp),
        generation,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn compile_single_file_and_run_tests(
    plan: &DiscoveredTestPlan,
    source_root: &Path,
    sources: Vec<PathBuf>,
    file_path: &Path,
    source_text: &str,
    has_unsaved_edits: bool,
    workspace_root: Option<&Path>,
    project_classpaths: &project_classpath::ProjectClasspathStore,
    fallback_reason: Option<String>,
) -> TestRunOutcome {
    let out_dir = run_output_dir_for(workspace_root, source_root);
    if let Err(e) = fs::create_dir_all(&out_dir) {
        return TestRunOutcome::error(
            &plan.class_name,
            format!(
                "Cannot run tests: failed to create build output directory {}: {e}",
                out_dir.display()
            ),
        );
    }
    let mut cleanup = InvocationCleanup::new(out_dir.clone());

    let source_files_for_validation = sources.clone();
    let mut compile_sources = sources;
    if has_unsaved_edits {
        match write_source_override(workspace_root, source_root, file_path, source_text) {
            Ok(path) => {
                if let Some(parent) = path.parent() {
                    cleanup.add_directory(parent.to_path_buf());
                }
                if let Some(index) = compile_sources.iter().position(|s| s == file_path) {
                    compile_sources[index] = path;
                } else {
                    compile_sources.push(path);
                }
            }
            Err(e) => {
                return TestRunOutcome::error(&plan.class_name, format!("Cannot run tests: {e}"));
            }
        }
    }

    let mut log_lines = vec![(
        MessageType::INFO,
        match &fallback_reason {
            Some(reason) => {
                format!(
                    "Mode: single-file javac test runner (project classpath not used: {reason})"
                )
            }
            None => "Mode: single-file javac test runner".to_string(),
        },
    )];

    let (mut compile_dependency_classpath, runtime_dependency_classpath, generation) =
        collect_dependency_classpaths(
            source_root,
            &source_files_for_validation,
            workspace_root,
            project_classpaths,
        );

    let has_junit_jar = compile_dependency_classpath.iter().any(|p| {
        let lower = p.to_string_lossy().to_ascii_lowercase();
        lower.contains("junit") || lower.contains("opentest4j")
    });
    let mut injected_shims = false;
    if !has_junit_jar {
        let shim_src_dir = out_dir.join("_junit_shim_src");
        let shim_out_dir = out_dir.join("_junit_shim_classes");
        if let Ok(shim_files) = write_junit_compile_shims(&shim_src_dir) {
            if fs::create_dir_all(&shim_out_dir).is_ok()
                && compile_java_sources(&shim_out_dir, &[], &shim_files).is_ok()
            {
                compile_dependency_classpath.push(shim_out_dir);
                injected_shims = true;
            }
        }
    }

    log_lines.push((
        MessageType::INFO,
        format!(
            "Compiling {} test source file(s) from {} -> {}",
            compile_sources.len(),
            source_root.display(),
            out_dir.display()
        ),
    ));

    let mut cmd = compiler_command("javac", &out_dir);
    cmd.arg("-d").arg(&out_dir).arg("-encoding").arg("UTF-8");
    if let Some(main_root) = sibling_main_java_source_root(source_root) {
        let source_path = absolute_paths(&[source_root.to_path_buf(), main_root]);
        if let Ok(joined_sp) = std::env::join_paths(source_path) {
            cmd.arg("-sourcepath").arg(joined_sp);
        }
    }
    if !compile_dependency_classpath.is_empty() {
        let joined = match std::env::join_paths(absolute_paths(&compile_dependency_classpath)) {
            Ok(joined) => joined,
            Err(error) => {
                return TestRunOutcome::error(
                    &plan.class_name,
                    format!("Cannot run tests: failed to assemble javac classpath: {error}"),
                );
            }
        };
        cmd.arg("-classpath").arg(joined);
    }
    cmd.args(absolute_paths(&compile_sources));

    let compile_res = run_compiler_command(cmd, "javac", &plan.class_name, &mut log_lines);
    if let Err(outcome) = compile_res {
        return *outcome;
    }

    if injected_shims {
        let _ = fs::remove_dir_all(out_dir.join("_junit_shim_src"));
        let _ = fs::remove_dir_all(out_dir.join("_junit_shim_classes"));
    }

    let mut runtime_classpath = vec![out_dir.clone()];
    runtime_classpath.extend(runtime_dependency_classpath);
    let classes = match load_vm_classes_for_generation(
        &runtime_classpath,
        generation.as_ref(),
        || {},
    ) {
        Ok(classes) => classes,
        Err(GenerationBoundClassLoadError::Classpath(err)) => {
            return TestRunOutcome::error(&plan.class_name, format!("Cannot run tests: {err}"));
        }
        Err(GenerationBoundClassLoadError::GenerationChanged) => {
            return TestRunOutcome::error(
                &plan.class_name,
                "Cannot run tests: project dependency generation changed while VM classes were loading",
            );
        }
    };
    drop(cleanup);

    execute_test_plan_in_vm(plan, &runtime_classpath, &classes, &mut log_lines)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn compile_kotlin_single_file_and_run_tests(
    plan: &DiscoveredTestPlan,
    source_root: &Path,
    sources: Vec<PathBuf>,
    file_path: &Path,
    source_text: &str,
    has_unsaved_edits: bool,
    workspace_root: Option<&Path>,
    project_classpaths: &project_classpath::ProjectClasspathStore,
    fallback_reason: String,
) -> TestRunOutcome {
    let out_dir = run_output_dir_for(workspace_root, source_root);
    if let Err(e) = fs::create_dir_all(&out_dir) {
        return TestRunOutcome::error(
            &plan.class_name,
            format!(
                "Cannot run tests: failed to create build output directory {}: {e}",
                out_dir.display()
            ),
        );
    }
    let mut cleanup = InvocationCleanup::new(out_dir.clone());

    let source_files_for_validation = sources.clone();
    let mut kt_sources: Vec<PathBuf> = sources.into_iter().filter(|p| is_kotlin_file(p)).collect();
    if kt_sources.is_empty() {
        kt_sources.push(file_path.to_path_buf());
    }
    if has_unsaved_edits {
        match write_source_override(workspace_root, source_root, file_path, source_text) {
            Ok(path) => {
                if let Some(parent) = path.parent() {
                    cleanup.add_directory(parent.to_path_buf());
                }
                if let Some(index) = kt_sources.iter().position(|s| s == file_path) {
                    kt_sources[index] = path;
                } else {
                    kt_sources.push(path);
                }
            }
            Err(e) => {
                return TestRunOutcome::error(&plan.class_name, format!("Cannot run tests: {e}"));
            }
        }
    }

    let mut log_lines = vec![(
        MessageType::INFO,
        format!(
            "Mode: single-file kotlinc test runner (project classpath not used: {fallback_reason})"
        ),
    )];

    let (mut compile_cp, runtime_cp, generation) = collect_dependency_classpaths(
        source_root,
        &source_files_for_validation,
        workspace_root,
        project_classpaths,
    );

    let has_junit_jar = compile_cp.iter().any(|p| {
        let lower = p.to_string_lossy().to_ascii_lowercase();
        lower.contains("junit") || lower.contains("opentest4j")
    });
    if !has_junit_jar {
        let shim_src_dir = out_dir.join("_junit_shim_src");
        let shim_out_dir = out_dir.join("_junit_shim_classes");
        if let Ok(shim_files) = write_junit_compile_shims(&shim_src_dir) {
            if fs::create_dir_all(&shim_out_dir).is_ok()
                && compile_java_sources(&shim_out_dir, &[], &shim_files).is_ok()
            {
                compile_cp.push(shim_out_dir);
            }
        }
    }

    let has_kotlin_test_jar = compile_cp.iter().any(|p| {
        p.to_string_lossy()
            .to_ascii_lowercase()
            .contains("kotlin-test")
    });
    let mut shim_kt_sources = Vec::new();
    if !has_kotlin_test_jar {
        let kt_shim_dir = out_dir.join("_kotlin_test_shim_src");
        if let Ok(files) = write_kotlin_test_compile_shims(&kt_shim_dir) {
            shim_kt_sources = files;
        }
    }

    let mut cmd = compiler_command("kotlinc", &out_dir);
    cmd.arg("-d").arg(&out_dir);
    if !compile_cp.is_empty() {
        if let Ok(joined) = std::env::join_paths(absolute_paths(&compile_cp)) {
            cmd.arg("-classpath").arg(joined);
        }
    }
    cmd.args(absolute_paths(&kt_sources));
    cmd.args(absolute_paths(&shim_kt_sources));

    if let Err(mut outcome) = run_compiler_command(cmd, "kotlinc", &plan.class_name, &mut log_lines)
    {
        if outcome.summary.contains("not found on PATH") {
            *outcome = TestRunOutcome::error(
                &plan.class_name,
                format!(
                    "Cannot run Kotlin tests without compiled project outputs or `kotlinc` on PATH: \
                     {fallback_reason}. Build the project first (e.g. `./gradlew testClasses`) or install `kotlinc`."
                ),
            );
        }
        return *outcome;
    }

    // Remove shim outputs so VM dispatches to built-in natives.
    let _ = fs::remove_dir_all(out_dir.join("_junit_shim_src"));
    let _ = fs::remove_dir_all(out_dir.join("_junit_shim_classes"));
    let _ = fs::remove_dir_all(out_dir.join("_kotlin_test_shim_src"));
    if !has_kotlin_test_jar {
        let _ = fs::remove_dir_all(out_dir.join("kotlin").join("test"));
    }

    let mut runtime_classpath = vec![out_dir.clone()];
    runtime_classpath.extend(runtime_cp);
    let classes = match load_vm_classes_for_generation(
        &runtime_classpath,
        generation.as_ref(),
        || {},
    ) {
        Ok(classes) => classes,
        Err(GenerationBoundClassLoadError::Classpath(err)) => {
            return TestRunOutcome::error(&plan.class_name, format!("Cannot run tests: {err}"));
        }
        Err(GenerationBoundClassLoadError::GenerationChanged) => {
            return TestRunOutcome::error(
                &plan.class_name,
                "Cannot run tests: project dependency generation changed while VM classes were loading",
            );
        }
    };
    drop(cleanup);

    execute_test_plan_in_vm(plan, &runtime_classpath, &classes, &mut log_lines)
}

#[allow(clippy::too_many_lines)]
fn run_compiler_command(
    mut cmd: Command,
    compiler_name: &str,
    class_name: &str,
    log_lines: &mut Vec<(MessageType, String)>,
) -> Result<(), Box<TestRunOutcome>> {
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Box::new(TestRunOutcome::error(
                class_name,
                format!(
                    "Cannot run tests: `{compiler_name}` was not found on PATH. \
                     Install a JDK/toolchain and make sure `{compiler_name}` is on PATH."
                ),
            )));
        }
        Err(error) => {
            return Err(Box::new(TestRunOutcome::error(
                class_name,
                format!("Cannot run tests: failed to spawn {compiler_name}: {error}"),
            )));
        }
    };
    let supervisor = ProcessSupervisor::for_child(&child);
    let Some(child_stdout) = child.stdout.take() else {
        supervisor.terminate(&mut child);
        return Err(Box::new(TestRunOutcome::error(
            class_name,
            format!("Cannot run tests: {compiler_name} stdout pipe was not available"),
        )));
    };
    let Some(child_stderr) = child.stderr.take() else {
        supervisor.terminate(&mut child);
        return Err(Box::new(TestRunOutcome::error(
            class_name,
            format!("Cannot run tests: {compiler_name} stderr pipe was not available"),
        )));
    };
    let stdout_reader = spawn_bounded_reader(child_stdout);
    let stderr_reader = spawn_bounded_reader(child_stderr);
    let compile_deadline = Duration::from_millis(DEFAULT_TIMEOUT_MS.saturating_sub(100).max(1));
    let compile_started = Instant::now();
    let compile_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if compile_started.elapsed() >= compile_deadline => {
                supervisor.terminate(&mut child);
                let _ = receive_reader(&stdout_reader);
                let _ = receive_reader(&stderr_reader);
                return Err(Box::new(TestRunOutcome::error(
                    class_name,
                    format!(
                        "Cannot run tests: {compiler_name} timed out after {}ms",
                        compile_deadline.as_millis()
                    ),
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                supervisor.terminate(&mut child);
                let _ = receive_reader(&stdout_reader);
                let _ = receive_reader(&stderr_reader);
                return Err(Box::new(TestRunOutcome::error(
                    class_name,
                    format!("Cannot run tests: failed while waiting for {compiler_name}: {error}"),
                )));
            }
        }
    };
    let _ = receive_reader(&stdout_reader);
    let compile_stderr = receive_reader(&stderr_reader).unwrap_or_default();
    supervisor.terminate(&mut child);
    #[cfg(windows)]
    drop(supervisor);

    if !compile_stderr.is_empty() {
        log_lines.push((
            MessageType::WARNING,
            format!(
                "{compiler_name} output:\n{}",
                hyperion_layout::compiler_output(&compile_stderr)
            ),
        ));
    }
    if !compile_status.success() {
        let msg = format!(
            "Test compilation failed ({compiler_name} exit code {:?})",
            compile_status.code()
        );
        return Err(Box::new(TestRunOutcome {
            class_name: class_name.to_owned(),
            total: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
            results: Vec::new(),
            log_lines: std::mem::take(log_lines),
            summary_type: MessageType::ERROR,
            summary: msg,
        }));
    }
    Ok(())
}

fn compile_java_sources(
    out_dir: &Path,
    classpath: &[PathBuf],
    sources: &[PathBuf],
) -> Result<(), String> {
    let mut cmd = compiler_command("javac", out_dir);
    cmd.arg("-d").arg(out_dir).arg("-encoding").arg("UTF-8");
    if !classpath.is_empty() {
        if let Ok(joined) = std::env::join_paths(absolute_paths(classpath)) {
            cmd.arg("-classpath").arg(joined);
        }
    }
    cmd.args(absolute_paths(sources));
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(hyperion_layout::compiler_output(&output.stderr))
    }
}

// ---------------------------------------------------------------------------
// In-VM execution engine (with @ParameterizedTest, @Nested, @DisplayName,
// @Disabled/@Ignore, and Assumptions support)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn execute_test_plan_in_vm(
    plan: &DiscoveredTestPlan,
    classpath: &[PathBuf],
    classes: &[(String, Vec<u8>)],
    log_lines: &mut Vec<(MessageType, String)>,
) -> TestRunOutcome {
    if classes.is_empty() {
        return TestRunOutcome::error(
            &plan.class_name,
            "Cannot run tests: no .class files found on classpath",
        );
    }

    let config = MemoryConfig {
        max_instructions: DEFAULT_TIMEOUT_MS.saturating_mul(10_000),
        ..MemoryConfig::default()
    };
    let mut vm = VirtualMachine::new(config);
    vm.set_suppress_console(true);

    let root_internal = plan.class_name.replace('.', "/");
    if !classes.iter().any(|(name, _)| name == &root_internal) {
        let entries = classpath
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return TestRunOutcome::error(
            &plan.class_name,
            format!(
                "Cannot run tests: class '{}' not found on classpath [{entries}]",
                plan.class_name
            ),
        );
    }

    let load_report = vm.load_classes_from_bytes(classes);
    if !load_report.is_loaded(&root_internal) {
        let detail = load_report
            .failure_for(&root_internal)
            .map_or("no linked definition was produced", |f| f.error.as_str());
        return TestRunOutcome::error(
            &plan.class_name,
            format!(
                "Cannot run tests: failed to link '{}': {detail}",
                plan.class_name
            ),
        );
    }

    // Parse JUnit runtime annotations and inner-class structure only for the target
    // test class and its nested classes (avoiding scanning tens of thousands of
    // dependency classes on large Maven/Gradle classpaths).
    let nested_prefix = format!("{root_internal}$");
    let mut metadata_map: HashMap<String, ClassJUnitMetadata> = HashMap::new();
    for (name, bytes) in classes {
        if name == &root_internal || name.starts_with(&nested_prefix) {
            if let Some(meta) = parse_class_junit_metadata(bytes) {
                metadata_map.insert(name.clone(), meta);
            }
        }
    }

    // Collect the list of classes to run: the requested class plus any @Nested
    // child classes recursively (unless a single method was requested).
    let mut target_classes = vec![root_internal.clone()];
    if plan.include_nested {
        collect_nested_class_order(&root_internal, &metadata_map, &mut target_classes);
    }

    let mut results = Vec::new();
    let mut before_all_ran: HashSet<String> = HashSet::new();
    let mut after_all_pending: Vec<String> = Vec::new();

    for target_internal in &target_classes {
        let chain = enclosing_class_chain(target_internal, &metadata_map);
        let class_disabled = chain
            .iter()
            .find_map(|cls| metadata_map.get(cls).and_then(|m| m.disabled.clone()));

        // Run @BeforeAll hooks outer-to-inner (once per class) when not disabled.
        if class_disabled.is_none() {
            for cls in &chain {
                if before_all_ran.insert(cls.clone()) {
                    let hooks = before_all_hooks_for(cls, plan, &metadata_map);
                    for hook in &hooks {
                        if let Err(err) = vm.invoke_static(cls, hook, "()V", &[]) {
                            let (exc_cls, msg, _) = describe_vm_error(&vm, err);
                            return TestRunOutcome::error(
                                &plan.class_name,
                                format!(
                                    "@BeforeAll '{hook}' in '{}' failed: {exc_cls}{}",
                                    cls.replace('/', "."),
                                    format_opt_msg(&msg)
                                ),
                            );
                        }
                    }
                    after_all_pending.push(cls.clone());
                }
            }
        }

        let target_dot = target_internal.replace('/', ".");
        let methods =
            select_methods_for_class(target_internal, &root_internal, plan, &metadata_map);

        for method in methods {
            let method_disabled = class_disabled.clone().or_else(|| method.disabled.clone());
            if let Some(reason) = method_disabled {
                let display = method.display_name.clone();
                let label = display.as_deref().unwrap_or(&method.name);
                let reason_opt = (!reason.is_empty()).then_some(reason);
                log_lines.push((
                    MessageType::INFO,
                    format!(
                        "⊘ {target_dot}.{label} (skipped{})",
                        format_opt_msg(&reason_opt)
                    ),
                ));
                results.push(TestCaseResult {
                    class_name: target_dot.clone(),
                    method_name: method.name.clone(),
                    display_name: display,
                    passed: false,
                    skipped: true,
                    duration_ms: 0,
                    failure_class: None,
                    failure_message: reason_opt,
                    stack_trace: None,
                    stdout: String::new(),
                    stderr: String::new(),
                });
                continue;
            }

            if method.is_parameterized {
                run_parameterized_method(
                    &mut vm,
                    &chain,
                    target_internal,
                    &target_dot,
                    &method,
                    plan,
                    &metadata_map,
                    log_lines,
                    &mut results,
                );
            } else {
                let display = method.display_name.clone();
                let result = run_single_invocation(
                    &mut vm,
                    &chain,
                    target_internal,
                    &target_dot,
                    &method.name,
                    &method.descriptor,
                    method.is_static,
                    &[],
                    display,
                    plan,
                    &metadata_map,
                    log_lines,
                );
                results.push(result);
            }
        }
    }

    // Always attempt @AfterAll hooks inner-to-outer.
    for cls in after_all_pending.iter().rev() {
        let hooks = after_all_hooks_for(cls, plan, &metadata_map);
        for hook in &hooks {
            if let Err(err) = vm.invoke_static(cls, hook, "()V", &[]) {
                let (exc_cls, msg, _) = describe_vm_error(&vm, err);
                log_lines.push((
                    MessageType::WARNING,
                    format!(
                        "@AfterAll '{hook}' failed: {exc_cls}{}",
                        format_opt_msg(&msg)
                    ),
                ));
            }
        }
    }

    summarize_test_run(&plan.class_name, results, std::mem::take(log_lines))
}

fn summarize_test_run(
    class_name: &str,
    results: Vec<TestCaseResult>,
    log_lines: Vec<(MessageType, String)>,
) -> TestRunOutcome {
    let total = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    let skipped = results.iter().filter(|r| r.skipped).count();
    let failed = total.saturating_sub(passed + skipped);
    let summary_type = if failed == 0 {
        MessageType::INFO
    } else {
        MessageType::ERROR
    };
    let summary = if total == 1 {
        let only = &results[0];
        let label = only.display_name.as_deref().unwrap_or(&only.method_name);
        if only.passed {
            format!(
                "PASS {}.{} ({}ms)",
                only.class_name, label, only.duration_ms
            )
        } else if only.skipped {
            format!(
                "SKIP {}.{}{}",
                only.class_name,
                label,
                format_opt_msg(&only.failure_message)
            )
        } else {
            format!(
                "FAIL {}.{} — {}{}",
                only.class_name,
                label,
                only.failure_class.as_deref().unwrap_or("AssertionError"),
                format_opt_msg(&only.failure_message)
            )
        }
    } else if failed == 0 && skipped == 0 {
        format!("Tests passed: {passed}/{total} in {class_name}")
    } else if failed == 0 {
        format!("Tests passed: {passed}/{total} ({skipped} skipped) in {class_name}")
    } else if skipped == 0 {
        format!("Tests failed: {passed}/{total} passed, {failed} failed in {class_name}")
    } else {
        format!(
            "Tests failed: {passed}/{total} passed, {failed} failed, {skipped} skipped in {class_name}"
        )
    };

    TestRunOutcome {
        class_name: class_name.to_owned(),
        total,
        passed,
        failed,
        skipped,
        results,
        log_lines,
        summary_type,
        summary,
    }
}

fn collect_nested_class_order(
    parent: &str,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
    out: &mut Vec<String>,
) {
    let mut children: Vec<String> = metadata_map
        .values()
        .filter(|meta| meta.is_nested && meta.outer_class.as_deref() == Some(parent))
        .map(|meta| meta.internal_name.clone())
        .collect();
    children.sort();
    for child in children {
        if !out.contains(&child) {
            out.push(child.clone());
            collect_nested_class_order(&child, metadata_map, out);
        }
    }
}

fn enclosing_class_chain(
    target: &str,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<String> {
    let mut chain = vec![target.to_owned()];
    let mut cur = target.to_owned();
    let mut guard = 0;
    while guard < 16 {
        guard += 1;
        let Some(meta) = metadata_map.get(&cur) else {
            break;
        };
        let Some(outer) = meta.outer_class.as_ref() else {
            break;
        };
        if !meta.is_nested && meta.is_static_inner {
            break;
        }
        if !metadata_map.contains_key(outer) || chain.contains(outer) {
            break;
        }
        chain.push(outer.clone());
        cur = outer.clone();
    }
    chain.reverse();
    chain
}

fn before_all_hooks_for(
    cls: &str,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<String> {
    if let Some(meta) = metadata_map.get(cls) {
        let hooks: Vec<String> = meta
            .methods
            .iter()
            .filter(|m| m.is_before_all && m.descriptor == "()V")
            .map(|m| m.name.clone())
            .collect();
        if !hooks.is_empty() {
            return hooks;
        }
    }
    if cls == plan.class_name.replace('.', "/") {
        return plan.before_all.clone();
    }
    Vec::new()
}

fn after_all_hooks_for(
    cls: &str,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<String> {
    if let Some(meta) = metadata_map.get(cls) {
        let hooks: Vec<String> = meta
            .methods
            .iter()
            .filter(|m| m.is_after_all && m.descriptor == "()V")
            .map(|m| m.name.clone())
            .collect();
        if !hooks.is_empty() {
            return hooks;
        }
    }
    if cls == plan.class_name.replace('.', "/") {
        return plan.after_all.clone();
    }
    Vec::new()
}

fn before_each_hooks_for(
    cls: &str,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<String> {
    if let Some(meta) = metadata_map.get(cls) {
        let hooks: Vec<String> = meta
            .methods
            .iter()
            .filter(|m| m.is_before_each && m.descriptor == "()V")
            .map(|m| m.name.clone())
            .collect();
        if !hooks.is_empty() {
            return hooks;
        }
    }
    if cls == plan.class_name.replace('.', "/") {
        return plan.before_each.clone();
    }
    Vec::new()
}

fn after_each_hooks_for(
    cls: &str,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<String> {
    if let Some(meta) = metadata_map.get(cls) {
        let hooks: Vec<String> = meta
            .methods
            .iter()
            .filter(|m| m.is_after_each && m.descriptor == "()V")
            .map(|m| m.name.clone())
            .collect();
        if !hooks.is_empty() {
            return hooks;
        }
    }
    if cls == plan.class_name.replace('.', "/") {
        return plan.after_each.clone();
    }
    Vec::new()
}

fn select_methods_for_class(
    target_internal: &str,
    root_internal: &str,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Vec<MethodJUnitMetadata> {
    let filter_method = plan.requested_method.as_deref();
    if let Some(class_meta) = metadata_map.get(target_internal) {
        let mut selected: Vec<MethodJUnitMetadata> = class_meta
            .methods
            .iter()
            .filter(|m| m.is_test || m.is_parameterized)
            .filter(|m| filter_method.is_none_or(|req| m.name == req))
            .cloned()
            .collect();
        if !selected.is_empty() {
            // Preserve source declaration order for the root class when available.
            if target_internal == root_internal && !plan.tests.is_empty() {
                selected.sort_by_key(|m| {
                    plan.tests
                        .iter()
                        .position(|name| name == &m.name)
                        .unwrap_or(usize::MAX)
                });
            }
            return selected;
        }
    }

    // Fallback when bytecode lacked runtime annotations (e.g. custom retention):
    if target_internal == root_internal {
        return plan
            .tests
            .iter()
            .filter(|name| filter_method.is_none_or(|req| name.as_str() == req))
            .map(|name| MethodJUnitMetadata {
                name: name.clone(),
                descriptor: "()V".to_string(),
                is_static: false,
                is_test: true,
                is_parameterized: false,
                parameterized_name_pattern: None,
                display_name: None,
                disabled: None,
                is_before_all: false,
                is_before_each: false,
                is_after_each: false,
                is_after_all: false,
                arg_sources: Vec::new(),
            })
            .collect();
    }
    Vec::new()
}

#[allow(clippy::too_many_arguments)]
fn run_parameterized_method(
    vm: &mut VirtualMachine,
    chain: &[String],
    target_internal: &str,
    target_dot: &str,
    method: &MethodJUnitMetadata,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
    log_lines: &mut Vec<(MessageType, String)>,
    results: &mut Vec<TestCaseResult>,
) {
    let parsed_desc = match MethodDescriptor::parse(&method.descriptor) {
        Ok(d) => d,
        Err(err) => {
            results.push(TestCaseResult {
                class_name: target_dot.to_owned(),
                method_name: method.name.clone(),
                display_name: method.display_name.clone(),
                passed: false,
                skipped: false,
                duration_ms: 0,
                failure_class: Some("IllegalArgumentException".to_string()),
                failure_message: Some(format!(
                    "Invalid method descriptor '{}': {err}",
                    method.descriptor
                )),
                stack_trace: None,
                stdout: String::new(),
                stderr: String::new(),
            });
            return;
        }
    };

    let invocations =
        match expand_parameterized_invocations(vm, method, &parsed_desc.parameters, metadata_map) {
            Ok(inv) => inv,
            Err(msg) => {
                log_lines.push((
                    MessageType::ERROR,
                    format!("✗ {target_dot}.{} — {msg}", method.name),
                ));
                results.push(TestCaseResult {
                    class_name: target_dot.to_owned(),
                    method_name: method.name.clone(),
                    display_name: method.display_name.clone(),
                    passed: false,
                    skipped: false,
                    duration_ms: 0,
                    failure_class: Some("IllegalArgumentException".to_string()),
                    failure_message: Some(msg),
                    stack_trace: None,
                    stdout: String::new(),
                    stderr: String::new(),
                });
                return;
            }
        };

    let pattern = method
        .parameterized_name_pattern
        .as_deref()
        .unwrap_or("[{index}] {arguments}");
    let base_display = method.display_name.as_deref().unwrap_or(&method.name);

    for (idx, (arg_labels, arg_values)) in invocations.into_iter().enumerate() {
        let display =
            format_parameterized_display_name(pattern, idx + 1, base_display, &arg_labels);
        let full_display = format!("{base_display} {display}");
        let res = run_single_invocation(
            vm,
            chain,
            target_internal,
            target_dot,
            &method.name,
            &method.descriptor,
            method.is_static,
            &arg_values,
            Some(full_display),
            plan,
            metadata_map,
            log_lines,
        );
        results.push(res);
    }
}

fn format_parameterized_display_name(
    pattern: &str,
    index_1_based: usize,
    base_display: &str,
    arg_labels: &[String],
) -> String {
    let joined = arg_labels.join(", ");
    let mut out = pattern
        .replace("{index}", &index_1_based.to_string())
        .replace("{displayName}", base_display)
        .replace("{argumentsWithNames}", &joined)
        .replace("{arguments}", &joined);
    for (i, label) in arg_labels.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), label);
    }
    out
}

fn expand_parameterized_invocations(
    vm: &mut VirtualMachine,
    method: &MethodJUnitMetadata,
    params: &[DescriptorType],
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Result<Vec<(Vec<String>, Vec<Value>)>, String> {
    if method.arg_sources.is_empty() {
        return Err(format!(
            "@ParameterizedTest '{}' has no supported argument source \
             (@ValueSource, @CsvSource, @EnumSource, @NullSource, @EmptySource, @NullAndEmptySource)",
            method.name
        ));
    }
    let mut rows = Vec::new();
    for source in &method.arg_sources {
        match source {
            ParamArgSource::Null => {
                let first = params
                    .first()
                    .ok_or_else(|| "@NullSource requires at least 1 parameter".to_string())?;
                if !is_reference_descriptor(first) {
                    return Err(format!(
                        "Cannot pass null to primitive parameter type {first}"
                    ));
                }
                rows.push((
                    vec!["null".to_string()],
                    vec![Value::Reference(ObjectRef::Null)],
                ));
            }
            ParamArgSource::Empty => {
                let first = params
                    .first()
                    .ok_or_else(|| "@EmptySource requires at least 1 parameter".to_string())?;
                let (label, val) = allocate_empty_for_param(vm, first)?;
                rows.push((vec![label], vec![val]));
            }
            ParamArgSource::NullAndEmpty => {
                let first = params.first().ok_or_else(|| {
                    "@NullAndEmptySource requires at least 1 parameter".to_string()
                })?;
                if !is_reference_descriptor(first) {
                    return Err(format!(
                        "Cannot pass null to primitive parameter type {first}"
                    ));
                }
                rows.push((
                    vec!["null".to_string()],
                    vec![Value::Reference(ObjectRef::Null)],
                ));
                let (label, val) = allocate_empty_for_param(vm, first)?;
                rows.push((vec![label], vec![val]));
            }
            ParamArgSource::Values(literals) => {
                let first = params
                    .first()
                    .ok_or_else(|| "@ValueSource requires at least 1 parameter".to_string())?;
                for lit in literals {
                    let (label, val) = coerce_literal_to_param(vm, lit, first)?;
                    rows.push((vec![label], vec![val]));
                }
            }
            ParamArgSource::Csv {
                lines,
                delimiter,
                null_values,
            } => {
                for line in lines {
                    let cells = split_csv_row(line, *delimiter);
                    if cells.len() < params.len() {
                        return Err(format!(
                            "@CsvSource row '{line}' has {} column(s), expected {}",
                            cells.len(),
                            params.len()
                        ));
                    }
                    let mut labels = Vec::with_capacity(params.len());
                    let mut values = Vec::with_capacity(params.len());
                    for (cell, param_ty) in cells.iter().zip(params.iter()) {
                        if null_values.iter().any(|nv| nv == cell) {
                            if !is_reference_descriptor(param_ty) {
                                return Err(format!(
                                    "Cannot pass null value '{cell}' to primitive parameter {param_ty}"
                                ));
                            }
                            labels.push("null".to_string());
                            values.push(Value::Reference(ObjectRef::Null));
                        } else {
                            let val = coerce_csv_cell_to_param(vm, cell, param_ty)?;
                            labels.push(cell.clone());
                            values.push(val);
                        }
                    }
                    rows.push((labels, values));
                }
            }
            ParamArgSource::Enum {
                enum_class,
                names,
                mode,
            } => {
                let resolved_enum = enum_class
                    .clone()
                    .filter(|c| !c.ends_with("NullEnum"))
                    .or_else(|| match params.first() {
                        Some(DescriptorType::Class { name }) => Some(name.replace('.', "/")),
                        _ => None,
                    })
                    .ok_or_else(|| "@EnumSource could not determine enum class".to_string())?;
                let all_constants = metadata_map
                    .get(&resolved_enum)
                    .map(|m| m.enum_constants.clone())
                    .unwrap_or_default();
                let selected_names: Vec<String> = if names.is_empty() {
                    all_constants
                } else {
                    match mode {
                        EnumSourceMode::Include => {
                            if all_constants.is_empty() {
                                names.clone()
                            } else {
                                all_constants
                                    .into_iter()
                                    .filter(|c| names.iter().any(|n| n == c))
                                    .collect()
                            }
                        }
                        EnumSourceMode::Exclude => all_constants
                            .into_iter()
                            .filter(|c| !names.iter().any(|n| n == c))
                            .collect(),
                        EnumSourceMode::MatchAll => all_constants
                            .into_iter()
                            .filter(|c| {
                                names.iter().all(|pat| {
                                    regex::Regex::new(pat).is_ok_and(|re| re.is_match(c))
                                })
                            })
                            .collect(),
                        EnumSourceMode::MatchAny => all_constants
                            .into_iter()
                            .filter(|c| {
                                names.iter().any(|pat| {
                                    regex::Regex::new(pat).is_ok_and(|re| re.is_match(c))
                                })
                            })
                            .collect(),
                    }
                };
                for const_name in selected_names {
                    let val = vm.enum_constant(&resolved_enum, &const_name).map_err(|e| {
                        format!("Failed to resolve enum {resolved_enum}.{const_name}: {e}")
                    })?;
                    rows.push((vec![const_name], vec![val]));
                }
            }
        }
    }
    Ok(rows)
}

const fn is_reference_descriptor(ty: &DescriptorType) -> bool {
    matches!(
        ty,
        DescriptorType::Class { .. } | DescriptorType::Array { .. }
    )
}

fn allocate_empty_for_param(
    vm: &mut VirtualMachine,
    param_ty: &DescriptorType,
) -> Result<(String, Value), String> {
    match param_ty {
        DescriptorType::Class { name }
            if name == "java.lang.String" || name == "java.lang.CharSequence" =>
        {
            let s = vm
                .intern_string("")
                .map_err(|e| format!("Failed to allocate empty String: {e}"))?;
            Ok(("\"\"".to_string(), Value::Reference(s)))
        }
        DescriptorType::Class { name } => {
            let internal = name.replace('.', "/");
            let obj = vm
                .allocate_empty_collection(&internal)
                .map_err(|e| format!("Failed to allocate empty {name}: {e}"))?;
            Ok(("[]".to_string(), Value::Reference(obj)))
        }
        DescriptorType::Array { element_type, .. } => {
            let elem = match element_type.as_ref() {
                DescriptorType::Boolean => ArrayElementType::Boolean,
                DescriptorType::Byte => ArrayElementType::Byte,
                DescriptorType::Char => ArrayElementType::Char,
                DescriptorType::Short => ArrayElementType::Short,
                DescriptorType::Int => ArrayElementType::Int,
                DescriptorType::Long => ArrayElementType::Long,
                DescriptorType::Float => ArrayElementType::Float,
                DescriptorType::Double => ArrayElementType::Double,
                DescriptorType::Class { name } => {
                    ArrayElementType::Reference(name.replace('.', "/"))
                }
                _ => ArrayElementType::Reference("java/lang/Object".to_string()),
            };
            let arr = vm
                .allocate_empty_array(elem)
                .map_err(|e| format!("Failed to allocate empty array: {e}"))?;
            Ok(("[]".to_string(), Value::Reference(arr)))
        }
        other => Err(format!(
            "@EmptySource is not supported for parameter type {other}"
        )),
    }
}

fn coerce_literal_to_param(
    vm: &mut VirtualMachine,
    lit: &ParamLiteral,
    param_ty: &DescriptorType,
) -> Result<(String, Value), String> {
    match lit {
        ParamLiteral::String(s) => {
            let val = coerce_csv_cell_to_param(vm, s, param_ty)?;
            Ok((s.clone(), val))
        }
        ParamLiteral::Int(v) => Ok((v.to_string(), box_if_needed(vm, Value::Int(*v), param_ty)?)),
        ParamLiteral::Long(v) => Ok((v.to_string(), box_if_needed(vm, Value::Long(*v), param_ty)?)),
        ParamLiteral::Double(v) => Ok((
            v.to_string(),
            box_if_needed(vm, Value::Double(*v), param_ty)?,
        )),
        ParamLiteral::Float(v) => Ok((
            v.to_string(),
            box_if_needed(vm, Value::Float(*v), param_ty)?,
        )),
        ParamLiteral::Boolean(v) => Ok((
            v.to_string(),
            box_if_needed(vm, Value::Int(i32::from(*v)), param_ty)?,
        )),
        ParamLiteral::Char(v) => {
            let ch = char::from_u32(u32::from(*v)).unwrap_or('?');
            Ok((
                ch.to_string(),
                box_if_needed(vm, Value::Int(i32::from(*v)), param_ty)?,
            ))
        }
        ParamLiteral::Short(v) => Ok((
            v.to_string(),
            box_if_needed(vm, Value::Int(i32::from(*v)), param_ty)?,
        )),
        ParamLiteral::Byte(v) => Ok((
            v.to_string(),
            box_if_needed(vm, Value::Int(i32::from(*v)), param_ty)?,
        )),
        ParamLiteral::Class(internal) => {
            let cls = vm
                .intern_class(internal)
                .map_err(|e| format!("Failed to intern class {internal}: {e}"))?;
            Ok((internal.replace('/', "."), Value::Reference(cls)))
        }
    }
}

fn coerce_csv_cell_to_param(
    vm: &mut VirtualMachine,
    cell: &str,
    param_ty: &DescriptorType,
) -> Result<Value, String> {
    match param_ty {
        DescriptorType::Int => cell
            .parse::<i32>()
            .map(Value::Int)
            .map_err(|e| format!("Cannot parse '{cell}' as int: {e}")),
        DescriptorType::Long => cell
            .parse::<i64>()
            .map(Value::Long)
            .map_err(|e| format!("Cannot parse '{cell}' as long: {e}")),
        DescriptorType::Double => cell
            .parse::<f64>()
            .map(Value::Double)
            .map_err(|e| format!("Cannot parse '{cell}' as double: {e}")),
        DescriptorType::Float => cell
            .parse::<f32>()
            .map(Value::Float)
            .map_err(|e| format!("Cannot parse '{cell}' as float: {e}")),
        DescriptorType::Boolean => cell
            .parse::<bool>()
            .map(|b| Value::Int(i32::from(b)))
            .map_err(|e| format!("Cannot parse '{cell}' as boolean: {e}")),
        DescriptorType::Short => cell
            .parse::<i16>()
            .map(|v| Value::Int(i32::from(v)))
            .map_err(|e| format!("Cannot parse '{cell}' as short: {e}")),
        DescriptorType::Byte => cell
            .parse::<i8>()
            .map(|v| Value::Int(i32::from(v)))
            .map_err(|e| format!("Cannot parse '{cell}' as byte: {e}")),
        DescriptorType::Char => {
            let mut chars = cell.chars();
            let ch = chars
                .next()
                .ok_or_else(|| "Cannot parse empty string as char".to_string())?;
            Ok(Value::Int(ch as i32))
        }
        DescriptorType::Class { name } => match name.as_str() {
            "java.lang.String" | "java.lang.CharSequence" | "java.lang.Object" => vm
                .intern_string(cell)
                .map(Value::Reference)
                .map_err(|e| format!("Failed to intern string '{cell}': {e}")),
            "java.lang.Integer" => {
                let v = cell
                    .parse::<i32>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Integer: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Integer",
                    "(I)Ljava/lang/Integer;",
                    Value::Int(v),
                )
            }
            "java.lang.Long" => {
                let v = cell
                    .parse::<i64>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Long: {e}"))?;
                box_primitive(vm, "java/lang/Long", "(J)Ljava/lang/Long;", Value::Long(v))
            }
            "java.lang.Double" => {
                let v = cell
                    .parse::<f64>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Double: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Double",
                    "(D)Ljava/lang/Double;",
                    Value::Double(v),
                )
            }
            "java.lang.Float" => {
                let v = cell
                    .parse::<f32>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Float: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Float",
                    "(F)Ljava/lang/Float;",
                    Value::Float(v),
                )
            }
            "java.lang.Boolean" => {
                let v = cell
                    .parse::<bool>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Boolean: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Boolean",
                    "(Z)Ljava/lang/Boolean;",
                    Value::Int(i32::from(v)),
                )
            }
            "java.lang.Character" => {
                let ch = cell
                    .chars()
                    .next()
                    .ok_or_else(|| "Cannot parse empty string as Character".to_string())?;
                box_primitive(
                    vm,
                    "java/lang/Character",
                    "(C)Ljava/lang/Character;",
                    Value::Int(ch as i32),
                )
            }
            "java.lang.Short" => {
                let v = cell
                    .parse::<i16>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Short: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Short",
                    "(S)Ljava/lang/Short;",
                    Value::Int(i32::from(v)),
                )
            }
            "java.lang.Byte" => {
                let v = cell
                    .parse::<i8>()
                    .map_err(|e| format!("Cannot parse '{cell}' as Byte: {e}"))?;
                box_primitive(
                    vm,
                    "java/lang/Byte",
                    "(B)Ljava/lang/Byte;",
                    Value::Int(i32::from(v)),
                )
            }
            "java.lang.Class" => vm
                .intern_class(&cell.replace('.', "/"))
                .map(Value::Reference)
                .map_err(|e| format!("Failed to intern class '{cell}': {e}")),
            other => {
                // Attempt enum constant lookup first.
                let internal = other.replace('.', "/");
                vm.enum_constant(&internal, cell)
                    .map_err(|e| format!("Cannot convert '{cell}' to parameter type {other}: {e}"))
            }
        },
        other => Err(format!(
            "Unsupported @ParameterizedTest parameter type {other}"
        )),
    }
}

fn box_if_needed(
    vm: &mut VirtualMachine,
    val: Value,
    param_ty: &DescriptorType,
) -> Result<Value, String> {
    let DescriptorType::Class { name } = param_ty else {
        return Ok(val);
    };
    match (name.as_str(), &val) {
        ("java.lang.Integer" | "java.lang.Number" | "java.lang.Object", Value::Int(_)) => {
            box_primitive(vm, "java/lang/Integer", "(I)Ljava/lang/Integer;", val)
        }
        ("java.lang.Long" | "java.lang.Number" | "java.lang.Object", Value::Long(_)) => {
            box_primitive(vm, "java/lang/Long", "(J)Ljava/lang/Long;", val)
        }
        ("java.lang.Double" | "java.lang.Number" | "java.lang.Object", Value::Double(_)) => {
            box_primitive(vm, "java/lang/Double", "(D)Ljava/lang/Double;", val)
        }
        ("java.lang.Float" | "java.lang.Number" | "java.lang.Object", Value::Float(_)) => {
            box_primitive(vm, "java/lang/Float", "(F)Ljava/lang/Float;", val)
        }
        ("java.lang.Boolean", Value::Int(_)) => {
            box_primitive(vm, "java/lang/Boolean", "(Z)Ljava/lang/Boolean;", val)
        }
        ("java.lang.Character", Value::Int(_)) => {
            box_primitive(vm, "java/lang/Character", "(C)Ljava/lang/Character;", val)
        }
        ("java.lang.Short", Value::Int(_)) => {
            box_primitive(vm, "java/lang/Short", "(S)Ljava/lang/Short;", val)
        }
        ("java.lang.Byte", Value::Int(_)) => {
            box_primitive(vm, "java/lang/Byte", "(B)Ljava/lang/Byte;", val)
        }
        _ => Ok(val),
    }
}

fn box_primitive(
    vm: &mut VirtualMachine,
    wrapper: &str,
    desc: &str,
    val: Value,
) -> Result<Value, String> {
    vm.invoke_static(wrapper, "valueOf", desc, &[val])
        .map_err(|e| format!("Failed to box value into {wrapper}: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn run_single_invocation(
    vm: &mut VirtualMachine,
    chain: &[String],
    target_internal: &str,
    target_dot: &str,
    method_name: &str,
    descriptor: &str,
    is_static: bool,
    args: &[Value],
    display_name: Option<String>,
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
    log_lines: &mut Vec<(MessageType, String)>,
) -> TestCaseResult {
    vm.clear_captured_output();
    let started = Instant::now();
    let outcome = execute_with_nested_lifecycle(
        vm,
        chain,
        target_internal,
        method_name,
        descriptor,
        is_static,
        args,
        plan,
        metadata_map,
    );
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let stdout = vm.captured_stdout().to_string();
    let stderr = vm.captured_stderr().to_string();

    let (passed, skipped, failure_class, failure_message, stack_trace) = match outcome {
        Ok(()) => (true, false, None, None, None),
        Err((cls, msg, trace)) if is_assumption_skip_exception(&cls) => {
            (false, true, Some(cls), msg, trace)
        }
        Err((cls, msg, trace)) => (false, false, Some(cls), msg, trace),
    };

    let label = display_name.as_deref().unwrap_or(method_name);
    if passed {
        log_lines.push((
            MessageType::INFO,
            format!("✓ {target_dot}.{label} ({duration_ms}ms)"),
        ));
    } else if skipped {
        log_lines.push((
            MessageType::INFO,
            format!(
                "⊘ {target_dot}.{label} ({duration_ms}ms) — skipped{}",
                format_opt_msg(&failure_message)
            ),
        ));
    } else {
        let cls = failure_class.as_deref().unwrap_or("Error");
        let detail = format_opt_msg(&failure_message);
        log_lines.push((
            MessageType::ERROR,
            format!("✗ {target_dot}.{label} ({duration_ms}ms) — {cls}{detail}"),
        ));
    }
    if !stdout.is_empty() {
        log_lines.push((MessageType::LOG, format!("[stdout:{label}]\n{stdout}")));
    }
    if !stderr.is_empty() {
        log_lines.push((MessageType::LOG, format!("[stderr:{label}]\n{stderr}")));
    }

    TestCaseResult {
        class_name: target_dot.to_owned(),
        method_name: method_name.to_owned(),
        display_name,
        passed,
        skipped,
        duration_ms,
        failure_class,
        failure_message,
        stack_trace,
        stdout,
        stderr,
    }
}

fn is_assumption_skip_exception(class_name: &str) -> bool {
    matches!(
        class_name,
        "org.opentest4j.TestAbortedException"
            | "org.junit.AssumptionViolatedException"
            | "org.junit.internal.AssumptionViolatedException"
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_with_nested_lifecycle(
    vm: &mut VirtualMachine,
    chain: &[String],
    target_internal: &str,
    method: &str,
    descriptor: &str,
    is_static: bool,
    args: &[Value],
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Result<(), (String, Option<String>, Option<String>)> {
    let mut instances: Vec<(String, ObjectRef)> = Vec::with_capacity(chain.len());
    for (idx, cls) in chain.iter().enumerate() {
        let inst = if idx == 0 {
            vm.new_instance(cls).map_err(|e| describe_vm_error(vm, e))?
        } else {
            let is_static_inner = metadata_map.get(cls).is_some_and(|m| m.is_static_inner);
            if is_static_inner {
                vm.new_instance(cls).map_err(|e| describe_vm_error(vm, e))?
            } else {
                let (prev_cls, prev_ref) = &instances[idx - 1];
                let ctor_desc = format!("(L{prev_cls};)V");
                vm.new_instance_with_args(cls, &ctor_desc, &[Value::Reference(*prev_ref)])
                    .map_err(|e| describe_vm_error(vm, e))?
            }
        };
        instances.push((cls.clone(), inst));
    }

    // Run @BeforeEach outer-to-inner.
    for (idx, (cls, inst)) in instances.iter().enumerate() {
        for hook in before_each_hooks_for(cls, plan, metadata_map) {
            if let Err(err) = vm.invoke_instance(*inst, cls, &hook, "()V", &[]) {
                run_after_each_chain(vm, &instances[..=idx], plan, metadata_map);
                return Err(describe_vm_error(vm, err));
            }
        }
    }

    let test_res = if is_static {
        vm.invoke_static(target_internal, method, descriptor, args)
            .map(|_| ())
            .map_err(|e| describe_vm_error(vm, e))
    } else {
        let (_, target_inst) = instances.last().ok_or_else(|| {
            (
                "VMError".to_string(),
                Some("No test instance".to_string()),
                None,
            )
        })?;
        vm.invoke_instance(*target_inst, target_internal, method, descriptor, args)
            .map(|_| ())
            .map_err(|e| describe_vm_error(vm, e))
    };

    let after_err = run_after_each_chain(vm, &instances, plan, metadata_map);

    match (test_res, after_err) {
        (Err(e), _) | (Ok(()), Some(e)) => Err(e),
        (Ok(()), None) => Ok(()),
    }
}

fn run_after_each_chain(
    vm: &mut VirtualMachine,
    instances: &[(String, ObjectRef)],
    plan: &DiscoveredTestPlan,
    metadata_map: &HashMap<String, ClassJUnitMetadata>,
) -> Option<(String, Option<String>, Option<String>)> {
    let mut first_err = None;
    for (cls, inst) in instances.iter().rev() {
        for hook in after_each_hooks_for(cls, plan, metadata_map) {
            if let Err(err) = vm.invoke_instance(*inst, cls, &hook, "()V", &[]) {
                if first_err.is_none() {
                    first_err = Some(describe_vm_error(vm, err));
                }
            }
        }
    }
    first_err
}

fn describe_vm_error(
    vm: &VirtualMachine,
    error: VMError,
) -> (String, Option<String>, Option<String>) {
    match error {
        VMError::UncaughtException {
            exception_class,
            stack_trace,
            exception,
        } => {
            let msg = vm.exception_message(exception);
            let trace = (!stack_trace.is_empty()).then_some(stack_trace);
            (exception_class.replace('/', "."), msg, trace)
        }
        VMError::ThrownException(exception) => {
            let cls = exception
                .heap_id()
                .and_then(|id| vm.object_class_name(id))
                .unwrap_or_else(|| "java.lang.Throwable".to_string())
                .replace('/', ".");
            let msg = vm.exception_message(exception);
            (cls, msg, None)
        }
        other => ("VMError".to_string(), Some(other.to_string()), None),
    }
}

fn format_opt_msg(msg: &Option<String>) -> String {
    match msg {
        Some(m) if !m.is_empty() => format!(": {m}"),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Source-level test & lifecycle discovery (Java + Kotlin)
// ---------------------------------------------------------------------------

fn discover_test_plan(
    file_path: &Path,
    source_text: &str,
    requested_class_name: Option<&str>,
    requested_method_name: Option<&str>,
) -> Result<DiscoveredTestPlan, String> {
    let classes = if is_kotlin_file(file_path) {
        discover_kotlin_test_classes(source_text)
    } else {
        discover_java_test_classes(source_text)
    };

    if classes.is_empty() {
        return Err("No @Test methods found in this file.".to_string());
    }

    let selected = if let Some(req_class) = requested_class_name {
        classes
            .iter()
            .find(|c| {
                c.class_name == req_class
                    || c.class_name
                        .rsplit('.')
                        .next()
                        .is_some_and(|simple| simple == req_class)
            })
            .cloned()
            .ok_or_else(|| format!("No test class named '{req_class}' found in this file."))?
    } else if let Some(req_method) = requested_method_name {
        classes
            .iter()
            .find(|c| c.tests.iter().any(|m| m == req_method))
            .cloned()
            .ok_or_else(|| format!("No @Test method named '{req_method}' found in this file."))?
    } else {
        classes
            .iter()
            .find(|c| !c.tests.is_empty() || c.include_nested)
            .cloned()
            .ok_or_else(|| "No runnable @Test methods found in this file.".to_string())?
    };

    let mut plan = selected;
    if let Some(req_method) = requested_method_name {
        if !plan.tests.iter().any(|m| m == req_method) {
            return Err(format!(
                "No @Test method named '{req_method}' found in '{}'.",
                plan.class_name
            ));
        }
        plan.tests.retain(|m| m == req_method);
        plan.requested_method = Some(req_method.to_owned());
        plan.include_nested = false;
    } else {
        plan.include_nested = true;
    }

    let has_nested_tests = plan.include_nested
        && classes.iter().any(|other| {
            other
                .class_name
                .starts_with(&format!("{}$", plan.class_name))
                && !other.tests.is_empty()
        });
    if plan.tests.is_empty() && !has_nested_tests {
        return Err(format!(
            "No runnable @Test methods found in '{}'.",
            plan.class_name
        ));
    }

    Ok(plan)
}

fn simple_annotation_name(text: &str) -> String {
    let head = text.trim_start_matches('@');
    let head = head.split('(').next().unwrap_or(head).trim();
    let head = head.rsplit(':').next().unwrap_or(head);
    head.rsplit('.').next().unwrap_or(head).trim().to_owned()
}

fn is_test_method_annotation(ann: &str) -> bool {
    matches!(ann, "Test" | "ParameterizedTest")
}

fn discover_java_test_classes(source_text: &str) -> Vec<DiscoveredTestPlan> {
    let tokens: Vec<_> = hyperion_parser::lexer::Lexer::new(source_text).collect();
    let (green, _) = hyperion_parser::parser::Parser::parse(tokens);
    let root = JNode::new_root(green);

    let package = root
        .children()
        .find(|n| n.kind() == JKind::PACKAGE_DECL)
        .and_then(|decl| {
            decl.children()
                .find(|c| c.kind() == JKind::QUALIFIED_NAME)
                .map(|q| {
                    q.text()
                        .to_string()
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect::<String>()
                })
        });

    let mut out = Vec::new();
    for child in root.children() {
        collect_java_test_class(&child, package.as_deref(), None, &mut out);
    }
    out
}

fn collect_java_test_class(
    node: &JNode,
    package: Option<&str>,
    enclosing_binary: Option<&str>,
    out: &mut Vec<DiscoveredTestPlan>,
) {
    if !matches!(
        node.kind(),
        JKind::CLASS_DECL | JKind::RECORD_DECL | JKind::ENUM_DECL
    ) {
        return;
    }
    let Some(simple_name) = node
        .children_with_tokens()
        .filter_map(|e| e.into_token())
        .find(|t| t.kind() == JKind::IDENT)
        .map(|t| t.text().to_string())
    else {
        return;
    };
    let binary = match enclosing_binary {
        Some(outer) => format!("{outer}${simple_name}"),
        None => simple_name,
    };
    let qualified = match package {
        Some(pkg) if !pkg.is_empty() => format!("{pkg}.{binary}"),
        _ => binary.clone(),
    };

    let mut plan = DiscoveredTestPlan {
        class_name: qualified,
        ..DiscoveredTestPlan::default()
    };

    let start_len = out.len();
    for member in node.children() {
        match member.kind() {
            JKind::METHOD_DECL => {
                let Some(method_name) = member
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                    .find(|t| t.kind() == JKind::IDENT)
                    .map(|t| t.text().to_string())
                else {
                    continue;
                };
                let annotations = java_method_annotations(&member);
                if annotations
                    .iter()
                    .any(|a| a == "BeforeAll" || a == "BeforeClass")
                {
                    plan.before_all.push(method_name.clone());
                }
                if annotations
                    .iter()
                    .any(|a| a == "BeforeEach" || a == "Before")
                {
                    plan.before_each.push(method_name.clone());
                }
                if annotations.iter().any(|a| is_test_method_annotation(a)) {
                    plan.tests.push(method_name.clone());
                }
                if annotations.iter().any(|a| a == "AfterEach" || a == "After") {
                    plan.after_each.push(method_name.clone());
                }
                if annotations
                    .iter()
                    .any(|a| a == "AfterAll" || a == "AfterClass")
                {
                    plan.after_all.push(method_name);
                }
            }
            JKind::CLASS_DECL | JKind::RECORD_DECL | JKind::ENUM_DECL => {
                collect_java_test_class(&member, package, Some(&binary), out);
            }
            _ => {}
        }
    }

    let has_nested_children = out.len() > start_len;
    if !plan.tests.is_empty() || has_nested_children {
        plan.include_nested = has_nested_children;
        out.insert(start_len, plan);
    }
}

fn java_method_annotations(method_node: &JNode) -> Vec<String> {
    let mut names = Vec::new();
    let collect_from = |container: &JNode, names: &mut Vec<String>| {
        for desc in container.descendants() {
            if desc.kind() == JKind::ANNOTATION {
                names.push(simple_annotation_name(&desc.text().to_string()));
            }
        }
    };
    if let Some(prev) = method_node.prev_sibling() {
        if prev.kind() == JKind::MODIFIER_LIST {
            collect_from(&prev, &mut names);
        }
    }
    for child in method_node.children() {
        if child.kind() == JKind::MODIFIER_LIST || child.kind() == JKind::ANNOTATION {
            collect_from(&child, &mut names);
        }
    }
    names
}

fn kotlin_package(root: &hyperion_kotlin::syntax::SyntaxNode) -> Option<String> {
    if let Some(decl) = root.children().find(|n| n.kind() == KtKind::PACKAGE_DECL) {
        let name: String = decl
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .filter(|t| matches!(t.kind(), KtKind::IDENT | KtKind::DOT))
            .map(|t| t.text().to_owned())
            .collect();
        return (!name.is_empty()).then_some(name);
    }
    let mut package = String::new();
    let mut seen_kw = false;
    for el in root.children_with_tokens() {
        match el {
            rowan::NodeOrToken::Token(tok) => match tok.kind() {
                KtKind::PACKAGE_KW if !seen_kw => seen_kw = true,
                KtKind::IDENT | KtKind::DOT if seen_kw => package.push_str(tok.text()),
                KtKind::WHITESPACE | KtKind::LINE_COMMENT | KtKind::BLOCK_COMMENT => {}
                _ if seen_kw => break,
                _ => {}
            },
            rowan::NodeOrToken::Node(node) => {
                if seen_kw && node.kind() != KtKind::MODIFIERS {
                    break;
                }
            }
        }
    }
    (!package.is_empty()).then_some(package)
}

fn kotlin_decl_name(node: &hyperion_kotlin::syntax::SyntaxNode) -> Option<String> {
    node.children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|t| matches!(t.kind(), KtKind::IDENT | KtKind::BACKTICK_IDENT))
        .map(|t| {
            let text = t.text();
            if t.kind() == KtKind::BACKTICK_IDENT {
                text.strip_prefix('`')
                    .and_then(|s| s.strip_suffix('`'))
                    .unwrap_or(text)
                    .to_owned()
            } else {
                text.to_owned()
            }
        })
}

fn kotlin_decl_annotations(node: &hyperion_kotlin::syntax::SyntaxNode) -> Vec<String> {
    let mut annotations = Vec::new();
    let collect_from = |container: &hyperion_kotlin::syntax::SyntaxNode, out: &mut Vec<String>| {
        for ann in container.descendants() {
            if ann.kind() == KtKind::ANNOTATION {
                out.push(simple_annotation_name(&ann.text().to_string()));
            }
        }
    };
    if let Some(prev) = node.prev_sibling() {
        if prev.kind() == KtKind::MODIFIERS {
            collect_from(&prev, &mut annotations);
        }
    }
    for child in node.children() {
        if child.kind() == KtKind::MODIFIERS || child.kind() == KtKind::ANNOTATION {
            collect_from(&child, &mut annotations);
        }
    }
    annotations
}

fn discover_kotlin_test_classes(source_text: &str) -> Vec<DiscoveredTestPlan> {
    let tokens = hyperion_kotlin::Lexer::new(source_text).collect();
    let (green, _) = hyperion_kotlin::Parser::parse(tokens);
    let root = hyperion_kotlin::syntax::SyntaxNode::new_root(green);

    let package = kotlin_package(&root);
    let mut out = Vec::new();
    for child in root.children() {
        collect_kotlin_test_class(&child, package.as_deref(), None, &mut out);
    }
    out
}

fn collect_kotlin_test_class(
    node: &hyperion_kotlin::syntax::SyntaxNode,
    package: Option<&str>,
    enclosing_binary: Option<&str>,
    out: &mut Vec<DiscoveredTestPlan>,
) {
    if !matches!(node.kind(), KtKind::CLASS_DECL | KtKind::OBJECT_DECL) {
        return;
    }
    let Some(simple_name) = kotlin_decl_name(node) else {
        return;
    };
    let binary = match enclosing_binary {
        Some(outer) => format!("{outer}${simple_name}"),
        None => simple_name,
    };
    let qualified = match package {
        Some(pkg) if !pkg.is_empty() => format!("{pkg}.{binary}"),
        _ => binary.clone(),
    };
    let mut plan = DiscoveredTestPlan {
        class_name: qualified,
        ..DiscoveredTestPlan::default()
    };

    let start_len = out.len();
    if let Some(body) = node.children().find(|c| c.kind() == KtKind::CLASS_BODY) {
        for member in body.children() {
            match member.kind() {
                KtKind::FUNCTION_DECL => {
                    let Some(method_name) = kotlin_decl_name(&member) else {
                        continue;
                    };
                    let annotations = kotlin_decl_annotations(&member);
                    if annotations
                        .iter()
                        .any(|a| a == "BeforeAll" || a == "BeforeClass")
                    {
                        plan.before_all.push(method_name.clone());
                    }
                    if annotations
                        .iter()
                        .any(|a| a == "BeforeEach" || a == "Before" || a == "BeforeTest")
                    {
                        plan.before_each.push(method_name.clone());
                    }
                    if annotations.iter().any(|a| is_test_method_annotation(a)) {
                        plan.tests.push(method_name.clone());
                    }
                    if annotations
                        .iter()
                        .any(|a| a == "AfterEach" || a == "After" || a == "AfterTest")
                    {
                        plan.after_each.push(method_name.clone());
                    }
                    if annotations
                        .iter()
                        .any(|a| a == "AfterAll" || a == "AfterClass")
                    {
                        plan.after_all.push(method_name);
                    }
                }
                KtKind::CLASS_DECL | KtKind::OBJECT_DECL => {
                    collect_kotlin_test_class(&member, package, Some(&binary), out);
                }
                _ => {}
            }
        }
    }

    let has_nested_children = out.len() > start_len;
    if !plan.tests.is_empty() || has_nested_children {
        plan.include_nested = has_nested_children;
        out.insert(start_len, plan);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source of an annotation processor that makes `javac` crash: its task
    /// listener throws, which `javac` reports as "An exception has occurred
    /// in the compiler" (exit code 4).
    const CRASHING_PROCESSOR: &str = r#"
import javax.annotation.processing.*;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import java.util.Set;
import com.sun.source.util.*;

@SupportedAnnotationTypes("*")
public class Boom extends AbstractProcessor {
    @Override public SourceVersion getSupportedSourceVersion() { return SourceVersion.latest(); }
    @Override public synchronized void init(ProcessingEnvironment env) {
        super.init(env);
        JavacTask.instance(env).addTaskListener(new TaskListener() {
            @Override public void finished(TaskEvent event) {
                if (event.getKind() == TaskEvent.Kind.ANALYZE) {
                    throw new IllegalStateException("listener blew up");
                }
            }
        });
    }
    @Override public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment round) {
        return false;
    }
}
"#;

    /// Compiles [`CRASHING_PROCESSOR`] into `dir` and registers it as a
    /// service, so `javac` runs it for every compilation with `dir` on the
    /// class path.
    fn crashing_processor_classpath(dir: &Path) -> PathBuf {
        let source = dir.join("Boom.java");
        fs::write(&source, CRASHING_PROCESSOR).expect("write processor");
        let compiled = std::process::Command::new("javac")
            .arg("-proc:none")
            .arg("-d")
            .arg(dir)
            .arg(&source)
            .output()
            .expect("javac");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let services = dir.join("META-INF").join("services");
        fs::create_dir_all(&services).expect("mkdir services");
        fs::write(
            services.join("javax.annotation.processing.Processor"),
            "Boom\n",
        )
        .expect("register processor");
        dir.to_path_buf()
    }

    /// The `javac.<timestamp>.args` files in `dir`. A crashing `javac` writes
    /// one into its working directory.
    fn javac_crash_dumps(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("javac.") && name.ends_with(".args")
            })
            .collect()
    }

    /// The server's working directory is the user's project, so a crashing
    /// `javac` used to leave a `javac.<timestamp>.args` file there on every
    /// test run.
    #[test]
    fn a_crashing_javac_leaves_its_dump_in_the_output_directory_of_the_run() {
        if !std::process::Command::new("javac")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let processor = dir.path().join("processor");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&processor).expect("mkdir processor");
        fs::create_dir_all(&out_dir).expect("mkdir out");
        let source = dir.path().join("A.java");
        fs::write(&source, "class A {}\n").expect("write source");
        let server_dir = std::env::current_dir().expect("working directory");
        let dumps_before = javac_crash_dumps(&server_dir);

        let result = compile_java_sources(
            &out_dir,
            &[crashing_processor_classpath(&processor)],
            &[source],
        );

        let littered: Vec<PathBuf> = javac_crash_dumps(&server_dir)
            .into_iter()
            .filter(|dump| !dumps_before.contains(dump))
            .collect();
        for dump in &littered {
            let _ = fs::remove_file(dump);
        }
        let error = result.expect_err("the processor crashes javac");
        assert!(error.contains("listener blew up"), "{error}");
        assert!(
            !error.contains(".args"),
            "the output points at a dump that is removed with the run: {error}"
        );
        assert_eq!(littered, Vec::<PathBuf>::new());
        assert_eq!(javac_crash_dumps(&out_dir).len(), 1, "{error}");
    }

    #[test]
    fn discovers_kotlin_backtick_parameterized_and_nested_tests() {
        let src = r#"
package com.example

import org.junit.jupiter.api.Nested
import org.junit.jupiter.api.Test
import org.junit.jupiter.params.ParameterizedTest

class MathTest {
    @Test
    fun `adds two numbers`() {}

    @ParameterizedTest
    fun checksEven(n: Int) {}

    @Nested
    inner class EdgeCases {
        @Test
        fun `handles zero`() {}
    }
}
"#;
        let classes = discover_kotlin_test_classes(src);
        assert_eq!(classes.len(), 2);
        assert_eq!(classes[0].class_name, "com.example.MathTest");
        assert_eq!(classes[0].tests, vec!["adds two numbers", "checksEven"]);
        assert!(classes[0].include_nested);
        assert_eq!(classes[1].class_name, "com.example.MathTest$EdgeCases");
        assert_eq!(classes[1].tests, vec!["handles zero"]);
    }

    #[test]
    fn runs_parameterized_nested_display_name_disabled_assumptions_and_assert_all_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("SuiteV2Test.java");
        let source = r#"
import java.util.List;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Disabled;
import org.junit.jupiter.api.DisplayName;
import org.junit.jupiter.api.Nested;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;
import org.junit.jupiter.params.provider.EmptySource;
import org.junit.jupiter.params.provider.EnumSource;
import org.junit.jupiter.params.provider.NullAndEmptySource;
import org.junit.jupiter.params.provider.ValueSource;
import static org.junit.jupiter.api.Assertions.*;
import static org.junit.jupiter.api.Assumptions.*;

public class SuiteV2Test {
    enum Color { RED, GREEN, BLUE }

    StringBuilder log = new StringBuilder();

    @BeforeEach
    void outerBefore() {
        log.append("O<");
    }

    @AfterEach
    void outerAfter() {
        log.append(">O");
    }

    @ParameterizedTest(name = "case #{index}: {0}")
    @ValueSource(ints = {2, 4, 6})
    @DisplayName("Even numbers")
    void evenNumbers(int n) {
        assertEquals(0, n % 2);
    }

    @ParameterizedTest
    @CsvSource({"1, 2, 3", "10, 20, 30"})
    void csvAddition(int a, int b, int expected) {
        assertEquals(expected, a + b);
    }

    @ParameterizedTest
    @EnumSource(value = Color.class, names = {"BLUE"}, mode = EnumSource.Mode.EXCLUDE)
    void enumFiltered(Color c) {
        assertNotEquals(Color.BLUE, c);
    }

    @ParameterizedTest
    @NullAndEmptySource
    void nullAndEmptyString(String s) {
        assertTrue(s == null || s.isEmpty());
    }

    @ParameterizedTest
    @EmptySource
    void emptyList(List<String> list) {
        assertEquals(0, list.size());
    }

    @Test
    @Disabled("waiting on backend")
    void disabledTest() {
        fail("should never execute");
    }

    @Test
    void abortedByAssumption() {
        assumeTrue(false, "env not ready");
        fail("should be skipped");
    }

    @Test
    void advancedAssertions() {
        String value = assertDoesNotThrow(() -> "ok");
        assertEquals("ok", value);

        assertThrowsExactly(IllegalArgumentException.class, () -> {
            throw new IllegalArgumentException("boom");
        });

        final int[] ran = new int[]{0};
        assumingThat(false, () -> ran[0]++);
        assumingThat(true, () -> ran[0] += 5);
        assertEquals(5, ran[0]);

        assertAll("grouped",
            () -> assertEquals(2, 1 + 1),
            () -> assertTrue(true)
        );
    }

    @Test
    void assertAllCollectsMultipleFailures() {
        assertAll("multi",
            () -> assertEquals(1, 2),
            () -> assertEquals(3, 4)
        );
    }

    @Nested
    @DisplayName("Inner suite")
    class InnerSuite {
        @BeforeEach
        void innerBefore() {
            log.append("I<");
        }

        @Test
        void runsOuterAndInnerBeforeEach() {
            assertEquals("O<I<", log.toString());
        }
    }
}
"#;
        fs::write(&file, source).expect("write java file");
        let store = project_classpath::ProjectClasspathStore::new();
        let outcome = compile_and_run_tests_with_project_classpaths(
            &file,
            source,
            None,
            None,
            Some(dir.path()),
            &store,
        );

        // Counts:
        // evenNumbers: 3 passed
        // csvAddition: 2 passed
        // enumFiltered: 2 passed (RED, GREEN)
        // nullAndEmptyString: 2 passed
        // emptyList: 1 passed
        // disabledTest: 1 skipped
        // abortedByAssumption: 1 skipped
        // advancedAssertions: 1 passed
        // assertAllCollectsMultipleFailures: 1 failed (MultipleFailuresError with 2 failures)
        // InnerSuite.runsOuterAndInnerBeforeEach: 1 passed
        assert_eq!(outcome.total, 15, "results: {:#?}", outcome.results);
        assert_eq!(outcome.passed, 12, "results: {:#?}", outcome.results);
        assert_eq!(outcome.skipped, 2, "results: {:#?}", outcome.results);
        assert_eq!(outcome.failed, 1, "results: {:#?}", outcome.results);

        let multi = outcome
            .results
            .iter()
            .find(|r| r.method_name == "assertAllCollectsMultipleFailures")
            .expect("multi result");
        assert_eq!(
            multi.failure_class.as_deref(),
            Some("org.opentest4j.MultipleFailuresError")
        );
        assert!(
            multi
                .failure_message
                .as_deref()
                .unwrap_or("")
                .contains("2 failures"),
            "unexpected multi message: {:?}",
            multi.failure_message
        );

        let first_even = outcome
            .results
            .iter()
            .find(|r| r.method_name == "evenNumbers")
            .expect("evenNumbers result");
        assert_eq!(
            first_even.display_name.as_deref(),
            Some("Even numbers case #1: 2")
        );

        let disabled = outcome
            .results
            .iter()
            .find(|r| r.method_name == "disabledTest")
            .expect("disabledTest result");
        assert!(disabled.skipped);
        assert_eq!(
            disabled.failure_message.as_deref(),
            Some("waiting on backend")
        );

        let aborted = outcome
            .results
            .iter()
            .find(|r| r.method_name == "abortedByAssumption")
            .expect("aborted result");
        assert!(aborted.skipped);
    }

    #[test]
    fn runs_test_against_uncompiled_sibling_main_source_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_dir = dir.path().join("src/main/java/demo");
        let test_dir = dir.path().join("src/test/java/demo");
        fs::create_dir_all(&main_dir).expect("mkdir main");
        fs::create_dir_all(&test_dir).expect("mkdir test");

        fs::write(
            main_dir.join("Calc.java"),
            "package demo;\npublic class Calc {\n    public static int add(int a, int b) { return a + b; }\n}\n",
        )
        .expect("write Calc.java");

        let test_file = test_dir.join("CalcTest.java");
        let test_src = r#"package demo;
import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.assertEquals;

public class CalcTest {
    @Test
    void addsCorrectly() {
        assertEquals(42, Calc.add(20, 22));
    }
}
"#;
        fs::write(&test_file, test_src).expect("write CalcTest.java");

        let store = project_classpath::ProjectClasspathStore::new();
        let outcome = compile_and_run_tests_with_project_classpaths(
            &test_file,
            test_src,
            None,
            None,
            Some(dir.path()),
            &store,
        );
        assert_eq!(outcome.total, 1, "summary: {}", outcome.summary);
        assert_eq!(outcome.passed, 1, "results: {:#?}", outcome.results);
        assert_eq!(outcome.failed, 0);
    }
}
