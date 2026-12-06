// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Zero-JVM in-process JUnit 5, JUnit 4, and `kotlin.test` test runner.
//!
//! Compiles (or reuses fresh Gradle/Maven compiled classes for) a test class
//! and executes `@BeforeAll`, `@BeforeEach`, `@Test`, `@AfterEach`, and
//! `@AfterAll` directly inside [`VirtualMachine`]. Standalone Java tests can
//! run with zero external JUnit JARs via lightweight compile-time shims backed
//! by Hyperion's built-in native JUnit/OpenTest4J assertions.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use hyperion_bytecode::interpreter::{MemoryConfig, VMError, VirtualMachine};
use hyperion_kotlin::syntax::SyntaxKind as KtKind;
use hyperion_parser::syntax::{SyntaxKind as JKind, SyntaxNode as JNode};
use tower_lsp::lsp_types::MessageType;

use super::{
    dedupe_paths, find_module_project_with_cache_in, is_non_java_source,
    load_vm_classes_for_generation, plan_project_run_with_project_classpaths, receive_reader,
    resolve_sources, run_output_dir_for, source_differs_from_disk, spawn_bounded_reader,
    verified_project_output_dirs_in, write_source_override, GenerationBoundClassLoadError,
    InvocationCleanup, ProcessSupervisor, ProjectRunDecision, DEFAULT_TIMEOUT_MS,
};
use crate::project_classpath;

/// Outcome of executing a single `@Test` method.
#[derive(Debug, Clone)]
pub struct TestCaseResult {
    pub class_name: String,
    pub method_name: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub failure_class: Option<String>,
    pub failure_message: Option<String>,
    pub stack_trace: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Aggregated result of running one or more tests in a class.
#[derive(Debug, Clone)]
pub struct TestRunOutcome {
    pub class_name: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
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
            results: Vec::new(),
            log_lines: vec![(MessageType::ERROR, message.clone())],
            summary_type: MessageType::ERROR,
            summary: message,
        }
    }
}

#[derive(Debug, Default)]
struct DiscoveredTestPlan {
    class_name: String,
    before_all: Vec<String>,
    before_each: Vec<String>,
    tests: Vec<String>,
    after_each: Vec<String>,
    after_all: Vec<String>,
}

/// Compile (or reuse fresh project outputs for) and execute JUnit / `kotlin.test`
/// tests in-process inside Hyperion's bytecode VM.
///
/// When `method_name` is `Some`, only that test method is run (still wrapped in
/// `@BeforeAll` / `@BeforeEach` / `@AfterEach` / `@AfterAll`). When `None`, all
/// non-disabled `@Test` methods in the target class are run.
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
            if is_non_java_source(file_path, &source_root) {
                return TestRunOutcome::error(
                    &plan.class_name,
                    format!(
                        "Cannot run Kotlin/Scala tests with single-file javac: {reason}. \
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
        &source_files_for_validation,
        project_classpaths,
        generation.as_ref(),
    );
    let mut compile_dependency_classpath = verified_compile_outputs;
    let mut runtime_dependency_classpath = verified_runtime_outputs;
    if project.is_some() {
        if let Some(cached) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.project.clone())
        {
            compile_dependency_classpath.extend(cached.compile_dependency_jars);
            runtime_dependency_classpath.extend(cached.dependency_jars);
        } else {
            if let Some(jars) = generation
                .as_ref()
                .and_then(|snapshot| snapshot.dependency_jars.clone())
            {
                compile_dependency_classpath.extend(jars);
            }
            if let Some(jars) = generation
                .as_ref()
                .and_then(|snapshot| snapshot.runtime_dependency_jars.clone())
            {
                runtime_dependency_classpath.extend(jars);
            }
        }
    } else {
        if let Some(jars) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.dependency_jars.clone())
        {
            compile_dependency_classpath.extend(jars);
        }
        if let Some(jars) = generation
            .as_ref()
            .and_then(|snapshot| snapshot.runtime_dependency_jars.clone())
        {
            runtime_dependency_classpath.extend(jars);
        }
    }

    let mut compile_dependency_classpath = dedupe_paths(compile_dependency_classpath);

    // If JUnit JARs are not on the classpath, materialize lightweight
    // compile-time JUnit 5 / JUnit 4 shims in a temporary directory so
    // standalone tests compile cleanly and run against our built-in native
    // assertion implementations.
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

    let mut cmd = Command::new("javac");
    cmd.arg("-d").arg(&out_dir).arg("-encoding").arg("UTF-8");
    if !compile_dependency_classpath.is_empty() {
        let joined = match std::env::join_paths(&compile_dependency_classpath) {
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
    for s in &compile_sources {
        cmd.arg(s);
    }

    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TestRunOutcome::error(
                &plan.class_name,
                "Cannot run tests: `javac` was not found on PATH. Install a JDK and make sure `javac` is on PATH.",
            );
        }
        Err(error) => {
            return TestRunOutcome::error(
                &plan.class_name,
                format!("Cannot run tests: failed to spawn javac: {error}"),
            );
        }
    };
    let supervisor = ProcessSupervisor::for_child(&child);
    let Some(child_stdout) = child.stdout.take() else {
        supervisor.terminate(&mut child);
        return TestRunOutcome::error(
            &plan.class_name,
            "Cannot run tests: javac stdout pipe was not available",
        );
    };
    let Some(child_stderr) = child.stderr.take() else {
        supervisor.terminate(&mut child);
        return TestRunOutcome::error(
            &plan.class_name,
            "Cannot run tests: javac stderr pipe was not available",
        );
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
                return TestRunOutcome::error(
                    &plan.class_name,
                    format!(
                        "Cannot run tests: javac timed out after {}ms",
                        compile_deadline.as_millis()
                    ),
                );
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                supervisor.terminate(&mut child);
                let _ = receive_reader(&stdout_reader);
                let _ = receive_reader(&stderr_reader);
                return TestRunOutcome::error(
                    &plan.class_name,
                    format!("Cannot run tests: failed while waiting for javac: {error}"),
                );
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
                "javac output:\n{}",
                String::from_utf8_lossy(&compile_stderr)
            ),
        ));
    }
    if !compile_status.success() {
        let msg = format!(
            "Test compilation failed (javac exit code {:?})",
            compile_status.code()
        );
        return TestRunOutcome {
            class_name: plan.class_name.clone(),
            total: 0,
            passed: 0,
            failed: 0,
            results: Vec::new(),
            log_lines,
            summary_type: MessageType::ERROR,
            summary: msg,
        };
    }

    // Remove shim artifacts before loading user `.class` files so the VM
    // dispatches JUnit calls directly to Hyperion's built-in native stubs.
    if injected_shims {
        let _ = fs::remove_dir_all(out_dir.join("_junit_shim_src"));
        let _ = fs::remove_dir_all(out_dir.join("_junit_shim_classes"));
    }

    let mut runtime_classpath = vec![out_dir.clone()];
    runtime_classpath.extend(dedupe_paths(runtime_dependency_classpath));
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

fn compile_java_sources(
    out_dir: &Path,
    classpath: &[PathBuf],
    sources: &[PathBuf],
) -> Result<(), String> {
    let mut cmd = Command::new("javac");
    cmd.arg("-d").arg(out_dir).arg("-encoding").arg("UTF-8");
    if !classpath.is_empty() {
        if let Ok(joined) = std::env::join_paths(classpath) {
            cmd.arg("-classpath").arg(joined);
        }
    }
    for s in sources {
        cmd.arg(s);
    }
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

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

    let internal_class = plan.class_name.replace('.', "/");
    if !classes.iter().any(|(name, _)| name == &internal_class) {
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
    if !load_report.is_loaded(&internal_class) {
        let detail = load_report
            .failure_for(&internal_class)
            .map_or("no linked definition was produced", |f| f.error.as_str());
        return TestRunOutcome::error(
            &plan.class_name,
            format!(
                "Cannot run tests: failed to link '{}': {detail}",
                plan.class_name
            ),
        );
    }

    // Run @BeforeAll / @BeforeClass static hooks.
    for hook in &plan.before_all {
        if let Err(err) = vm.invoke_static(&internal_class, hook, "()V", &[]) {
            let (cls, msg, _) = describe_vm_error(&vm, err);
            return TestRunOutcome::error(
                &plan.class_name,
                format!("@BeforeAll '{hook}' failed: {cls}{}", format_opt_msg(&msg)),
            );
        }
    }

    let mut results = Vec::with_capacity(plan.tests.len());
    for method in &plan.tests {
        vm.clear_captured_output();
        let started = Instant::now();
        let outcome = run_single_test_method(&mut vm, &internal_class, plan, method);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let stdout = vm.captured_stdout().to_string();
        let stderr = vm.captured_stderr().to_string();

        let (passed, failure_class, failure_message, stack_trace) = match outcome {
            Ok(()) => (true, None, None, None),
            Err((cls, msg, trace)) => (false, Some(cls), msg, trace),
        };

        if passed {
            log_lines.push((
                MessageType::INFO,
                format!("✓ {}.{} ({duration_ms}ms)", plan.class_name, method),
            ));
        } else {
            let cls = failure_class.as_deref().unwrap_or("Error");
            let detail = format_opt_msg(&failure_message);
            log_lines.push((
                MessageType::ERROR,
                format!(
                    "✗ {}.{} ({duration_ms}ms) — {cls}{detail}",
                    plan.class_name, method
                ),
            ));
        }
        if !stdout.is_empty() {
            log_lines.push((MessageType::LOG, format!("[stdout:{method}]\n{stdout}")));
        }
        if !stderr.is_empty() {
            log_lines.push((MessageType::LOG, format!("[stderr:{method}]\n{stderr}")));
        }

        results.push(TestCaseResult {
            class_name: plan.class_name.clone(),
            method_name: method.clone(),
            passed,
            duration_ms,
            failure_class,
            failure_message,
            stack_trace,
            stdout,
            stderr,
        });
    }

    // Always attempt @AfterAll / @AfterClass static hooks.
    for hook in &plan.after_all {
        if let Err(err) = vm.invoke_static(&internal_class, hook, "()V", &[]) {
            let (cls, msg, _) = describe_vm_error(&vm, err);
            log_lines.push((
                MessageType::WARNING,
                format!("@AfterAll '{hook}' failed: {cls}{}", format_opt_msg(&msg)),
            ));
        }
    }

    let total = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    let failed = total - passed;
    let summary_type = if failed == 0 {
        MessageType::INFO
    } else {
        MessageType::ERROR
    };
    let summary = if total == 1 {
        let only = &results[0];
        if only.passed {
            format!(
                "PASS {}.{} ({}ms)",
                only.class_name, only.method_name, only.duration_ms
            )
        } else {
            format!(
                "FAIL {}.{} — {}{}",
                only.class_name,
                only.method_name,
                only.failure_class.as_deref().unwrap_or("AssertionError"),
                format_opt_msg(&only.failure_message)
            )
        }
    } else if failed == 0 {
        format!("Tests passed: {passed}/{total} in {}", plan.class_name)
    } else {
        format!(
            "Tests failed: {passed}/{total} passed, {failed} failed in {}",
            plan.class_name
        )
    };

    TestRunOutcome {
        class_name: plan.class_name.clone(),
        total,
        passed,
        failed,
        results,
        log_lines: std::mem::take(log_lines),
        summary_type,
        summary,
    }
}

fn run_single_test_method(
    vm: &mut VirtualMachine,
    internal_class: &str,
    plan: &DiscoveredTestPlan,
    method: &str,
) -> Result<(), (String, Option<String>, Option<String>)> {
    let instance = vm
        .new_instance(internal_class)
        .map_err(|e| describe_vm_error(vm, e))?;

    for hook in &plan.before_each {
        if let Err(err) = vm.invoke_instance(instance, internal_class, hook, "()V", &[]) {
            // Best-effort cleanup even when @BeforeEach fails.
            for after in &plan.after_each {
                let _ = vm.invoke_instance(instance, internal_class, after, "()V", &[]);
            }
            return Err(describe_vm_error(vm, err));
        }
    }

    let test_res = vm
        .invoke_instance(instance, internal_class, method, "()V", &[])
        .map(|_| ())
        .map_err(|e| describe_vm_error(vm, e));

    let mut after_err = None;
    for hook in &plan.after_each {
        if let Err(err) = vm.invoke_instance(instance, internal_class, hook, "()V", &[]) {
            if after_err.is_none() {
                after_err = Some(describe_vm_error(vm, err));
            }
        }
    }

    match (test_res, after_err) {
        (Err(e), _) | (Ok(()), Some(e)) => Err(e),
        (Ok(()), None) => Ok(()),
    }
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
    let is_kotlin = file_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("kt") || e.eq_ignore_ascii_case("kts"));

    let classes = if is_kotlin {
        discover_kotlin_test_classes(source_text)
    } else {
        discover_java_test_classes(source_text)
    };

    if classes.is_empty() {
        return Err("No @Test methods found in this file.".to_string());
    }

    let selected = if let Some(req_class) = requested_class_name {
        classes
            .into_iter()
            .find(|c| {
                c.class_name == req_class
                    || c.class_name
                        .rsplit('.')
                        .next()
                        .is_some_and(|simple| simple == req_class)
            })
            .ok_or_else(|| format!("No test class named '{req_class}' found in this file."))?
    } else if let Some(req_method) = requested_method_name {
        classes
            .into_iter()
            .find(|c| c.tests.iter().any(|m| m == req_method))
            .ok_or_else(|| format!("No @Test method named '{req_method}' found in this file."))?
    } else {
        classes
            .into_iter()
            .find(|c| !c.tests.is_empty())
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
    }

    if plan.tests.is_empty() {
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
                if annotations.iter().any(|a| a == "Disabled" || a == "Ignore") {
                    continue;
                }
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
                if annotations.iter().any(|a| a == "Test") {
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

    if !plan.tests.is_empty() {
        out.push(plan);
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

fn discover_kotlin_test_classes(source_text: &str) -> Vec<DiscoveredTestPlan> {
    let tokens = hyperion_kotlin::Lexer::new(source_text).collect();
    let (green, _) = hyperion_kotlin::Parser::parse(tokens);
    let root = hyperion_kotlin::syntax::SyntaxNode::new_root(green);

    let package = root
        .children()
        .find(|n| n.kind() == KtKind::PACKAGE_DECL)
        .and_then(|decl| {
            let name: String = decl
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .filter(|t| matches!(t.kind(), KtKind::IDENT | KtKind::DOT))
                .map(|t| t.text().to_owned())
                .collect();
            (!name.is_empty()).then_some(name)
        });

    let mut out = Vec::new();
    for node in root.descendants() {
        if node.kind() != KtKind::CLASS_DECL {
            continue;
        }
        let Some(simple_name) = node
            .children_with_tokens()
            .filter_map(|e| e.into_token())
            .find(|t| t.kind() == KtKind::IDENT)
            .map(|t| t.text().to_string())
        else {
            continue;
        };
        let qualified = match package.as_deref() {
            Some(pkg) if !pkg.is_empty() => format!("{pkg}.{simple_name}"),
            _ => simple_name,
        };
        let mut plan = DiscoveredTestPlan {
            class_name: qualified,
            ..DiscoveredTestPlan::default()
        };
        if let Some(body) = node.children().find(|c| c.kind() == KtKind::CLASS_BODY) {
            for member in body.children() {
                if member.kind() != KtKind::FUNCTION_DECL {
                    continue;
                }
                let Some(method_name) = member
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                    .find(|t| t.kind() == KtKind::IDENT)
                    .map(|t| t.text().to_string())
                else {
                    continue;
                };
                let mut annotations = Vec::new();
                for child in member.children() {
                    if child.kind() == KtKind::MODIFIERS {
                        for ann in child.descendants() {
                            if ann.kind() == KtKind::ANNOTATION {
                                annotations.push(simple_annotation_name(&ann.text().to_string()));
                            }
                        }
                    }
                }
                if annotations.iter().any(|a| a == "Disabled" || a == "Ignore") {
                    continue;
                }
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
                if annotations.iter().any(|a| a == "Test") {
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
        }
        if !plan.tests.is_empty() {
            out.push(plan);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Zero-dependency compile-time JUnit 5 & JUnit 4 shims
// ---------------------------------------------------------------------------

fn write_junit_compile_shims(root: &Path) -> std::io::Result<Vec<PathBuf>> {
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
            "org/junit/jupiter/api/function/Executable.java",
            "package org.junit.jupiter.api.function;\n\
             @FunctionalInterface\n\
             public interface Executable { void execute() throws Throwable; }\n",
        ),
        (
            "org/junit/jupiter/api/Assertions.java",
            r"package org.junit.jupiter.api;
import org.junit.jupiter.api.function.Executable;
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
    public static void assertDoesNotThrow(Executable executable) {}
    public static void assertDoesNotThrow(Executable executable, String message) {}
    public static <V> V fail() { return null; }
    public static <V> V fail(String message) { return null; }
    public static <V> V fail(Throwable cause) { return null; }
    public static <V> V fail(String message, Throwable cause) { return null; }
}
",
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
