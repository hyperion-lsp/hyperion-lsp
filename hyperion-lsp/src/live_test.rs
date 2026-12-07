// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Sub-100ms Jest-like continuous TDD engine: impacted-test discovery,
//! in-process bytecode VM execution, and live test-result caching for CodeLens
//! badges and editor inline decorations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use hyperion_workspace::WorkspaceIndex;
use serde::Serialize;
use serde_json::{json, Value};
use tower_lsp::lsp_types::{CodeLens, Url};

use crate::commands::RUN_TEST_COMMAND;
use crate::launch::scan::{scan_java, scan_kotlin, ScannedFile};
use crate::position_utils::offset_to_position;
use crate::project_classpath::ProjectClasspathStore;
use crate::run_executor::{compile_and_run_tests_with_project_classpaths, TestRunOutcome};

/// Default transitive dependency depth when discovering impacted test files.
pub const DEFAULT_IMPACT_MAX_DEPTH: usize = 3;
/// Default cap on how many impacted test files to execute in a single pass.
pub const DEFAULT_IMPACT_MAX_FILES: usize = 12;

/// Execution outcome of a single test case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveTestStatus {
    Passed,
    Failed,
    Skipped,
}

/// Cached and serialized result for one test method, enriched with source URI
/// and 0-based line number so editors can render inline decorations directly on
/// the test declaration.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTestCaseRecord {
    pub uri: Option<String>,
    pub line: Option<u32>,
    pub class_name: String,
    pub method_name: String,
    pub display_name: Option<String>,
    pub status: LiveTestStatus,
    pub passed: bool,
    pub skipped: bool,
    pub duration_ms: u64,
    pub failure_class: Option<String>,
    pub failure_message: Option<String>,
    pub stack_trace: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub updated_at_ms: u64,
}

/// Aggregated status for all tests in a test class.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassTestSummary {
    pub class_name: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    pub updated_at_ms: u64,
}

/// Thread-safe in-memory cache of the most recent test execution results,
/// powering live CodeLens status badges and editor test overlays.
#[derive(Debug, Default)]
pub struct LiveTestCache {
    methods: DashMap<(String, String), LiveTestCaseRecord>,
    classes: DashMap<String, ClassTestSummary>,
}

impl LiveTestCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a [`TestRunOutcome`] into the cache and return the enriched
    /// [`LiveTestCaseRecord`] list (with exact 0-based method line numbers when
    /// source text is available).
    pub fn record_outcome(
        &self,
        uri: Option<&str>,
        source_text: Option<&str>,
        file_path: Option<&Path>,
        outcome: &TestRunOutcome,
    ) -> Vec<LiveTestCaseRecord> {
        let now_ms = current_unix_ms();
        let method_lines = source_text
            .map(|text| index_test_method_lines(text, file_path))
            .unwrap_or_default();

        let mut records = Vec::with_capacity(outcome.results.len());
        let mut by_class: HashMap<String, (usize, usize, usize, u64)> = HashMap::new();

        for result in &outcome.results {
            let status = if result.passed {
                LiveTestStatus::Passed
            } else if result.skipped {
                LiveTestStatus::Skipped
            } else {
                LiveTestStatus::Failed
            };

            let line = lookup_method_line(&method_lines, &result.class_name, &result.method_name);
            let record = LiveTestCaseRecord {
                uri: uri.map(str::to_string),
                line,
                class_name: result.class_name.clone(),
                method_name: result.method_name.clone(),
                display_name: result.display_name.clone(),
                status,
                passed: result.passed,
                skipped: result.skipped,
                duration_ms: result.duration_ms,
                failure_class: result.failure_class.clone(),
                failure_message: result.failure_message.clone(),
                stack_trace: result.stack_trace.clone(),
                stdout: result.stdout.clone(),
                stderr: result.stderr.clone(),
                updated_at_ms: now_ms,
            };

            self.methods.insert(
                (record.class_name.clone(), record.method_name.clone()),
                record.clone(),
            );

            let entry = by_class.entry(record.class_name.clone()).or_default();
            match status {
                LiveTestStatus::Passed => entry.0 += 1,
                LiveTestStatus::Failed => entry.1 += 1,
                LiveTestStatus::Skipped => entry.2 += 1,
            }
            entry.3 = entry.3.saturating_add(record.duration_ms);

            records.push(record);
        }

        for (class_name, (passed, failed, skipped, duration_ms)) in by_class {
            // If only a single method was run, merge with any previously cached
            // methods from the same class so the class badge stays accurate.
            let mut merged_passed = 0usize;
            let mut merged_failed = 0usize;
            let mut merged_skipped = 0usize;
            let mut merged_duration = 0u64;
            let mut found_any = false;
            for item in &self.methods {
                if item.key().0 == class_name {
                    found_any = true;
                    match item.value().status {
                        LiveTestStatus::Passed => merged_passed += 1,
                        LiveTestStatus::Failed => merged_failed += 1,
                        LiveTestStatus::Skipped => merged_skipped += 1,
                    }
                    merged_duration = merged_duration.saturating_add(item.value().duration_ms);
                }
            }
            let (p, f, s, d) = if found_any {
                (
                    merged_passed,
                    merged_failed,
                    merged_skipped,
                    merged_duration,
                )
            } else {
                (passed, failed, skipped, duration_ms)
            };
            self.classes.insert(
                class_name.clone(),
                ClassTestSummary {
                    class_name,
                    total: p + f + s,
                    passed: p,
                    failed: f,
                    skipped: s,
                    duration_ms: d,
                    updated_at_ms: now_ms,
                },
            );
        }

        records
    }

    /// Format a compact live status badge for a single test method.
    #[must_use]
    pub fn method_badge(&self, class_name: &str, method_name: &str) -> Option<String> {
        let entry = self
            .methods
            .get(&(class_name.to_string(), method_name.to_string()))?;
        let badge = match entry.status {
            LiveTestStatus::Passed => format!("✓ {}ms", entry.duration_ms),
            LiveTestStatus::Failed => {
                if let Some(msg) = entry.failure_message.as_deref() {
                    let short = truncate_inline(msg, 40);
                    format!("✗ {short} ({}ms)", entry.duration_ms)
                } else {
                    format!("✗ Failed ({}ms)", entry.duration_ms)
                }
            }
            LiveTestStatus::Skipped => "⊘ Skipped".to_string(),
        };
        Some(badge)
    }

    /// Format a compact live status badge for a test class.
    #[must_use]
    pub fn class_badge(&self, class_name: &str) -> Option<String> {
        let entry = self.classes.get(class_name)?;
        if entry.total == 0 {
            return None;
        }
        if entry.failed > 0 {
            Some(format!(
                "✗ {}/{} failed ({}ms)",
                entry.failed, entry.total, entry.duration_ms
            ))
        } else if entry.skipped == entry.total {
            Some(format!("⊘ {}/{} skipped", entry.skipped, entry.total))
        } else {
            Some(format!(
                "✓ {}/{} ({}ms)",
                entry.passed, entry.total, entry.duration_ms
            ))
        }
    }

    /// Enrich `hyperion.runTest` CodeLenses in-place with live cached pass/fail
    /// badges so any LSP client automatically displays Jest-like live status.
    pub fn annotate_lenses(&self, lenses: &mut [CodeLens]) {
        for lens in lenses {
            let Some(command) = lens.command.as_mut() else {
                continue;
            };
            if command.command != RUN_TEST_COMMAND {
                continue;
            }
            let Some(arg) = command
                .arguments
                .as_ref()
                .and_then(|args| args.first())
                .and_then(Value::as_object)
            else {
                continue;
            };
            let Some(class_name) = arg.get("className").and_then(Value::as_str) else {
                continue;
            };
            if let Some(method_name) = arg.get("methodName").and_then(Value::as_str) {
                if let Some(badge) = self.method_badge(class_name, method_name) {
                    command.title = format!("{badge} · ▶ Run Test");
                }
            } else if let Some(badge) = self.class_badge(class_name) {
                command.title = format!("{badge} · ▶ Run Tests");
            }
        }
    }

    /// Return all cached test records associated with a URI.
    #[must_use]
    pub fn snapshot_for_uri(&self, uri: &str) -> Vec<LiveTestCaseRecord> {
        let mut records: Vec<_> = self
            .methods
            .iter()
            .filter(|entry| entry.value().uri.as_deref() == Some(uri))
            .map(|entry| entry.value().clone())
            .collect();
        records.sort_by(|a, b| {
            a.line
                .cmp(&b.line)
                .then_with(|| a.class_name.cmp(&b.class_name))
                .then_with(|| a.method_name.cmp(&b.method_name))
        });
        records
    }

    /// Clear all cached test outcomes.
    pub fn clear(&self) {
        self.methods.clear();
        self.classes.clear();
    }
}

/// One test file discovered as impacted by a source edit.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpactedTestTarget {
    pub path: PathBuf,
    pub uri: String,
    pub class_names: Vec<String>,
    pub hop_distance: usize,
    pub reason: String,
    /// Execution mode used for this target: `"vm"` (in-process Hyperion VM) or
    /// `"needs_jvm"` (requires a full external JVM / framework container).
    pub execution_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_jvm_reason: Option<String>,
}

/// Full report returned by `hyperion.runImpactedTests` /
/// `hyperion_run_impacted_tests`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpactedTestRunReport {
    pub changed_file: String,
    pub changed_uri: Option<String>,
    pub impacted_count: usize,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    /// Number of impacted test files that require an external JVM / test
    /// framework (Spring Boot, Mockito, Quarkus, Spock, Testcontainers, etc.)
    /// rather than the in-process Hyperion bytecode VM.
    pub needs_jvm: usize,
    pub elapsed_ms: u64,
    pub summary: String,
    pub targets: Vec<ImpactedTestTarget>,
    pub tests: Vec<LiveTestCaseRecord>,
}

impl ImpactedTestRunReport {
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "changedFile": self.changed_file,
                "impactedCount": self.impacted_count,
                "total": self.total,
                "passed": self.passed,
                "failed": self.failed,
                "skipped": self.skipped,
                "needsJvm": self.needs_jvm,
                "elapsedMs": self.elapsed_ms,
                "summary": self.summary,
                "tests": [],
            })
        })
    }
}

/// Detect whether a test file requires an external JVM test framework.
///
/// Matches Spring Boot test slices, Mockito extensions, Quarkus, Micronaut,
/// Testcontainers, custom JUnit 4 `@RunWith` runners, and Groovy/Spock so
/// `run_impacted_tests` can classify them as `needs_jvm` without eagerly
/// loading hundreds of dependency JARs into the in-process VM.
#[must_use]
pub fn requires_jvm_framework_reason(path: &Path, source_text: &str) -> Option<&'static str> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("groovy"))
    {
        return Some("Groovy/Spock test requires external JVM");
    }

    const SPRING_MARKERS: &[&str] = &[
        "@SpringBootTest",
        "@WebMvcTest",
        "@WebFluxTest",
        "@DataJpaTest",
        "@JdbcTest",
        "@JsonTest",
        "@RestClientTest",
        "@GraphQlTest",
        "@AutoConfigureMockMvc",
        "@MockBean",
        "@SpyBean",
        "@MockitoBean",
        "@MockitoSpyBean",
        "@Autowired",
        "SpringExtension.class",
        "SpringExtension::class",
        "SpringRunner.class",
        "SpringJUnit4ClassRunner.class",
        "org.springframework.test.",
        "WebTestClient",
        "MockMvc",
        "WebClient.builder()",
    ];
    if SPRING_MARKERS.iter().any(|m| source_text.contains(m)) {
        return Some("Spring test context requires external JVM");
    }

    const MOCKITO_MARKERS: &[&str] = &[
        "MockitoExtension.class",
        "MockitoExtension::class",
        "MockitoJUnitRunner.class",
        "@InjectMocks",
        "org.mockito.",
    ];
    if MOCKITO_MARKERS.iter().any(|m| source_text.contains(m)) {
        return Some("Mockito extension/runner requires external JVM");
    }

    const CONTAINER_OR_DI_MARKERS: &[(&str, &str)] = &[
        (
            "@QuarkusTest",
            "Quarkus test container requires external JVM",
        ),
        (
            "@MicronautTest",
            "Micronaut test container requires external JVM",
        ),
        (
            "@Testcontainers",
            "Testcontainers test requires external JVM",
        ),
        ("@Container", "Testcontainers test requires external JVM"),
        (
            "MockWebServer",
            "MockWebServer integration test requires external JVM",
        ),
        (
            "WireMock",
            "WireMock integration test requires external JVM",
        ),
        (
            "io.dropwizard.testing.",
            "Dropwizard test harness requires external JVM",
        ),
        (
            "@RunWith(",
            "JUnit 4 custom @RunWith runner requires external JVM",
        ),
    ];
    for (marker, reason) in CONTAINER_OR_DI_MARKERS {
        if source_text.contains(marker) {
            return Some(reason);
        }
    }

    None
}

/// Discover test files impacted by editing `changed_path` (with content
/// `changed_text`) using:
/// 1. Direct scan of `changed_path` itself (hop 0 if it defines `@Test`s).
/// 2. Transitive reverse-usage BFS over [`WorkspaceIndex`] up to `max_depth`.
/// 3. Conventional mirror-test fallback (`Foo.java` -> `FooTest.java` /
///    `FooTests.java` / `FooSpec.kt`) when the index hasn't yet seen a usage edge.
#[must_use]
pub fn discover_impacted_tests(
    index: &WorkspaceIndex,
    changed_path: &Path,
    changed_text: &str,
    workspace_root: Option<&Path>,
    max_depth: usize,
    max_files: usize,
) -> Vec<ImpactedTestTarget> {
    let mut targets = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    let canonical_changed = normalize_path(changed_path);
    seen_paths.insert(canonical_changed.clone());

    // 1. Direct test file check (hop 0)
    let self_classes = scan_test_classes(changed_path, changed_text);
    if !self_classes.is_empty() {
        let jvm_reason = requires_jvm_framework_reason(changed_path, changed_text);
        targets.push(ImpactedTestTarget {
            path: changed_path.to_path_buf(),
            uri: path_to_uri_string(changed_path),
            class_names: self_classes,
            hop_distance: 0,
            reason: "edited test file".to_string(),
            execution_mode: if jvm_reason.is_some() {
                "needs_jvm".to_string()
            } else {
                "vm".to_string()
            },
            needs_jvm_reason: jvm_reason.map(str::to_string),
        });
    }

    if targets.len() >= max_files {
        return targets;
    }

    // 2. Reverse-usage BFS through WorkspaceIndex
    let mut visited_files: HashSet<hyperion_semantics::db::FileId> = HashSet::new();
    let mut queue: VecDeque<(Vec<String>, usize)> = VecDeque::new();

    let mut seed_symbols = Vec::new();
    if let Some(file_id) = index.get_file_id(changed_path) {
        visited_files.insert(file_id);
        seed_symbols.extend(index.get_file_symbols(file_id));
    }
    // Also extract declared class FQNs straight from the buffer text so unsaved
    // edits or freshly added types still seed reverse lookup.
    for class_fqn in scan_declared_class_fqns(changed_path, changed_text) {
        if !seed_symbols.contains(&class_fqn) {
            seed_symbols.push(class_fqn);
        }
    }

    if !seed_symbols.is_empty() && max_depth > 0 {
        queue.push_back((seed_symbols, 1));
    }

    while let Some((symbols, depth)) = queue.pop_front() {
        if depth > max_depth || targets.len() >= max_files {
            break;
        }
        for symbol_fqn in symbols {
            if targets.len() >= max_files {
                break;
            }
            for usage in index.find_usages(&symbol_fqn) {
                if !visited_files.insert(usage.file_id) {
                    continue;
                }
                let Some(ref_path) = index.get_file_path(usage.file_id) else {
                    continue;
                };
                let norm = normalize_path(&ref_path);
                if !seen_paths.insert(norm) {
                    continue;
                }
                let ref_text = index
                    .get_file_contents(usage.file_id)
                    .map(|arc| (*arc).clone())
                    .or_else(|| hyperion_workspace::read_source_file(&ref_path).ok());
                let Some(ref_text) = ref_text else {
                    continue;
                };

                let test_classes = scan_test_classes(&ref_path, &ref_text);
                if !test_classes.is_empty() {
                    let short_sym = symbol_fqn.rsplit('.').next().unwrap_or(&symbol_fqn);
                    let jvm_reason = requires_jvm_framework_reason(&ref_path, &ref_text);
                    targets.push(ImpactedTestTarget {
                        path: ref_path,
                        uri: path_to_uri_string(
                            &index.get_file_path(usage.file_id).unwrap_or_default(),
                        ),
                        class_names: test_classes,
                        hop_distance: depth,
                        reason: format!("uses {short_sym}"),
                        execution_mode: if jvm_reason.is_some() {
                            "needs_jvm".to_string()
                        } else {
                            "vm".to_string()
                        },
                        needs_jvm_reason: jvm_reason.map(str::to_string),
                    });
                    if targets.len() >= max_files {
                        break;
                    }
                } else if depth < max_depth {
                    let next_syms = index.get_file_symbols(usage.file_id);
                    if !next_syms.is_empty() {
                        queue.push_back((next_syms, depth + 1));
                    }
                }
            }
        }
    }

    // 3. Conventional mirror-test fallback (`Foo.java` -> `FooTest.java`, etc.)
    if targets.len() < max_files {
        for candidate in conventional_test_candidates(changed_path, workspace_root) {
            if targets.len() >= max_files {
                break;
            }
            if !candidate.is_file() {
                continue;
            }
            let norm = normalize_path(&candidate);
            if !seen_paths.insert(norm) {
                continue;
            }
            let Ok(text) = hyperion_workspace::read_source_file(&candidate) else {
                continue;
            };
            let test_classes = scan_test_classes(&candidate, &text);
            if !test_classes.is_empty() {
                let jvm_reason = requires_jvm_framework_reason(&candidate, &text);
                targets.push(ImpactedTestTarget {
                    uri: path_to_uri_string(&candidate),
                    path: candidate,
                    class_names: test_classes,
                    hop_distance: 1,
                    reason: "mirror test convention".to_string(),
                    execution_mode: if jvm_reason.is_some() {
                        "needs_jvm".to_string()
                    } else {
                        "vm".to_string()
                    },
                    needs_jvm_reason: jvm_reason.map(str::to_string),
                });
            }
        }
    }

    targets.sort_by(|a, b| {
        a.hop_distance
            .cmp(&b.hop_distance)
            .then_with(|| a.path.cmp(&b.path))
    });
    targets
}

/// Discover and execute all tests impacted by `changed_path`, updating `cache`
/// and returning a structured [`ImpactedTestRunReport`].
///
/// `open_buffers` maps normalized paths (or URI strings) to unsaved editor text
/// so tests run against live in-memory edits without requiring a disk flush.
#[allow(clippy::too_many_arguments)]
pub fn run_impacted_tests(
    index: &WorkspaceIndex,
    cache: &LiveTestCache,
    changed_path: &Path,
    changed_text: &str,
    workspace_root: Option<&Path>,
    project_classpaths: &ProjectClasspathStore,
    open_buffers: &HashMap<PathBuf, String>,
    max_depth: usize,
    max_files: usize,
) -> ImpactedTestRunReport {
    let started = Instant::now();
    let changed_uri = Url::from_file_path(changed_path)
        .ok()
        .map(|u| u.to_string());
    let mut targets = discover_impacted_tests(
        index,
        changed_path,
        changed_text,
        workspace_root,
        max_depth,
        max_files,
    );

    if targets.is_empty() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        return ImpactedTestRunReport {
            changed_file: changed_path.display().to_string(),
            changed_uri,
            impacted_count: 0,
            total: 0,
            passed: 0,
            failed: 0,
            skipped: 0,
            needs_jvm: 0,
            elapsed_ms,
            summary: format!(
                "No impacted tests found for {} ({elapsed_ms}ms)",
                changed_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
            ),
            targets,
            tests: Vec::new(),
        };
    }

    let mut total = 0usize;
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut needs_jvm = 0usize;
    let mut all_records = Vec::new();

    for target in &mut targets {
        let norm = normalize_path(&target.path);
        let source_text = if norm == normalize_path(changed_path) {
            changed_text.to_string()
        } else if let Some(buf) = open_buffers.get(&norm) {
            buf.clone()
        } else {
            match hyperion_workspace::read_source_file(&target.path) {
                Ok(text) => text,
                Err(_) => continue,
            }
        };

        if let Some(reason) = requires_jvm_framework_reason(&target.path, &source_text) {
            target.execution_mode = "needs_jvm".to_string();
            target.needs_jvm_reason = Some(reason.to_string());
            needs_jvm += 1;
            continue;
        }

        let class_names: Vec<Option<&str>> = if target.class_names.is_empty() {
            vec![None]
        } else {
            target
                .class_names
                .iter()
                .map(|s| Some(s.as_str()))
                .collect()
        };

        for class_name in class_names {
            let outcome = compile_and_run_tests_with_project_classpaths(
                &target.path,
                &source_text,
                class_name,
                None,
                workspace_root,
                project_classpaths,
            );
            total += outcome.total;
            passed += outcome.passed;
            failed += outcome.failed;
            skipped += outcome.skipped;

            let records = cache.record_outcome(
                Some(&target.uri),
                Some(&source_text),
                Some(&target.path),
                &outcome,
            );
            all_records.extend(records);
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let summary = if total == 0 && needs_jvm > 0 {
        format!(
            "{needs_jvm} impacted test file(s) require external JVM (Spring/Mockito/framework) ({elapsed_ms}ms)"
        )
    } else if total == 0 {
        format!(
            "0 tests executed across {} impacted file(s) ({elapsed_ms}ms)",
            targets.len()
        )
    } else if failed > 0 {
        if needs_jvm > 0 {
            format!(
                "✗ {failed}/{total} failed, {passed} passed ({needs_jvm} file(s) need JVM) across {} impacted file(s) ({elapsed_ms}ms)",
                targets.len()
            )
        } else {
            format!(
                "✗ {failed}/{total} failed, {passed} passed across {} impacted file(s) ({elapsed_ms}ms)",
                targets.len()
            )
        }
    } else if needs_jvm > 0 {
        format!(
            "✓ {passed}/{total} passed ({needs_jvm} file(s) need JVM) across {} impacted file(s) ({elapsed_ms}ms)",
            targets.len()
        )
    } else {
        format!(
            "✓ {passed}/{total} passed across {} impacted file(s) ({elapsed_ms}ms)",
            targets.len()
        )
    };

    ImpactedTestRunReport {
        changed_file: changed_path.display().to_string(),
        changed_uri,
        impacted_count: targets.len(),
        total,
        passed,
        failed,
        skipped,
        needs_jvm,
        elapsed_ms,
        summary,
        targets,
        tests: all_records,
    }
}

fn scan_source(path: &Path, text: &str) -> Option<ScannedFile> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    if ext.eq_ignore_ascii_case("java") {
        Some(scan_java(text))
    } else if ext.eq_ignore_ascii_case("kt") || ext.eq_ignore_ascii_case("kts") {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Main");
        Some(scan_kotlin(text, stem))
    } else {
        None
    }
}

fn scan_test_classes(path: &Path, text: &str) -> Vec<String> {
    let Some(scanned) = scan_source(path, text) else {
        return Vec::new();
    };
    let mut classes = Vec::new();
    for class in &scanned.classes {
        if class.is_facade || class.binary_name.contains('$') {
            continue;
        }
        let has_direct_tests = class.methods.iter().any(|m| m.is_test);
        let nested_prefix = format!("{}$", class.binary_name);
        let has_nested_tests = scanned.classes.iter().any(|other| {
            other.binary_name.starts_with(&nested_prefix) && other.methods.iter().any(|m| m.is_test)
        });
        if has_direct_tests || has_nested_tests {
            classes.push(scanned.qualify(&class.binary_name));
        }
    }
    classes
}

fn scan_declared_class_fqns(path: &Path, text: &str) -> Vec<String> {
    let Some(scanned) = scan_source(path, text) else {
        return Vec::new();
    };
    scanned
        .classes
        .iter()
        .filter(|c| !c.is_facade)
        .map(|c| scanned.qualify(&c.binary_name))
        .collect()
}

/// Build a lookup map `(class_name, method_name) -> 0-based line` (plus a
/// fallback `simple_class` key) for a test source file.
pub(crate) fn index_test_method_lines(
    source_text: &str,
    file_path: Option<&Path>,
) -> HashMap<(String, String), u32> {
    let scanned = match file_path {
        Some(path) => scan_source(path, source_text),
        None => Some(scan_java(source_text)),
    };
    let Some(scanned) = scanned else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for class in &scanned.classes {
        let fqn = scanned.qualify(&class.binary_name);
        let simple = class
            .binary_name
            .rsplit('$')
            .next()
            .unwrap_or(&class.binary_name)
            .to_string();
        for method in &class.methods {
            let line = offset_to_position(source_text, method.start).line;
            map.insert((fqn.clone(), method.name.clone()), line);
            map.entry((simple.clone(), method.name.clone()))
                .or_insert(line);
        }
    }
    map
}

fn lookup_method_line(
    map: &HashMap<(String, String), u32>,
    class_name: &str,
    method_name: &str,
) -> Option<u32> {
    // Strip parameterized suffix like `addsNumbers[1]` when matching source lines.
    let base_method = method_name
        .split(['[', '('])
        .next()
        .unwrap_or(method_name)
        .trim();
    if let Some(&line) = map.get(&(class_name.to_string(), base_method.to_string())) {
        return Some(line);
    }
    let simple_class = class_name.rsplit(['.', '$']).next().unwrap_or(class_name);
    map.get(&(simple_class.to_string(), base_method.to_string()))
        .copied()
}

fn conventional_test_candidates(
    changed_path: &Path,
    workspace_root: Option<&Path>,
) -> Vec<PathBuf> {
    let Some(stem) = changed_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    if stem.ends_with("Test") || stem.ends_with("Tests") || stem.ends_with("Spec") {
        return Vec::new();
    }

    let suffixes = ["Test.java", "Tests.java", "IT.java", "Test.kt", "Spec.kt"];
    let mut candidates = Vec::new();

    if let Some(parent) = changed_path.parent() {
        for suffix in suffixes {
            candidates.push(parent.join(format!("{stem}{suffix}")));
        }

        // Map `.../src/main/<lang>/...` -> `.../src/test/<lang>/...`
        let path_str = parent.to_string_lossy();
        for (main_seg, test_seg) in [
            ("/src/main/java", "/src/test/java"),
            ("/src/main/kotlin", "/src/test/kotlin"),
            ("\\src\\main\\java", "\\src\\test\\java"),
            ("\\src\\main\\kotlin", "\\src\\test\\kotlin"),
        ] {
            if let Some(replaced) = replace_first(&path_str, main_seg, test_seg) {
                let test_dir = PathBuf::from(replaced);
                for suffix in suffixes {
                    candidates.push(test_dir.join(format!("{stem}{suffix}")));
                }
            }
        }
    }

    if let Some(root) = workspace_root {
        let test_java = root.join("src/test/java");
        let test_kt = root.join("src/test/kotlin");
        for dir in [test_java, test_kt] {
            if dir.is_dir() {
                for suffix in suffixes {
                    candidates.push(dir.join(format!("{stem}{suffix}")));
                }
            }
        }
    }

    candidates
}

fn replace_first(haystack: &str, needle: &str, replacement: &str) -> Option<String> {
    let idx = haystack.find(needle)?;
    let mut out = String::with_capacity(haystack.len() - needle.len() + replacement.len());
    out.push_str(&haystack[..idx]);
    out.push_str(replacement);
    out.push_str(&haystack[idx + needle.len()..]);
    Some(out)
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn path_to_uri_string(path: &Path) -> String {
    Url::from_file_path(path)
        .map_or_else(|()| format!("file://{}", path.display()), |u| u.to_string())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let first_line = text.lines().next().unwrap_or(text).trim();
    if first_line.chars().count() <= max_chars {
        first_line.to_string()
    } else {
        let prefix: String = first_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_executor::TestCaseResult;
    use tempfile::TempDir;
    use tower_lsp::lsp_types::{Command, MessageType, Position, Range};

    #[test]
    fn live_test_cache_records_lines_and_annotates_lenses() {
        let src = r#"package demo;
import org.junit.jupiter.api.Test;
class CalcTest {
    @Test
    void adds() {}

    @Test
    void fails() {}
}
"#;
        let cache = LiveTestCache::new();
        let outcome = TestRunOutcome {
            class_name: "demo.CalcTest".to_string(),
            total: 2,
            passed: 1,
            failed: 1,
            skipped: 0,
            results: vec![
                TestCaseResult {
                    class_name: "demo.CalcTest".to_string(),
                    method_name: "adds".to_string(),
                    display_name: None,
                    passed: true,
                    skipped: false,
                    duration_ms: 4,
                    failure_class: None,
                    failure_message: None,
                    stack_trace: None,
                    stdout: String::new(),
                    stderr: String::new(),
                },
                TestCaseResult {
                    class_name: "demo.CalcTest".to_string(),
                    method_name: "fails".to_string(),
                    display_name: None,
                    passed: false,
                    skipped: false,
                    duration_ms: 7,
                    failure_class: Some("AssertionFailedError".to_string()),
                    failure_message: Some("expected 4 but was 5".to_string()),
                    stack_trace: None,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            ],
            log_lines: Vec::new(),
            summary_type: MessageType::ERROR,
            summary: "1 failed".to_string(),
        };

        let records = cache.record_outcome(
            Some("file:///demo/CalcTest.java"),
            Some(src),
            Some(Path::new("/demo/CalcTest.java")),
            &outcome,
        );
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].line, Some(3));
        assert_eq!(records[1].line, Some(6));
        assert_eq!(
            cache.method_badge("demo.CalcTest", "adds").as_deref(),
            Some("✓ 4ms")
        );
        assert_eq!(
            cache.method_badge("demo.CalcTest", "fails").as_deref(),
            Some("✗ expected 4 but was 5 (7ms)")
        );
        assert_eq!(
            cache.class_badge("demo.CalcTest").as_deref(),
            Some("✗ 1/2 failed (11ms)")
        );

        let mut lenses = vec![
            CodeLens {
                range: Range::new(Position::new(2, 0), Position::new(2, 8)),
                command: Some(Command {
                    title: "▶ Run Tests".to_string(),
                    command: RUN_TEST_COMMAND.to_string(),
                    arguments: Some(vec![json!({ "className": "demo.CalcTest" })]),
                }),
                data: None,
            },
            CodeLens {
                range: Range::new(Position::new(4, 0), Position::new(4, 4)),
                command: Some(Command {
                    title: "▶ Run Test".to_string(),
                    command: RUN_TEST_COMMAND.to_string(),
                    arguments: Some(vec![json!({
                        "className": "demo.CalcTest",
                        "methodName": "adds",
                    })]),
                }),
                data: None,
            },
        ];
        cache.annotate_lenses(&mut lenses);
        assert!(lenses[0]
            .command
            .as_ref()
            .unwrap()
            .title
            .starts_with("✗ 1/2 failed"));
        assert!(lenses[1]
            .command
            .as_ref()
            .unwrap()
            .title
            .starts_with("✓ 4ms"));
    }

    #[test]
    fn discovers_impacted_tests_via_workspace_index_and_runs_in_process() {
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src/main/java/demo");
        let test_dir = dir.path().join("src/test/java/demo");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&test_dir).unwrap();

        let math_path = src_dir.join("MathUtil.java");
        let math_src = r#"package demo;
public class MathUtil {
    public static int add(int a, int b) {
        return a + b;
    }
}
"#;
        std::fs::write(&math_path, math_src).unwrap();

        let test_path = test_dir.join("MathUtilTest.java");
        let test_src = r#"package demo;
import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.assertEquals;
public class MathUtilTest {
    @Test
    void addsTwoNumbers() {
        assertEquals(7, MathUtil.add(3, 4));
    }
}
"#;
        std::fs::write(&test_path, test_src).unwrap();

        let index = WorkspaceIndex::new(dir.path().to_path_buf());
        index.index_file_with_source(&math_path, math_src).unwrap();
        index.index_file_with_source(&test_path, test_src).unwrap();

        let targets = discover_impacted_tests(
            &index,
            &math_path,
            math_src,
            Some(dir.path()),
            DEFAULT_IMPACT_MAX_DEPTH,
            DEFAULT_IMPACT_MAX_FILES,
        );
        assert!(
            targets
                .iter()
                .any(|t| t.class_names.iter().any(|c| c == "demo.MathUtilTest")),
            "expected demo.MathUtilTest to be discovered, got {targets:?}"
        );
    }

    #[test]
    fn skips_spring_and_mockito_framework_tests_as_needs_jvm_without_vm_run() {
        let dir = TempDir::new().unwrap();
        let test_dir = dir.path().join("src/test/java/demo");
        std::fs::create_dir_all(&test_dir).unwrap();

        let spring_test = test_dir.join("OwnerResourceTest.java");
        let spring_src = r#"package demo;
import org.junit.jupiter.api.Test;
import org.springframework.boot.test.autoconfigure.web.servlet.WebMvcTest;
@WebMvcTest
public class OwnerResourceTest {
    @Test
    void shouldGetOwner() {}
}
"#;
        std::fs::write(&spring_test, spring_src).unwrap();

        assert!(requires_jvm_framework_reason(&spring_test, spring_src).is_some());
        assert!(requires_jvm_framework_reason(
            Path::new("PureUnitTest.java"),
            "@Test void works() { assertEquals(2, 1 + 1); }"
        )
        .is_none());
        assert!(requires_jvm_framework_reason(
            Path::new("PojoBuilderSpec.groovy"),
            "class PojoBuilderSpec extends Specification {}"
        )
        .is_some());
        assert!(requires_jvm_framework_reason(
            Path::new("FallbackControllerTest.java"),
            "import org.springframework.test.web.reactive.server.WebTestClient; class FallbackControllerTest { WebTestClient client; }"
        )
        .is_some());
        assert!(requires_jvm_framework_reason(
            Path::new("VisitsServiceClientIntegrationTest.java"),
            "import mockwebserver3.MockWebServer; class VisitsServiceClientIntegrationTest { MockWebServer server; }"
        )
        .is_some());

        let index = WorkspaceIndex::new(dir.path().to_path_buf());
        index
            .index_file_with_source(&spring_test, spring_src)
            .unwrap();
        let cache = LiveTestCache::new();
        let classpaths = ProjectClasspathStore::default();
        let report = run_impacted_tests(
            &index,
            &cache,
            &spring_test,
            spring_src,
            Some(dir.path()),
            &classpaths,
            &HashMap::new(),
            DEFAULT_IMPACT_MAX_DEPTH,
            DEFAULT_IMPACT_MAX_FILES,
        );
        assert_eq!(report.total, 0);
        assert_eq!(report.needs_jvm, 1);
        assert_eq!(report.targets.len(), 1);
        assert_eq!(report.targets[0].execution_mode, "needs_jvm");
        assert!(report.targets[0].needs_jvm_reason.is_some());
        assert!(
            report.summary.contains("require external JVM"),
            "unexpected summary: {}",
            report.summary
        );
    }
}
