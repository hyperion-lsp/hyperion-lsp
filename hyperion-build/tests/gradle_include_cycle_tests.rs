// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Builds that include each other.
//!
//! Gradle lets a build include another build that includes it back, and a
//! `project(':x').projectDir` override may point at an ancestor folder. Reading
//! such a workspace must finish, or the language server stays on "Resolving
//! Build System" forever.

use hyperion_build::gradle::{
    GradleClasspath, GradleClasspathBuilder, GradleParser, GradleResolver,
};
use std::fs;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

/// Long enough that a slow machine will not trip it, short enough that a
/// non-terminating parse fails the test instead of hanging the suite.
const TERMINATION_BUDGET: Duration = Duration::from_secs(30);

fn write_build(dir: &Path, settings: &str) {
    fs::create_dir_all(dir).expect("create project dir");
    fs::write(dir.join("settings.gradle"), settings).expect("write settings.gradle");
    fs::write(dir.join("build.gradle"), "apply plugin: 'java'\n").expect("write build.gradle");
}

/// The classpaths of every project in the workspace at `root`, resolved
/// against empty caches.
async fn classpaths(root: &Path) -> Vec<GradleClasspath> {
    let empty = TempDir::new().expect("temp dir");
    let read = async {
        let project = GradleParser::parse_project(root)
            .await
            .expect("root parses");
        let resolver =
            GradleResolver::with_cache_dirs(empty.path().join("gradle"), empty.path().join("m2"));
        GradleClasspathBuilder::with_resolver(resolver)
            .build_multi_module(&project)
            .await
            .expect("classpaths build")
    };
    tokio::time::timeout(TERMINATION_BUDGET, read)
        .await
        .expect("reading the workspace must finish")
}

#[tokio::test]
async fn mutually_including_composite_builds_terminate() {
    let temp = TempDir::new().expect("temp dir");
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    write_build(&a, "rootProject.name = 'a'\nincludeBuild '../b'\n");
    write_build(&b, "rootProject.name = 'b'\nincludeBuild '../a'\n");

    let paths: Vec<_> = classpaths(&a)
        .await
        .into_iter()
        .map(|classpath| classpath.project_path)
        .collect();

    assert_eq!(paths, vec![":", ":@build:b"]);
}

#[tokio::test]
async fn project_dir_pointing_at_an_ancestor_terminates() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path();
    let nested = root.join("nested");
    write_build(root, "rootProject.name = 'root'\ninclude ':nested'\n");
    write_build(
        &nested,
        "rootProject.name = 'nested'\ninclude ':loop'\nproject(':loop').projectDir = file('..')\n",
    );

    classpaths(root).await;
}

#[tokio::test]
async fn self_including_build_terminates() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path();
    write_build(root, "rootProject.name = 'root'\nincludeBuild '.'\n");

    classpaths(root).await;
}

/// An included build is a build of its own: each of its projects gets a
/// classpath with its own dependencies.
#[tokio::test]
async fn projects_of_an_included_build_get_their_own_classpaths() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path();
    write_build(root, "rootProject.name = 'root'\nincludeBuild 'tools'\n");
    write_build(
        &root.join("tools"),
        "rootProject.name = 'tools'\ninclude 'cli'\n",
    );
    fs::create_dir_all(root.join("tools/cli")).expect("cli dir");
    fs::write(
        root.join("tools/cli/build.gradle"),
        "apply plugin: 'java'\ndependencies {\n    implementation 'com.example:cli-only:1.0'\n}\n",
    )
    .expect("write cli build");

    let classpaths = classpaths(root).await;

    let requested = |path: &str| {
        classpaths
            .iter()
            .find(|classpath| classpath.project_path == path)
            .unwrap_or_else(|| panic!("no classpath for {path}"))
            .resolution
            .missing
            .clone()
    };
    assert_eq!(
        requested(":@build:tools:cli"),
        vec!["com.example:cli-only:1.0"]
    );
    assert!(requested(":@build:tools").is_empty());
    assert!(requested(":").is_empty());
}
