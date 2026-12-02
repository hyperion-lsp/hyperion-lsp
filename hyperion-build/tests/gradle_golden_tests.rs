// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Golden tests: Hyperion's offline Gradle model against real Gradle.
//!
//! Each folder in `tests/gradle_golden/cases` is a small Gradle build. Its
//! `expected.txt` holds the classpaths that real Gradle resolved for it. A test
//! here builds the same classpaths with Hyperion, from the same fake Maven
//! repository in `tests/gradle_golden/repo`, and expects the same entries.
//!
//! After adding or changing a case, record the files again. This needs `gradle`
//! on the PATH (or `GRADLE=/path/to/gradle`) and, for the Spring cases, network
//! access to download the plugins:
//!
//! ```text
//! cargo test -p hyperion-build --test gradle_golden_tests -- --ignored record_golden_files
//! ```

use hyperion_build::gradle::{
    ClasspathKind, GradleClasspath, GradleClasspathBuilder, GradleParser, GradleResolver,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gradle_golden")
}

/// Classpath entries keyed by project path and configuration name. An entry
/// is `group:artifact:version`, `project :path` or `unresolved <coordinates>`.
type Classpaths = BTreeMap<(String, String), BTreeSet<String>>;

/// A copy of the fixture repository with an empty jar next to every POM that
/// is not a BOM. Neither Gradle nor Hyperion reads the jar's contents.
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

fn parse_expected(text: &str) -> Classpaths {
    let mut classpaths = Classpaths::new();
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let mut fields = line.splitn(3, ' ');
        let (project, configuration, entry) = (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap(),
        );
        classpaths
            .entry((project.to_owned(), configuration.to_owned()))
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

/// `project :path` for an output folder of another project in the build.
fn project_of(dir: &Path, classpaths: &[GradleClasspath]) -> String {
    classpaths
        .iter()
        .filter(|classpath| dir.starts_with(&classpath.project_root))
        .max_by_key(|classpath| classpath.project_root.components().count())
        .map(|classpath| format!("project {}", classpath.project_path))
        .unwrap_or_else(|| format!("output folder outside the build: {}", dir.display()))
}

async fn hyperion_classpaths(root: &Path, repo: &Path, empty_cache: &Path) -> Classpaths {
    let project = GradleParser::parse_project(root).await.unwrap();
    let resolver = GradleResolver::with_cache_dirs(empty_cache.to_path_buf(), repo.to_path_buf());
    let classpaths = GradleClasspathBuilder::with_resolver(resolver)
        .build_multi_module(&project)
        .await
        .unwrap();

    let mut result = Classpaths::new();
    for classpath in &classpaths {
        for (configuration, kind) in [
            ("compileClasspath", ClasspathKind::Compile),
            ("runtimeClasspath", ClasspathKind::Runtime),
            ("testCompileClasspath", ClasspathKind::TestCompile),
            ("testRuntimeClasspath", ClasspathKind::TestRuntime),
        ] {
            let entries = result
                .entry((classpath.project_path.clone(), configuration.to_owned()))
                .or_default();
            for entry in classpath.dependencies(kind) {
                if entry.starts_with(repo) {
                    entries.insert(coordinates_of(&entry, repo));
                } else {
                    entries.insert(project_of(&entry, &classpaths));
                }
            }
            for missing in &classpath.resolution.missing {
                entries.insert(format!("unresolved {missing}"));
            }
        }
    }
    result.retain(|_, entries| !entries.is_empty());
    result
}

/// Lines such as `:app compileClasspath: Hyperion lacks com.example:beta:2.0`,
/// one per entry where Hyperion and Gradle disagree.
fn differences(expected: &Classpaths, actual: &Classpaths) -> Vec<String> {
    let keys: BTreeSet<_> = expected.keys().chain(actual.keys()).collect();
    let empty = BTreeSet::new();
    let mut lines = Vec::new();
    for key @ (project, configuration) in keys {
        let gradle = expected.get(key).unwrap_or(&empty);
        let hyperion = actual.get(key).unwrap_or(&empty);
        for entry in gradle.difference(hyperion) {
            lines.push(format!("{project} {configuration}: Hyperion lacks {entry}"));
        }
        for entry in hyperion.difference(gradle) {
            lines.push(format!("{project} {configuration}: Hyperion adds {entry}"));
        }
    }
    lines
}

fn isolate_gradle_user_home() -> &'static Path {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let home = tempfile::tempdir().unwrap();
        // The offline model looks for plugin jars and cached modules in the
        // Gradle user home. An empty one keeps local results equal to CI's.
        std::env::set_var("GRADLE_USER_HOME", home.path());
        home
    });
    home.path()
}

async fn assert_matches_gradle(case: &str) {
    let gradle_home = isolate_gradle_user_home();
    let case_dir = golden_dir().join("cases").join(case);
    let expected_text = std::fs::read_to_string(case_dir.join("expected.txt"))
        .unwrap_or_else(|_| panic!("{case}/expected.txt is missing; run record_golden_files"));
    let expected = parse_expected(&expected_text);

    let work = tempfile::tempdir().unwrap();
    let repo = materialize_repo(work.path());
    let root = work.path().join(case);
    copy_dir(&case_dir, &root);
    let actual = hyperion_classpaths(&root, &repo, &gradle_home.join("empty-cache")).await;

    let differences = differences(&expected, &actual);
    assert!(
        differences.is_empty(),
        "Hyperion's classpaths for {case} differ from Gradle's:\n  {}",
        differences.join("\n  ")
    );
}

macro_rules! golden_cases {
    ($($(#[$attribute:meta])* $test:ident => $case:literal,)*) => {
        $(
            $(#[$attribute])*
            #[tokio::test]
            async fn $test() {
                assert_matches_gradle($case).await;
            }
        )*

        const CASES: &[&str] = &[$($case),*];
    };
}

golden_cases! {
    scopes => "scopes",
    scopes_kts => "scopes-kts",
    version_conflict => "version-conflict",
    catalog_forms => "catalog-forms",
    constraints => "constraints",
    enforced_platform => "enforced-platform",
    platform_project => "platform-project",
    force => "force",
    configuration_exclude => "configuration-exclude",
    groovy_notations => "groovy-notations",
    dynamic_versions => "dynamic-versions",
    buildsrc_convention => "buildsrc-convention",
    exclude => "exclude",
    multi_project_catalog => "multi-project-catalog",
    subprojects_block => "subprojects-block",
    subprojects_conditional => "subprojects-conditional",
    root_properties => "root-properties",
    gradle_platform => "gradle-platform",
    maven_bom_imports => "maven-bom-imports",
    spring_boot => "spring-boot",
    spring_boot_apply_false => "spring-boot-apply-false",
    spring_boot_subproject => "spring-boot-subproject",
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

/// Runs real Gradle on every case and writes its `expected.txt`.
#[test]
#[ignore = "runs Gradle; use it to record expected.txt after changing a case"]
fn record_golden_files() {
    let gradle = std::env::var("GRADLE").unwrap_or_else(|_| "gradle".to_owned());
    let version = std::process::Command::new(&gradle)
        .arg("--version")
        .output()
        .expect("gradle must be on the PATH, or set GRADLE");
    let version = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find(|line| line.starts_with("Gradle "))
        .unwrap_or("Gradle (unknown version)")
        .to_owned();

    let work = tempfile::tempdir().unwrap();
    let repo = materialize_repo(work.path());
    for case in CASES {
        let case_dir = golden_dir().join("cases").join(case);
        let root = work.path().join(case);
        copy_dir(&case_dir, &root);
        let output = std::process::Command::new(&gradle)
            .args(["-q", "--no-configuration-cache", "--init-script"])
            .arg(golden_dir().join("record.init.gradle"))
            .arg("hyperionGolden")
            .current_dir(&root)
            .env("HYPERION_GOLDEN_REPO", &repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Gradle failed for {case}:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut text = format!(
            "# Recorded from {version} by record_golden_files in gradle_golden_tests.rs.\n"
        );
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(fields) = line.strip_prefix("HYPERION_GOLDEN\t") {
                text.push_str(&fields.replace('\t', " "));
                text.push('\n');
            }
        }
        std::fs::write(case_dir.join("expected.txt"), text).unwrap();
    }
}
