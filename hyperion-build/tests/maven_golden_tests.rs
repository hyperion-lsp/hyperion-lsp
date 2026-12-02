// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Golden tests: Hyperion's offline Maven model against real Maven.
//!
//! Each folder in `tests/maven_golden/cases` is a small Maven build. Its
//! `expected.txt` holds the classpaths that real Maven resolved for each
//! module. A test here builds the same classpaths with Hyperion, from the same
//! fake local repository in `tests/maven_golden/repo`, and expects the same
//! entries.
//!
//! Hyperion keeps two classpaths per module, so the recording keeps two:
//! `main` holds every dependency that is not test-scoped (Maven's compile and
//! runtime classpaths together), and `test` holds all of them.
//!
//! After adding or changing a case, record the files again. This needs `mvn`
//! on the PATH (or `MVN=/path/to/mvn`) and, the first time, network access to
//! download the maven-dependency-plugin:
//!
//! ```text
//! cargo test -p hyperion-build --test maven_golden_tests -- --ignored record_golden_files
//! ```

use hyperion_build::maven::{
    MavenParser, MavenProject, MavenResolutionBudget, MavenResolver, ProfileActivationContext,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const DEPENDENCY_PLUGIN: &str = "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:list";
const LIST_FILE: &str = "hyperion-golden-dependencies.txt";

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/maven_golden")
}

/// Classpath entries keyed by module folder (`.` for the root) and classpath
/// name (`main` or `test`). An entry is `group:artifact:version` or
/// `unresolved <coordinates>`.
type Classpaths = BTreeMap<(String, String), BTreeSet<String>>;

/// A copy of the fixture repository with an empty jar next to every POM that
/// is not a BOM. Neither Maven nor Hyperion reads the jar's contents.
fn materialize_repo(into: &Path) -> PathBuf {
    let repo = into.join("repo");
    copy_dir(&golden_dir().join("repo"), &repo);
    for pom in files_under(&repo) {
        if pom.extension().is_some_and(|ext| ext == "pom") {
            let text = std::fs::read_to_string(&pom).unwrap();
            if !text.contains("<packaging>pom</packaging>") {
                std::fs::write(pom.with_extension("jar"), b"").unwrap();
            }
        }
    }
    repo
}

fn copy_dir(from: &Path, to: &Path) {
    for file in files_under(from) {
        let target = to.join(file.strip_prefix(from).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(&file, &target).unwrap();
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// `.` for the build root, otherwise the module folder relative to it.
fn module_name(module_dir: &Path, root: &Path) -> String {
    let relative = module_dir.strip_prefix(root).unwrap();
    if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        relative.to_string_lossy().replace('\\', "/")
    }
}

fn parse_expected(text: &str) -> Classpaths {
    let mut classpaths = Classpaths::new();
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let mut fields = line.splitn(3, ' ');
        let (module, classpath, entry) = (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap(),
        );
        classpaths
            .entry((module.to_owned(), classpath.to_owned()))
            .or_default()
            .insert(entry.to_owned());
    }
    classpaths
}

/// `group:artifact:version` for a jar inside the Maven-layout `repo`.
fn coordinates_of(jar: &Path, repo: &Path) -> String {
    let Ok(relative) = jar.strip_prefix(repo) else {
        return format!("outside the fixture repository: {}", jar.display());
    };
    let parts: Vec<_> = relative.iter().map(|part| part.to_string_lossy()).collect();
    let [group @ .., artifact, version, _file] = parts.as_slice() else {
        return format!("unexpected jar path: {}", jar.display());
    };
    format!("{}:{artifact}:{version}", group.join("."))
}

/// Every module of the reactor at `root`, with its effective model built the
/// way the language server builds it (`load_reactor_projects` in
/// `hyperion-lsp/src/maven_integration.rs`).
async fn load_reactor(root: &Path, resolver: &MavenResolver) -> Vec<MavenProject> {
    let mut budget = MavenResolutionBudget::default();
    let mut pending = vec![root.to_path_buf()];
    let mut projects = Vec::new();
    while let Some(dir) = pending.pop() {
        let mut project = MavenParser::parse_project(&dir).await.unwrap();
        let context = ProfileActivationContext::new(dir.clone());
        let mut needs_repair = resolver
            .activate_profiles(&mut project, &context)
            .await
            .is_err();
        if project.parent.is_some() {
            needs_repair |= resolver
                .resolve_parent_pom_with_budget(&mut project, &mut budget)
                .await
                .is_err();
        }
        if !project.bom_imports.is_empty() {
            needs_repair |= resolver
                .resolve_bom_imports_with_budget(&mut project, &mut budget)
                .await
                .is_err();
        }
        needs_repair |= !resolver.finalize_project_dependencies(&mut project);
        if needs_repair {
            resolver
                .repair_effective_model(&mut project, &dir.join("pom.xml"))
                .unwrap();
        }
        for module in &project.modules {
            pending.push(dir.join(project.resolve_property(module)));
        }
        projects.push(project);
    }
    projects
}

async fn hyperion_classpaths(root: &Path, repo: &Path) -> Classpaths {
    let resolver = MavenResolver::with_repository(repo.to_path_buf());
    let projects = load_reactor(root, &resolver).await;
    let reports = resolver
        .resolve_dependencies_for_modules(&projects, usize::MAX)
        .await;

    let mut result = Classpaths::new();
    for (project, report) in projects.iter().zip(&reports) {
        let module = module_name(&project.root_dir, root);
        for (classpath, jars) in [("main", &report.main_jars), ("test", &report.resolved_jars)] {
            let entries = result
                .entry((module.clone(), classpath.to_owned()))
                .or_default();
            entries.extend(jars.iter().map(|jar| coordinates_of(jar, repo)));
        }
        result
            .entry((module, "test".to_owned()))
            .or_default()
            .extend(
                report
                    .missing_dependencies
                    .iter()
                    .map(|missing| format!("unresolved {}", missing.coordinates)),
            );
    }
    result.retain(|_, entries| !entries.is_empty());
    result
}

/// Lines such as `app main: Hyperion lacks com.example:beta:2.0`, one per
/// entry where Hyperion and Maven disagree.
fn differences(expected: &Classpaths, actual: &Classpaths) -> Vec<String> {
    let keys: BTreeSet<_> = expected.keys().chain(actual.keys()).collect();
    let empty = BTreeSet::new();
    let mut lines = Vec::new();
    for key @ (module, classpath) in keys {
        let maven = expected.get(key).unwrap_or(&empty);
        let hyperion = actual.get(key).unwrap_or(&empty);
        for entry in maven.difference(hyperion) {
            lines.push(format!("{module} {classpath}: Hyperion lacks {entry}"));
        }
        for entry in hyperion.difference(maven) {
            lines.push(format!("{module} {classpath}: Hyperion adds {entry}"));
        }
    }
    lines
}

async fn assert_matches_maven(case: &str) {
    let case_dir = golden_dir().join("cases").join(case);
    let expected_text = std::fs::read_to_string(case_dir.join("expected.txt"))
        .unwrap_or_else(|_| panic!("{case}/expected.txt is missing; run record_golden_files"));
    let expected = parse_expected(&expected_text);

    let work = tempfile::tempdir().unwrap();
    let repo = materialize_repo(work.path());
    let root = work.path().join(case);
    copy_dir(&case_dir, &root);
    let actual = hyperion_classpaths(&root, &repo).await;

    let differences = differences(&expected, &actual);
    assert!(
        differences.is_empty(),
        "Hyperion's classpaths for {case} differ from Maven's:\n  {}",
        differences.join("\n  ")
    );
}

macro_rules! golden_cases {
    ($($(#[$attribute:meta])* $test:ident => $case:literal,)*) => {
        $(
            $(#[$attribute])*
            #[tokio::test]
            async fn $test() {
                assert_matches_maven($case).await;
            }
        )*

        const CASES: &[&str] = &[$($case),*];
    };
}

golden_cases! {
    scopes => "scopes",
    nearest_wins => "nearest-wins",
    exclusions => "exclusions",
    managed_transitive_version => "managed-transitive-version",
    managed_transitive_scope => "managed-transitive-scope",
    managed_transitive_exclusions => "managed-transitive-exclusions",
    bom_import_order => "bom-import-order",
    child_managed_overrides_parent => "child-managed-overrides-parent",
    child_bom_overrides_parent_bom => "child-bom-overrides-parent-bom",
    child_direct_management_overrides_parent_bom => "child-direct-management-overrides-parent-bom",
    empty_elements => "empty-elements",
    plugin_dependencies => "plugin-dependencies",
    text_forms => "text-forms",
    late_scope_property => "late-scope-property",
    parent_scope_property => "parent-scope-property",
    relative_parent_mismatch => "relative-parent-mismatch",
    inherited_dependency_placeholder => "inherited-dependency-placeholder",
    profile_negation => "profile-negation",
    library_bom_order => "library-bom-order",
    child_property_overrides_parent_management => "child-property-overrides-parent-management",
    profile_property_overrides_version => "profile-property-overrides-version",
}

#[test]
fn every_case_folder_has_a_test() {
    let mut folders: Vec<String> = std::fs::read_dir(golden_dir().join("cases"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    folders.sort();
    let mut listed: Vec<String> = CASES.iter().map(|case| (*case).to_owned()).collect();
    listed.sort();
    assert_eq!(folders, listed);
}

/// `group:artifact:version` and whether the entry belongs on the main
/// classpath, from one line of `dependency:list` such as
/// `com.example:alpha:jar:1.0:compile -- module alpha`.
fn parse_listed_dependency(line: &str) -> Option<(String, bool)> {
    let coordinates = line.split_whitespace().next()?;
    let parts: Vec<&str> = coordinates.split(':').collect();
    let (group, artifact, version, scope) = match parts.as_slice() {
        [group, artifact, _type, version, scope] => (group, artifact, version, scope),
        [group, artifact, _type, _classifier, version, scope] => (group, artifact, version, scope),
        _ => return None,
    };
    Some((format!("{group}:{artifact}:{version}"), *scope != "test"))
}

/// Runs real Maven on every case and writes its `expected.txt`.
#[test]
#[ignore = "runs Maven; use it to record expected.txt after changing a case"]
fn record_golden_files() {
    let mvn = std::env::var("MVN").unwrap_or_else(|_| "mvn".to_owned());
    let version = std::process::Command::new(&mvn)
        .arg("--version")
        .output()
        .expect("mvn must be on the PATH, or set MVN");
    let version = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find(|line| line.starts_with("Apache Maven "))
        .map(|line| line.split(" (").next().unwrap_or(line).to_owned())
        .unwrap_or_else(|| "Apache Maven (unknown version)".to_owned());

    let work = tempfile::tempdir().unwrap();
    let repo = materialize_repo(work.path());
    for case in CASES {
        let case_dir = golden_dir().join("cases").join(case);
        let root = work.path().join(case);
        copy_dir(&case_dir, &root);
        let output = std::process::Command::new(&mvn)
            .args(["-B", "-q", DEPENDENCY_PLUGIN])
            .arg(format!("-Dmaven.repo.local={}", repo.display()))
            .arg(format!("-DoutputFile={LIST_FILE}"))
            .arg("-DoutputScope=true")
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Maven failed for {case}:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let mut lines = BTreeSet::new();
        for list in files_under(&root)
            .into_iter()
            .filter(|file| file.file_name().is_some_and(|name| name == LIST_FILE))
        {
            let module = module_name(list.parent().unwrap(), &root);
            for (entry, main) in std::fs::read_to_string(&list)
                .unwrap()
                .lines()
                .filter_map(parse_listed_dependency)
            {
                if main {
                    lines.insert(format!("{module} main {entry}"));
                }
                lines.insert(format!("{module} test {entry}"));
            }
        }
        let mut text =
            format!("# Recorded from {version} by record_golden_files in maven_golden_tests.rs.\n");
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
        std::fs::write(case_dir.join("expected.txt"), text).unwrap();
    }
}
