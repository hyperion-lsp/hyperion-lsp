// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

use hyperion_build::gradle::{
    ClasspathKind, DependencyConfiguration, GradleClasspathBuilder, GradleDependency,
    GradleIncompleteReason, GradleParser, GradleProject, GradleResolver,
};
use std::path::Path;

fn write_fixture(root: &Path) {
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("build.gradle"),
        r#"
apply from: "$rootDir/gradle/dependencies.gradle"

plugins { id 'java' }
repositories { mavenCentral() }
dependencies {
    implementation libs.alpha
    implementation libs.dynamic
    testImplementation libs.missing
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("gradle/dependencies.gradle"),
        r#"
def dynamicVersion = "2.0.0"
versions += [
    alpha: "1.2.3"
]
libs += [
    alpha: "com.example:alpha:$versions.alpha",
    dynamic: "com.example:dynamic:$dynamicVersion",
    missing: "com.example:missing:9.9.9"
]
"#,
    )
    .unwrap();
}

fn write_gradle_artifact(
    cache: &Path,
    group: &str,
    artifact: &str,
    version: &str,
    pom: Option<&str>,
) {
    let artifact_dir = cache
        .join(group)
        .join(artifact)
        .join(version)
        .join("fixture-hash");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    std::fs::write(
        artifact_dir.join(format!("{artifact}-{version}.jar")),
        b"fixture jar",
    )
    .unwrap();
    if let Some(pom) = pom {
        std::fs::write(artifact_dir.join(format!("{artifact}-{version}.pom")), pom).unwrap();
    }
}

#[tokio::test]
async fn applied_legacy_catalog_declares_dependencies() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(fixture.path());

    let project = GradleParser::parse_project(fixture.path()).await.unwrap();
    let coordinates: std::collections::HashSet<_> = project
        .dependencies
        .iter()
        .map(|dependency| dependency.coordinates())
        .collect();

    assert_eq!(project.dependencies.len(), 3);
    assert!(coordinates.contains("com.example:alpha:1.2.3"));
    assert!(coordinates.contains("com.example:dynamic:2.0.0"));
    assert!(coordinates.contains("com.example:missing:9.9.9"));
}

#[tokio::test]
async fn declared_to_resolved_accounting_uses_fake_gradle_cache() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(fixture.path());
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");

    write_gradle_artifact(
        &cache,
        "com.example",
        "alpha",
        "1.2.3",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>transitive</artifactId><version>3.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "dynamic", "2.0.0", None);
    write_gradle_artifact(&cache, "com.example", "transitive", "3.0.0", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let project = GradleParser::parse_project(fixture.path()).await.unwrap();
    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 1)
        .await
        .unwrap();

    assert_eq!(report.declared, 3);
    assert_eq!(report.resolved, 2);
    assert_eq!(report.missing_count(), 1);
    assert_eq!(report.missing, vec!["com.example:missing:9.9.9"]);
    assert_eq!(report.transitive_jars, 1);
    assert!(!report.complete);
    assert_eq!(report.jar_paths.len(), 3);
    assert!(report
        .jar_paths
        .iter()
        .any(|path| path.ends_with("alpha-1.2.3.jar")));
    assert!(report
        .jar_paths
        .iter()
        .any(|path| path.ends_with("dynamic-2.0.0.jar")));
    assert!(report
        .jar_paths
        .iter()
        .any(|path| path.ends_with("transitive-3.0.0.jar")));
    assert_eq!(
        report.explain_path("com.example:alpha:1.2.3"),
        Some(vec!["com.example:alpha:1.2.3".to_owned()])
    );
    assert_eq!(
        report.explain_path("com.example:transitive:3.0.0"),
        Some(vec![
            "com.example:alpha:1.2.3".to_owned(),
            "com.example:transitive:3.0.0".to_owned(),
        ])
    );
}

#[tokio::test]
async fn missing_transitive_jar_marks_resolution_incomplete() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>missing-transitive</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new(
        "missing-transitive".to_string(),
        fixture.path().to_path_buf(),
    );
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(!report.complete);
}

#[tokio::test]
async fn depth_limit_marks_untraversed_transitive_graph_incomplete() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>middle</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "middle",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>leaf</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "leaf",
        "1.0.0",
        Some("<project><dependencies></dependencies></project>"),
    );
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("depth-limited".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 1)
        .await
        .unwrap();
    assert!(!report.complete);
    assert_eq!(
        report.explain_path("com.example:middle:1.0.0"),
        Some(vec![
            "com.example:root:1.0.0".to_owned(),
            "com.example:middle:1.0.0".to_owned(),
        ])
    );
    assert_eq!(report.explain_path("com.example:leaf:1.0.0"), None);

    let complete_report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(complete_report.complete);
    assert_eq!(
        complete_report.explain_path("com.example:leaf:1.0.0"),
        Some(vec![
            "com.example:root:1.0.0".to_owned(),
            "com.example:middle:1.0.0".to_owned(),
            "com.example:leaf:1.0.0".to_owned(),
        ])
    );
}

#[tokio::test]
async fn pom_exclusions_are_applied_to_transitive_resolution() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>middle</artifactId><version>1.0.0</version>
<exclusions><exclusion><groupId>com.example</groupId><artifactId>excluded</artifactId></exclusion></exclusions>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "middle",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>excluded</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "excluded",
        "1.0.0",
        Some("<project><dependencies></dependencies></project>"),
    );
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("exclusions".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(report.complete);
    assert!(report
        .jar_paths
        .iter()
        .all(|path| !path.ends_with("excluded-1.0.0.jar")));
}

#[tokio::test]
async fn pom_classifier_marks_resolution_incomplete_without_guessing_a_jar() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>fixture</artifactId><version>1.0.0</version><classifier>tests</classifier>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "fixture", "1.0.0", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("classifier".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(!report.complete);
    assert!(report.incomplete_reasons.iter().any(|reason| matches!(
        reason,
        GradleIncompleteReason::UnresolvedTransitive { declared_by, dependency, .. }
            if declared_by == "com.example:root:1.0.0" && dependency == "com.example:fixture"
    )));
    assert!(report
        .jar_paths
        .iter()
        .all(|path| !path.ends_with("fixture-1.0.0.jar")));
}

#[tokio::test]
async fn versionless_test_dependency_keeps_test_configuration() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(&cache, "com.example", "test-lib", "4.5.6", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project =
        GradleProject::new("versionless-test".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "test-lib".to_string(),
        version: None,
        configuration: DependencyConfiguration::TestImplementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let builder =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local));
    let classpath = builder.build(&project).await.unwrap();
    let jar = fixture
        .path()
        .join("gradle-cache/com.example/test-lib/4.5.6/fixture-hash/test-lib-4.5.6.jar");

    assert!(classpath.test_dependency_jars.contains(&jar));
    assert!(!classpath.dependency_jars.contains(&jar));
}

#[tokio::test]
async fn versionless_test_dependency_reuses_the_version_declared_for_the_same_module() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(&cache, "com.example", "shared", "1.0.0", None);
    write_gradle_artifact(&cache, "com.example", "shared", "2.0.0", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("same-artifact".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "shared".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "shared".to_string(),
        version: None,
        configuration: DependencyConfiguration::TestImplementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let builder =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local));
    let classpath = builder.build(&project).await.unwrap();
    let main_jar = fixture
        .path()
        .join("gradle-cache/com.example/shared/1.0.0/fixture-hash/shared-1.0.0.jar");
    let test_jar = fixture
        .path()
        .join("gradle-cache/com.example/shared/2.0.0/fixture-hash/shared-2.0.0.jar");

    // A versionless declaration merges with the version another declaration
    // supplies; it must not guess the newest installed version.
    assert!(classpath.dependency_jars.contains(&main_jar));
    assert!(!classpath.dependency_jars.contains(&test_jar));
    assert!(!classpath.test_dependency_jars.contains(&test_jar));
    assert_eq!(classpath.resolution.resolved, 2);
}

#[tokio::test]
async fn dependency_configurations_keep_compile_and_runtime_scopes_separate() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    for artifact in [
        "api",
        "compile-only",
        "annotation",
        "runtime-only",
        "test-compile-only",
        "test-runtime-only",
    ] {
        write_gradle_artifact(&cache, "com.example", artifact, "1.0.0", None);
    }
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("scoped".to_string(), fixture.path().to_path_buf());
    for (artifact, configuration) in [
        ("api", DependencyConfiguration::Api),
        ("compile-only", DependencyConfiguration::CompileOnly),
        ("annotation", DependencyConfiguration::AnnotationProcessor),
        ("runtime-only", DependencyConfiguration::RuntimeOnly),
        (
            "test-compile-only",
            DependencyConfiguration::TestCompileOnly,
        ),
        (
            "test-runtime-only",
            DependencyConfiguration::TestRuntimeOnly,
        ),
    ] {
        project.dependencies.push(GradleDependency {
            exclusions: Vec::new(),
            transitive: true,
            forced: false,
            group: "com.example".to_string(),
            artifact: artifact.to_string(),
            version: Some("1.0.0".to_string()),
            configuration,
            classifier: None,
            packaging: None,
            is_platform: false,
        });
    }

    let builder =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local));
    let classpath = builder.build(&project).await.unwrap();
    let jar = |artifact: &str| {
        fixture.path().join(format!(
            "gradle-cache/com.example/{artifact}/1.0.0/fixture-hash/{artifact}-1.0.0.jar"
        ))
    };

    assert!(classpath
        .compile_dependency_jars
        .contains(&jar("compile-only")));
    assert!(classpath.api_dependency_jars.contains(&jar("api")));
    // Gradle runs annotation processors from their own classpath. Their
    // classes cannot be imported by the sources being compiled.
    assert!(!classpath
        .compile_dependency_jars
        .contains(&jar("annotation")));
    assert!(!classpath.dependency_jars.contains(&jar("compile-only")));
    assert!(!classpath.dependency_jars.contains(&jar("annotation")));
    assert!(classpath.dependency_jars.contains(&jar("runtime-only")));
    assert!(!classpath
        .compile_dependency_jars
        .contains(&jar("runtime-only")));
    assert!(classpath
        .test_compile_dependency_jars
        .contains(&jar("test-compile-only")));
    assert!(!classpath
        .test_dependency_jars
        .contains(&jar("test-compile-only")));
    assert!(classpath
        .test_dependency_jars
        .contains(&jar("test-runtime-only")));
    assert!(!classpath
        .test_compile_dependency_jars
        .contains(&jar("test-runtime-only")));
}

#[tokio::test]
async fn pom_runtime_transitives_stay_out_of_compile_classpath() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>runtime-transitive</artifactId><version>1.0.0</version><scope>runtime</scope>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "runtime-transitive", "1.0.0", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("pom-scopes".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let builder =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local));
    let classpath = builder.build(&project).await.unwrap();
    let runtime_jar = fixture.path().join(
        "gradle-cache/com.example/runtime-transitive/1.0.0/fixture-hash/runtime-transitive-1.0.0.jar",
    );

    assert!(classpath
        .dependencies(ClasspathKind::Runtime)
        .contains(&runtime_jar));
    assert!(!classpath
        .dependencies(ClasspathKind::Compile)
        .contains(&runtime_jar));
}

#[tokio::test]
async fn public_depth_api_fails_closed_for_an_incomplete_report() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>missing</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("fail-closed".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    assert!(resolver
        .resolve_dependencies_with_depth(&project, 2)
        .await
        .is_err());
    assert!(resolver
        .resolve_dependencies_with_docs(&project)
        .await
        .is_err());
}

#[tokio::test]
async fn conflicting_transitive_versions_resolve_to_the_highest_version() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project><dependencies>
<dependency><groupId>com.example</groupId><artifactId>shared</artifactId><version>1.0.0</version></dependency>
<dependency><groupId>com.example</groupId><artifactId>shared</artifactId><version>2.0.0</version></dependency>
</dependencies></project>"#,
        ),
    );
    for version in ["1.0.0", "2.0.0"] {
        write_gradle_artifact(
            &cache,
            "com.example",
            "shared",
            version,
            Some("<project><dependencies></dependencies></project>"),
        );
    }
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("conflict".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    // Gradle keeps one version per module: the highest requested.
    assert!(report.complete, "{:?}", report.incomplete_reasons);
    let shared: Vec<_> = report
        .jar_paths
        .iter()
        .filter(|path| path.to_string_lossy().contains("/shared/"))
        .collect();
    assert_eq!(shared.len(), 1, "{shared:?}");
    assert!(shared[0].ends_with("shared-2.0.0.jar"));
}

#[tokio::test]
async fn explicit_dependency_version_inherits_managed_scope_metadata() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project>
<dependencyManagement><dependencies><dependency>
<groupId>com.example</groupId><artifactId>managed</artifactId><version>1.0.0</version><scope>runtime</scope>
</dependency></dependencies></dependencyManagement>
<dependencies><dependency>
<groupId>com.example</groupId><artifactId>managed</artifactId><version>2.0.0</version>
</dependency></dependencies>
</project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "managed",
        "2.0.0",
        Some("<project><dependencies></dependencies></project>"),
    );
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("managed-scope".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 1)
        .await
        .unwrap();
    let managed_jar = fixture
        .path()
        .join("gradle-cache/com.example/managed/2.0.0/fixture-hash/managed-2.0.0.jar");
    assert!(report.complete);
    assert!(!report.main_compile_jars.contains(&managed_jar));
    assert!(report.main_runtime_jars.contains(&managed_jar));
}

#[tokio::test]
async fn pom_properties_apply_to_optional_dependencies_and_exclusions() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    let maven_local = fixture.path().join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "root",
        "1.0.0",
        Some(
            r#"<project>
<properties><optional.flag>true</optional.flag><excluded.group>com.example</excluded.group><excluded.artifact>excluded</excluded.artifact></properties>
<dependencies>
<dependency><groupId>com.example</groupId><artifactId>optional</artifactId><version>1.0.0</version><optional>${optional.flag}</optional></dependency>
<dependency><groupId>com.example</groupId><artifactId>middle</artifactId><version>1.0.0</version><exclusions><exclusion><groupId>${excluded.group}</groupId><artifactId>${excluded.artifact}</artifactId></exclusion></exclusions></dependency>
</dependencies></project>"#,
        ),
    );
    write_gradle_artifact(
        &cache,
        "com.example",
        "middle",
        "1.0.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>excluded</artifactId><version>1.0.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "optional", "1.0.0", None);
    write_gradle_artifact(&cache, "com.example", "excluded", "1.0.0", None);
    std::fs::create_dir_all(&maven_local).unwrap();

    let mut project = GradleProject::new("properties".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".to_string(),
        artifact: "root".to_string(),
        version: Some("1.0.0".to_string()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    });

    let resolver = GradleResolver::with_cache_dirs(cache, maven_local);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(report.complete);
    assert!(report
        .jar_paths
        .iter()
        .all(|path| !path.ends_with("optional-1.0.0.jar")));
    assert!(report
        .jar_paths
        .iter()
        .all(|path| !path.ends_with("excluded-1.0.0.jar")));
}

fn graph_dependency(artifact: &str) -> GradleDependency {
    GradleDependency {
        exclusions: Vec::new(),
        transitive: true,
        forced: false,
        group: "com.example".into(),
        artifact: artifact.into(),
        version: Some("1.0.0".into()),
        configuration: DependencyConfiguration::Implementation,
        classifier: None,
        packaging: None,
        is_platform: false,
    }
}

fn write_graph(cache: &Path, graph: &[(&str, &[&str])]) {
    for (artifact, children) in graph {
        let dependencies: String = children.iter().map(|child| format!(
            "<dependency><groupId>com.example</groupId><artifactId>{child}</artifactId><version>1.0.0</version></dependency>"
        )).collect();
        write_gradle_artifact(
            cache,
            "com.example",
            artifact,
            "1.0.0",
            Some(&format!(
                "<project><dependencies>{dependencies}</dependencies></project>"
            )),
        );
    }
}

#[tokio::test]
async fn shortest_dependency_paths_are_expanded_regardless_of_declaration_order() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(
        &cache,
        &[
            ("root", &["middle"]),
            ("middle", &["shared"]),
            ("shared", &["leaf"]),
            ("leaf", &[]),
        ],
    );
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    for roots in [["root", "shared"], ["shared", "root"]] {
        let mut project = GradleProject::new("shortest".into(), fixture.path().into());
        project.dependencies = roots.into_iter().map(graph_dependency).collect();
        let report = resolver
            .resolve_dependencies_with_report(&project, 2)
            .await
            .unwrap();
        assert!(
            report.complete,
            "shorter direct paths must finish the graph: {report:?}"
        );
        assert_eq!(report.jar_paths.len(), 4);
        assert_eq!(
            report.explain_path("com.example:leaf:1.0.0"),
            Some(vec![
                "com.example:shared:1.0.0".into(),
                "com.example:leaf:1.0.0".into()
            ])
        );
    }
}

#[tokio::test]
async fn default_classpath_includes_deep_transitives_and_preserves_scope() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(
        &cache,
        &[
            ("a", &["b"]),
            ("b", &["c"]),
            ("c", &["d"]),
            ("d", &["e"]),
            ("e", &[]),
        ],
    );
    let mut project = GradleProject::new("deep".into(), fixture.path().into());
    project.dependencies = vec![graph_dependency("a")];
    project.dependencies[0].configuration = DependencyConfiguration::TestImplementation;
    let builder = GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(
        cache,
        fixture.path().join("maven"),
    ));
    let classpath = builder.build(&project).await.unwrap();
    assert!(classpath.complete);
    assert_eq!(classpath.resolution.jar_paths.len(), 5);
    assert!(classpath.main_classpath().is_empty());
    assert!(classpath
        .test_classpath()
        .iter()
        .any(|path| path.ends_with("e-1.0.0.jar")));
}

#[tokio::test]
async fn cycles_at_depth_boundary_do_not_make_a_complete_graph_incomplete() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(&cache, &[("a", &["b"]), ("b", &["a"])]);
    let mut project = GradleProject::new("cycle".into(), fixture.path().into());
    project.dependencies = vec![graph_dependency("a")];
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    let report = resolver
        .resolve_dependencies_with_report(&project, 1)
        .await
        .unwrap();
    assert!(report.complete);
    assert_eq!(report.jar_paths.len(), 2);
    assert_eq!(report.dependency_edges.len(), 3);
}

#[tokio::test]
async fn shared_metadata_preserves_scopes_and_is_reread_after_refresh() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(&cache, &[("root", &["old"]), ("old", &[])]);
    let mut project = GradleProject::new("refresh".into(), fixture.path().into());
    let mut test_dependency = graph_dependency("root");
    test_dependency.configuration = DependencyConfiguration::TestImplementation;
    project.dependencies = vec![graph_dependency("root"), test_dependency];
    let resolver = GradleResolver::with_cache_dirs(cache.clone(), fixture.path().join("maven"));
    let first = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(first.complete);
    assert_eq!(first.main_compile_jars, first.test_compile_jars);
    write_graph(&cache, &[("root", &["new"]), ("new", &[])]);
    let refreshed = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(refreshed.complete);
    assert_eq!(refreshed.main_compile_jars, refreshed.test_compile_jars);
    assert!(refreshed
        .jar_paths
        .iter()
        .any(|path| path.ends_with("new-1.0.0.jar")));
    assert!(!refreshed
        .jar_paths
        .iter()
        .any(|path| path.ends_with("old-1.0.0.jar")));
}

#[tokio::test]
async fn available_transitive_docs_survive_an_incomplete_graph() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(&cache, &[("root", &["leaf", "missing"]), ("leaf", &[])]);
    let docs = cache.join("com.example/leaf/1.0.0/fixture-hash/leaf-1.0.0-javadoc.jar");
    std::fs::write(&docs, b"fixture docs").unwrap();
    let mut project = GradleProject::new("docs".into(), fixture.path().into());
    project.dependencies = vec![graph_dependency("root")];
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(!report.complete);
    let attached = resolver
        .resolve_artifact_docs(&report.resolved_artifacts)
        .await;
    assert_eq!(
        attached,
        vec![(docs.with_file_name("leaf-1.0.0.jar"), docs)]
    );
}

#[tokio::test]
async fn invalid_coordinates_cannot_escape_dependency_cache_roots() {
    let fixture = tempfile::tempdir().unwrap();
    let resolver =
        GradleResolver::with_cache_dirs(fixture.path().join("cache"), fixture.path().join("maven"));
    for (field, value) in [
        ("group", "../outside"),
        ("group", "com..example"),
        ("artifact", "/outside"),
        ("artifact", "../outside"),
        ("version", "../../outside"),
    ] {
        let mut dep = graph_dependency("root");
        match field {
            "group" => dep.group = value.into(),
            "artifact" => dep.artifact = value.into(),
            _ => dep.version = Some(value.into()),
        }
        assert!(matches!(
            resolver.resolve_dependency(&dep).await,
            Err(hyperion_build::gradle::GradleResolverError::InvalidDependency(_))
        ));
        assert!(resolver.resolve_javadoc(&dep).await.is_err());
        let mut project = GradleProject::new("invalid".into(), fixture.path().into());
        project.dependencies = vec![dep];
        let report = resolver
            .resolve_dependencies_with_report(&project, 2)
            .await
            .unwrap();
        assert!(!report.complete);
        assert_eq!(report.missing.len(), 1);
        assert!(report
            .incomplete_reasons
            .iter()
            .any(|reason| matches!(reason, GradleIncompleteReason::UnsupportedIdentity(_))));
        assert!(report.jar_paths.is_empty());
    }
}

#[tokio::test]
async fn installed_version_guess_never_authorizes_a_complete_classpath() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(&cache, &[("root", &[])]);
    let mut project = GradleProject::new("guess".into(), fixture.path().into());
    let mut dependency = graph_dependency("root");
    dependency.version = None;
    project.dependencies.push(dependency);
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert_eq!(report.cache_selected_versions, 1);
    assert_eq!(
        report.jar_paths.len(),
        1,
        "navigation still gets the cached artifact"
    );
    assert!(
        !report.complete,
        "installed versions are not Gradle's selection result"
    );
    assert!(report
        .incomplete_reasons
        .contains(&GradleIncompleteReason::UnprovenVersion(
            "com.example:root:1.0.0".into()
        )));
}

#[tokio::test]
async fn metadata_is_loaded_from_the_cache_that_supplied_the_artifact() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    let maven = fixture.path().join("maven");
    write_graph(&cache, &[("root", &["actual"]), ("actual", &[])]);
    let local = maven.join("com/example/root/1.0.0");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("root-1.0.0.pom"), "<project><dependencies><dependency><groupId>com.example</groupId><artifactId>stale</artifactId><version>1.0.0</version></dependency></dependencies></project>").unwrap();
    let mut project = GradleProject::new("provenance".into(), fixture.path().into());
    project.dependencies = vec![graph_dependency("root")];
    let resolver = GradleResolver::with_cache_dirs(cache.clone(), maven);
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(report.complete);
    assert!(report
        .jar_paths
        .iter()
        .any(|path| path.ends_with("actual-1.0.0.jar")));
    std::fs::remove_file(cache.join("com.example/root/1.0.0/fixture-hash/root-1.0.0.pom")).unwrap();
    let missing_metadata = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(!missing_metadata.complete);
    assert_eq!(missing_metadata.jar_paths.len(), 1);
    assert!(
        missing_metadata
            .explain_path("com.example:stale:1.0.0")
            .is_none(),
        "must not use another repository's metadata"
    );
}

#[tokio::test]
async fn ambiguous_checksum_variants_and_directories_are_not_selected_as_jars() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    write_graph(&cache, &[("root", &[])]);
    let other = cache.join("com.example/root/1.0.0/other-hash");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("root-1.0.0.jar"), b"different repository bytes").unwrap();
    let dep = graph_dependency("root");
    let resolver = GradleResolver::with_cache_dirs(cache.clone(), fixture.path().join("maven"));
    assert!(resolver.resolve_dependency(&dep).await.is_err());
    let mut project = GradleProject::new("ambiguous".into(), fixture.path().into());
    project.dependencies.push(dep.clone());
    let report = resolver
        .resolve_dependencies_with_report(&project, 1)
        .await
        .unwrap();
    assert!(report.incomplete_reasons.iter().any(|reason| matches!(
        reason,
        GradleIncompleteReason::ArtifactResolutionFailed { error, .. }
            if error.contains("ambiguous cached artifact")
    )));
    std::fs::remove_file(other.join("root-1.0.0.jar")).unwrap();
    std::fs::remove_file(cache.join("com.example/root/1.0.0/fixture-hash/root-1.0.0.jar")).unwrap();
    std::fs::create_dir(other.join("root-1.0.0.jar")).unwrap();
    assert!(resolver.resolve_dependency(&dep).await.is_err());
}

#[tokio::test]
async fn large_shared_graph_preserves_unique_scope_entries() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    let children: Vec<_> = (0..500).map(|i| format!("leaf{i}")).collect();
    let child_names: Vec<_> = children.iter().map(String::as_str).collect();
    write_graph(&cache, &[("root", &child_names)]);
    for child in &child_names {
        write_graph(&cache, &[(child, &[])]);
    }
    let mut project = GradleProject::new("shared".into(), fixture.path().into());
    for configuration in [
        DependencyConfiguration::Implementation,
        DependencyConfiguration::Api,
        DependencyConfiguration::TestImplementation,
    ] {
        let mut dep = graph_dependency("root");
        dep.configuration = configuration;
        project.dependencies.push(dep);
    }
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    let start = std::time::Instant::now();
    for _ in 0..10 {
        let report = resolver
            .resolve_dependencies_with_report(&project, 64)
            .await
            .unwrap();
        assert!(report.complete);
        assert_eq!(report.jar_paths.len(), 501);
        assert_eq!(report.main_compile_jars.len(), 501);
        assert_eq!(report.main_api_jars.len(), 501);
        assert_eq!(report.test_compile_jars.len(), 501);
        assert_eq!(report.direct_jars.len(), 3);
    }
    eprintln!(
        "Shared 501-artifact graph, three scopes, ten loads: {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn inline_dependency_blocks_are_audited_without_losing_closing_boundaries() {
    for (file, content) in [
        (
            "build.gradle",
            "plugins { id 'java' }\ndependencies { implementation 'com.example:root:1.0.0' }\n",
        ),
        (
            "build.gradle.kts",
            "plugins { java }\ndependencies { implementation(\"com.example:root:1.0.0\") }\n",
        ),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join(file), content).unwrap();
        let project = GradleParser::parse_project(fixture.path()).await.unwrap();
        assert_eq!(project.dependencies.len(), 1);
        assert!(GradleParser::find_unaccounted_dependency_syntax(&project)
            .unwrap()
            .is_empty());
        std::fs::write(
            fixture.path().join(file),
            format!("{content}\ndependencies {{ implementation computedCoordinate }}"),
        )
        .unwrap();
        assert!(!GradleParser::find_unaccounted_dependency_syntax(&project)
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn dense_shared_graph_counts_contexts_instead_of_duplicate_queue_entries() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("cache");
    let parents: Vec<_> = (0..130).map(|i| format!("parent{i}")).collect();
    let leaves: Vec<_> = (0..130).map(|i| format!("leaf{i}")).collect();
    let parent_names: Vec<_> = parents.iter().map(String::as_str).collect();
    let leaf_names: Vec<_> = leaves.iter().map(String::as_str).collect();
    write_graph(&cache, &[("root", &parent_names)]);
    for parent in &parent_names {
        write_graph(&cache, &[(parent, &leaf_names)]);
    }
    for leaf in &leaf_names {
        write_graph(&cache, &[(leaf, &[])]);
    }
    let mut project = GradleProject::new("dense".into(), fixture.path().into());
    project.dependencies = vec![graph_dependency("root")];
    let resolver = GradleResolver::with_cache_dirs(cache, fixture.path().join("maven"));
    let report = resolver
        .resolve_dependencies_with_report(&project, 2)
        .await
        .unwrap();
    assert!(
        report.complete,
        "duplicate edges must not exhaust the pending-context budget"
    );
    assert_eq!(report.jar_paths.len(), 261);
    assert_eq!(report.dependency_edges.len(), 1 + 130 + 130 * 130);
}

#[tokio::test]
async fn subproject_resolves_dependencies_from_the_root_version_catalog() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"root\"\ninclude(\"app\")\n",
    )
    .unwrap();
    std::fs::write(root.join("build.gradle.kts"), "plugins { java }\n").unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        "[libraries]\nalpha = { module = \"com.example:alpha\", version = \"1.2.3\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        "plugins { java }\ndependencies {\n    implementation(libs.alpha)\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    let maven_local = root.join("maven-local");
    write_gradle_artifact(&cache, "com.example", "alpha", "1.2.3", None);

    let project = GradleParser::parse_project(root).await.unwrap();
    let classpaths =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local))
            .build_multi_module(&project)
            .await
            .unwrap();

    let app = classpaths
        .iter()
        .find(|classpath| classpath.project_path == ":app")
        .expect("app classpath");
    assert!(
        app.compile_dependency_jars
            .iter()
            .any(|jar| jar.ends_with("alpha-1.2.3.jar")),
        "app must compile against the catalog's alpha jar, got {:?}",
        app.compile_dependency_jars
    );
}

#[tokio::test]
async fn subproject_inherits_the_root_subprojects_block() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle"), "include 'app'\n").unwrap();
    std::fs::write(
        root.join("build.gradle"),
        r#"
subprojects {
    apply plugin: 'java'
    dependencies {
        implementation 'com.example:alpha:1.2.3'
    }
}
"#,
    )
    .unwrap();
    std::fs::write(root.join("app/build.gradle"), "// configured by the root\n").unwrap();
    let cache = root.join("gradle-cache");
    let maven_local = root.join("maven-local");
    write_gradle_artifact(&cache, "com.example", "alpha", "1.2.3", None);

    let project = GradleParser::parse_project(root).await.unwrap();
    let classpaths =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local))
            .build_multi_module(&project)
            .await
            .unwrap();

    let app = classpaths
        .iter()
        .find(|classpath| classpath.project_path == ":app")
        .expect("app classpath");
    assert!(
        app.compile_dependency_jars
            .iter()
            .any(|jar| jar.ends_with("alpha-1.2.3.jar")),
        "app must compile against the root's alpha jar, got {:?}",
        app.compile_dependency_jars
    );
}

#[tokio::test]
async fn maven_bom_import_pins_versionless_dependencies() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("build.gradle"),
        r#"
plugins {
    id 'java'
    id 'io.spring.dependency-management' version '1.1.4'
}
dependencyManagement {
    imports { mavenBom "com.example:bom:1.0" }
}
dependencies {
    implementation 'com.example:alpha'
}
"#,
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    let maven_local = root.join("maven-local");
    write_gradle_artifact(
        &cache,
        "com.example",
        "bom",
        "1.0",
        Some(
            r#"<project><modelVersion>4.0.0</modelVersion>
<groupId>com.example</groupId><artifactId>bom</artifactId><version>1.0</version>
<packaging>pom</packaging>
<dependencyManagement><dependencies>
<dependency><groupId>com.example</groupId><artifactId>alpha</artifactId><version>1.2.3</version></dependency>
</dependencies></dependencyManagement></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "alpha", "1.2.3", None);
    write_gradle_artifact(&cache, "com.example", "alpha", "2.0.0", None);

    let project = GradleParser::parse_project(root).await.unwrap();
    let classpath =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local))
            .build(&project)
            .await
            .unwrap();

    assert!(
        classpath
            .compile_dependency_jars
            .iter()
            .any(|jar| jar.ends_with("alpha-1.2.3.jar")),
        "the BOM must pick alpha 1.2.3 over the newer cached 2.0.0, got {:?}",
        classpath.compile_dependency_jars
    );
}

#[tokio::test]
async fn subproject_reads_versions_from_the_root_gradle_properties() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle"), "include 'app'\n").unwrap();
    std::fs::write(root.join("gradle.properties"), "alphaVersion=1.2.3\n").unwrap();
    std::fs::write(root.join("build.gradle"), "plugins { id 'java' }\n").unwrap();
    std::fs::write(
        root.join("app/build.gradle"),
        "plugins { id 'java' }\ndependencies {\n    implementation \"com.example:alpha:${alphaVersion}\"\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    let maven_local = root.join("maven-local");
    write_gradle_artifact(&cache, "com.example", "alpha", "1.2.3", None);

    let project = GradleParser::parse_project(root).await.unwrap();
    let classpaths =
        GradleClasspathBuilder::with_resolver(GradleResolver::with_cache_dirs(cache, maven_local))
            .build_multi_module(&project)
            .await
            .unwrap();

    let app = classpaths
        .iter()
        .find(|classpath| classpath.project_path == ":app")
        .expect("app classpath");
    assert!(
        app.compile_dependency_jars
            .iter()
            .any(|jar| jar.ends_with("alpha-1.2.3.jar")),
        "app must read alphaVersion from the root gradle.properties, got {:?}",
        app.compile_dependency_jars
    );
}

#[tokio::test]
async fn catalog_plugin_alias_applies_the_plugin_with_its_version() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        r#"
[versions]
boot = "3.2.0"

[plugins]
spring-boot = { id = "org.springframework.boot", version.ref = "boot" }
spring-dm = { id = "io.spring.dependency-management", version = "1.1.4" }
shorthand = "com.example.shorthand:2.0"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("build.gradle.kts"),
        r#"
plugins {
    java
    alias(libs.plugins.spring.boot)
    alias(libs.plugins.springDm) apply false
    alias(libs.plugins.shorthand)
}
"#,
    )
    .unwrap();

    let project = GradleParser::parse_project(root).await.unwrap();
    let version_of = |id: &str| {
        project
            .plugins
            .iter()
            .find(|plugin| plugin.id == id)
            .map(|plugin| plugin.version.clone())
    };

    assert_eq!(
        version_of("org.springframework.boot"),
        Some(Some("3.2.0".to_string()))
    );
    assert_eq!(
        version_of("io.spring.dependency-management"),
        Some(Some("1.1.4".to_string()))
    );
    assert_eq!(
        version_of("com.example.shorthand"),
        Some(Some("2.0".to_string()))
    );
}

fn write_bom(cache: &Path, artifact: &str, alpha_version: &str) {
    write_gradle_artifact(
        cache,
        "com.example",
        artifact,
        "1.0",
        Some(&format!(
            r#"<project><modelVersion>4.0.0</modelVersion>
<groupId>com.example</groupId><artifactId>{artifact}</artifactId><version>1.0</version>
<packaging>pom</packaging>
<dependencyManagement><dependencies>
<dependency><groupId>com.example</groupId><artifactId>alpha</artifactId><version>{alpha_version}</version></dependency>
</dependencies></dependencyManagement></project>"#
        )),
    );
}

async fn compile_jars(root: &Path, cache: std::path::PathBuf, project_path: &str) -> Vec<String> {
    let project = GradleParser::parse_project(root).await.unwrap();
    let resolver = GradleResolver::with_cache_dirs(cache, root.join("maven-local"));
    let classpaths = GradleClasspathBuilder::with_resolver(resolver)
        .build_multi_module(&project)
        .await
        .unwrap();
    let classpath = classpaths
        .iter()
        .find(|classpath| classpath.project_path == project_path)
        .unwrap_or_else(|| panic!("no classpath for {project_path}"));
    classpath
        .compile_dependency_jars
        .iter()
        .filter_map(|jar| jar.file_name()?.to_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn only_spring_imports_blocks_import_boms_and_the_last_import_wins() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("build.gradle"),
        r#"
plugins {
    id 'java'
    id 'io.spring.dependency-management' version '1.1.4'
}
dependencyManagement {
    imports {
        mavenBom "com.example:bom-new:1.0"
        mavenBom "com.example:bom-old:1.0"
    }
    testImplementation {
        imports { mavenBom "com.example:bom-test:1.0" }
    }
}
tasks.register('show') { doLast { println "mavenBom 'com.example:bom-phantom:1.0'" } }
dependencies {
    implementation 'com.example:alpha'
}
"#,
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    write_bom(&cache, "bom-new", "2.0");
    write_bom(&cache, "bom-old", "1.0");
    write_bom(&cache, "bom-test", "4.0");
    write_bom(&cache, "bom-phantom", "3.0");
    for version in ["1.0", "2.0", "3.0", "4.0"] {
        write_gradle_artifact(&cache, "com.example", "alpha", version, None);
    }

    let jars = compile_jars(root, cache, ":").await;
    assert!(
        jars.contains(&"alpha-1.0.jar".to_string()),
        "the last imported BOM must pick alpha 1.0, got {jars:?}"
    );
}

#[tokio::test]
async fn an_included_build_does_not_inherit_the_root_build() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("tools/src/main/java")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(
        root.join("settings.gradle"),
        "include 'app'\nincludeBuild 'tools'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("build.gradle"),
        "subprojects {\n    apply plugin: 'java'\n    dependencies { implementation 'com.example:alpha:1.0' }\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("app/build.gradle"), "// configured by the root\n").unwrap();
    std::fs::write(root.join("tools/build.gradle"), "plugins { id 'java' }\n").unwrap();
    let cache = root.join("gradle-cache");
    write_gradle_artifact(&cache, "com.example", "alpha", "1.0", None);

    let project = GradleParser::parse_project(root).await.unwrap();
    let resolver = GradleResolver::with_cache_dirs(cache, root.join("maven-local"));
    let classpaths = GradleClasspathBuilder::with_resolver(resolver)
        .build_multi_module(&project)
        .await
        .unwrap();
    let tools = classpaths
        .iter()
        .find(|classpath| classpath.project_root.ends_with("tools"))
        .expect("tools classpath");
    assert!(
        tools.compile_dependency_jars.is_empty(),
        "an included build must not get the root's subprojects block, got {:?}",
        tools.compile_dependency_jars
    );
}

#[tokio::test]
async fn subprojects_see_root_properties_and_ext_but_not_script_locals() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle"), "include 'app'\n").unwrap();
    std::fs::write(root.join("gradle.properties"), "alphaVersion=2.0\n").unwrap();
    std::fs::write(
        root.join("build.gradle"),
        "def alphaVersion = '1.0'\next.betaVersion = '3.0'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle"),
        "plugins { id 'java' }\ndependencies {\n    implementation \"com.example:alpha:${alphaVersion}\"\n    implementation \"com.example:beta:${betaVersion}\"\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    for (artifact, version) in [("alpha", "1.0"), ("alpha", "2.0"), ("beta", "3.0")] {
        write_gradle_artifact(&cache, "com.example", artifact, version, None);
    }

    let jars = compile_jars(root, cache, ":app").await;
    assert!(jars.contains(&"alpha-2.0.jar".to_string()), "got {jars:?}");
    assert!(jars.contains(&"beta-3.0.jar".to_string()), "got {jars:?}");
    assert!(!jars.contains(&"alpha-1.0.jar".to_string()), "got {jars:?}");
}

#[tokio::test]
async fn a_subproject_uses_the_build_catalog_and_alias_version_overrides() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::create_dir_all(root.join("app/gradle")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle.kts"), "include(\"app\")\n").unwrap();
    std::fs::write(root.join("build.gradle.kts"), "plugins { java }\n").unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        "[libraries]\nalpha = \"com.example:alpha:1.0\"\n\n[plugins]\nboot = { id = \"org.springframework.boot\", version = \"3.2.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/gradle/libs.versions.toml"),
        "[libraries]\nalpha = \"com.example:alpha:9.0\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        "plugins {\n    java\n    alias(libs.plugins.boot) version \"3.3.0\"\n}\ndependencies {\n    implementation(libs.alpha)\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    for version in ["1.0", "9.0"] {
        write_gradle_artifact(&cache, "com.example", "alpha", version, None);
    }

    let jars = compile_jars(root, cache, ":app").await;
    assert!(jars.contains(&"alpha-1.0.jar".to_string()), "got {jars:?}");
    assert!(!jars.contains(&"alpha-9.0.jar".to_string()), "got {jars:?}");

    let project = GradleParser::parse_subproject(
        &root.join("app"),
        ":app",
        &GradleParser::parse_project(root).await.unwrap(),
    )
    .await
    .unwrap();
    let boot = project
        .plugins
        .iter()
        .find(|plugin| plugin.id == "org.springframework.boot")
        .expect("boot plugin");
    assert_eq!(boot.version.as_deref(), Some("3.3.0"));
}

#[tokio::test]
async fn spring_imports_read_the_call_form_skip_configurations_and_keep_repeat_order() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("build.gradle"),
        r#"
plugins {
    id 'java'
    id 'io.spring.dependency-management' version '1.1.4'
}
dependencyManagement {
    imports({
        mavenBom 'com.example:bom-a:1.0'
        mavenBom 'com.example:bom-b:1.0'
        mavenBom 'com.example:bom-a:1.0'
    })
    configurations(testImplementation, testRuntimeOnly) {
        imports { mavenBom 'com.example:bom-test:1.0' }
    }
}
dependencies {
    implementation 'com.example:alpha'
}
"#,
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    write_bom(&cache, "bom-a", "2.0");
    write_bom(&cache, "bom-b", "1.0");
    write_bom(&cache, "bom-test", "4.0");
    for version in ["1.0", "2.0", "4.0"] {
        write_gradle_artifact(&cache, "com.example", "alpha", version, None);
    }

    let jars = compile_jars(root, cache, ":").await;
    assert!(
        jars.contains(&"alpha-2.0.jar".to_string()),
        "bom-a is imported last, so alpha must be 2.0, got {jars:?}"
    );
}

#[tokio::test]
async fn root_blocks_see_root_variables_and_ext_follows_script_order() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle"), "include 'app'\n").unwrap();
    std::fs::write(root.join("gradle.properties"), "alphaVersion=8.0\n").unwrap();
    std::fs::write(
        root.join("build.gradle"),
        r#"
def alphaVersion = '2.0'
ext {
    betaVersion = '1.0'
}
ext.betaVersion = '3.0'
subprojects {
    apply plugin: 'java'
    dependencies {
        implementation "com.example:alpha:$alphaVersion"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle"),
        "dependencies {\n    implementation \"com.example:beta:${betaVersion}\"\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    for (artifact, version) in [
        ("alpha", "2.0"),
        ("alpha", "8.0"),
        ("beta", "1.0"),
        ("beta", "3.0"),
    ] {
        write_gradle_artifact(&cache, "com.example", artifact, version, None);
    }

    let jars = compile_jars(root, cache, ":app").await;
    assert!(jars.contains(&"alpha-2.0.jar".to_string()), "got {jars:?}");
    assert!(jars.contains(&"beta-3.0.jar".to_string()), "got {jars:?}");
    assert!(!jars.contains(&"alpha-8.0.jar".to_string()), "got {jars:?}");
}

#[tokio::test]
async fn a_subproject_catalog_is_ignored_without_a_root_catalog() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("app/gradle")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle.kts"), "include(\"app\")\n").unwrap();
    std::fs::write(root.join("build.gradle.kts"), "plugins { java }\n").unwrap();
    std::fs::write(
        root.join("app/gradle/libs.versions.toml"),
        "[libraries]\nalpha = \"com.example:alpha:9.0\"\n\n[plugins]\nboot = { id = \"org.springframework.boot\", version = \"3.2.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        "plugins { java }\ndependencies {\n    implementation(libs.alpha)\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    write_gradle_artifact(&cache, "com.example", "alpha", "9.0", None);

    let jars = compile_jars(root, cache, ":app").await;
    assert!(!jars.contains(&"alpha-9.0.jar".to_string()), "got {jars:?}");
}

#[tokio::test]
async fn kotlin_alias_version_call_overrides_the_catalog_version() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        "[plugins]\nboot = { id = \"org.springframework.boot\", version = \"3.2.0\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("build.gradle.kts"),
        "plugins {\n    java\n    alias(libs.plugins.boot).version(\"3.3.0\")\n}\n",
    )
    .unwrap();

    let project = GradleParser::parse_project(root).await.unwrap();
    let boot = project
        .plugins
        .iter()
        .find(|plugin| plugin.id == "org.springframework.boot")
        .expect("boot plugin");
    assert_eq!(boot.version.as_deref(), Some("3.3.0"));
}

#[tokio::test]
async fn an_included_build_does_not_borrow_the_root_spring_boot_version() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("tools/src/main/java")).unwrap();
    std::fs::write(root.join("settings.gradle"), "includeBuild 'tools'\n").unwrap();
    std::fs::write(
        root.join("build.gradle"),
        "plugins {\n    id 'java'\n    id 'org.springframework.boot' version '3.3.0' apply false\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tools/build.gradle"),
        "plugins {\n    id 'java'\n    id 'org.springframework.boot'\n    id 'io.spring.dependency-management' version '1.1.4'\n}\ndependencies {\n    implementation 'com.example:alpha'\n}\n",
    )
    .unwrap();
    let cache = root.join("gradle-cache");
    write_gradle_artifact(
        &cache,
        "org.springframework.boot",
        "spring-boot-dependencies",
        "3.3.0",
        Some(
            r#"<project><modelVersion>4.0.0</modelVersion>
<groupId>org.springframework.boot</groupId><artifactId>spring-boot-dependencies</artifactId><version>3.3.0</version>
<packaging>pom</packaging>
<dependencyManagement><dependencies>
<dependency><groupId>com.example</groupId><artifactId>alpha</artifactId><version>2.0</version></dependency>
</dependencies></dependencyManagement></project>"#,
        ),
    );
    for version in ["2.0", "5.0"] {
        write_gradle_artifact(&cache, "com.example", "alpha", version, None);
    }

    let project = GradleParser::parse_project(root).await.unwrap();
    let resolver = GradleResolver::with_cache_dirs(cache, root.join("maven-local"));
    let classpaths = GradleClasspathBuilder::with_resolver(resolver)
        .build_multi_module(&project)
        .await
        .unwrap();
    let tools = classpaths
        .iter()
        .find(|classpath| classpath.project_root.ends_with("tools"))
        .expect("tools classpath");
    assert!(
        !tools
            .compile_dependency_jars
            .iter()
            .any(|jar| jar.ends_with("alpha-2.0.jar")),
        "tools must not use the outer build's Spring Boot BOM, got {:?}",
        tools.compile_dependency_jars
    );
}

fn applied_library(root: &Path, build_file: &str, build: &str) -> Option<String> {
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/dependencies.gradle"),
        "libs += [alpha: \"com.example:alpha:1.0\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("gradle/old.gradle"),
        "libs += [alpha: \"com.example:alpha:9.9\"]\n",
    )
    .unwrap();
    std::fs::write(root.join(build_file), build).unwrap();
    let project = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(GradleParser::parse_project(root))
        .unwrap();
    project
        .version_catalog
        .and_then(|catalog| catalog.libraries.get("alpha").cloned())
}

#[test]
fn a_kotlin_build_reads_the_scripts_it_applies() {
    let fixture = tempfile::tempdir().unwrap();
    let library = applied_library(
        fixture.path(),
        "build.gradle.kts",
        "plugins { java }\napply(from = \"gradle/dependencies.gradle\")\n",
    );
    assert_eq!(library.as_deref(), Some("com.example:alpha:1.0"));
}

#[test]
fn a_commented_out_apply_from_is_not_read() {
    let fixture = tempfile::tempdir().unwrap();
    let library = applied_library(
        fixture.path(),
        "build.gradle",
        "// apply from: \"$rootDir/gradle/old.gradle\"\napply from: \"$rootDir/gradle/dependencies.gradle\"\nplugins { id 'java' }\n",
    );
    assert_eq!(library.as_deref(), Some("com.example:alpha:1.0"));
}

#[tokio::test]
async fn the_path_to_a_transitive_jar_starts_at_its_versionless_declaration() {
    let fixture = tempfile::tempdir().unwrap();
    let cache = fixture.path().join("gradle-cache");
    write_gradle_artifact(
        &cache,
        "com.example",
        "alpha",
        "2.0",
        Some(
            r#"<project><dependencies><dependency>
<groupId>com.example</groupId><artifactId>beta</artifactId><version>2.0</version>
</dependency></dependencies></project>"#,
        ),
    );
    write_gradle_artifact(&cache, "com.example", "beta", "2.0", None);
    let mut project = GradleProject::new("versionless".to_string(), fixture.path().to_path_buf());
    project.dependencies.push(
        GradleDependency::from_coordinates(
            "com.example:alpha",
            DependencyConfiguration::Implementation,
        )
        .unwrap(),
    );

    let report = GradleResolver::with_cache_dirs(cache, fixture.path().join("m2"))
        .resolve_dependencies_with_report(&project, 8)
        .await
        .unwrap();

    assert_eq!(
        report.explain_path("com.example:beta:2.0"),
        Some(vec![
            "com.example:alpha:2.0".to_owned(),
            "com.example:beta:2.0".to_owned()
        ])
    );
}
