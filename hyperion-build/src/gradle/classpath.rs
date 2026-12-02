// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Gradle classpath construction.
//!
//! This module builds complete classpaths for Gradle projects by aggregating:
//! - Source directories
//! - Compiled output directories
//! - Resolved dependency JARs
//! - Inter-module dependencies

use super::model::{GradleDependency, GradleProject};
use super::resolver::{GradleResolutionReport, GradleResolver, DEFAULT_TRANSITIVE_DEPTH};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tracing::{debug, info, warn};

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    let mut deduped = Vec::with_capacity(paths.len());
    for path in paths {
        if seen.insert(path.clone()) {
            deduped.push(path);
        }
    }
    deduped
}

/// A complete classpath for a Gradle project
#[derive(Debug, Clone)]
pub struct GradleClasspath {
    /// Project name
    pub project_name: String,

    /// Whether this classpath contains every required project/dependency
    /// entry. Fallback classpaths used for source indexing are deliberately
    /// marked incomplete and must not be published for execution.
    pub complete: bool,

    /// False when the *shape* of the build is uncertain (a module could not be
    /// parsed, a referenced project is unknown, ...), as opposed to some
    /// external JAR being unavailable in the local caches. Source roots and
    /// module ownership can only be trusted when this is true.
    pub structure_complete: bool,

    /// Canonical Gradle project path, separate from the display name.
    pub project_path: String,

    /// Project directory, used to associate this classpath with a module.
    pub project_root: PathBuf,

    /// Source directories (e.g., src/main/java)
    pub source_dirs: Vec<PathBuf>,

    /// Resource directories (e.g., src/main/resources)
    pub resource_dirs: Vec<PathBuf>,

    /// Compiled output directories (e.g., build/classes/java/main)
    pub output_dirs: Vec<PathBuf>,

    /// Compiled output directories supplied by inter-project dependencies.
    pub dependency_output_dirs: Vec<PathBuf>,

    /// Compile-only inter-project output directories.
    pub compile_dependency_output_dirs: Vec<PathBuf>,

    /// Inter-project outputs exported to downstream compile classpaths.
    pub api_dependency_output_dirs: Vec<PathBuf>,

    /// Resolved dependency JAR files
    pub dependency_jars: Vec<PathBuf>,

    /// Main compile-only and compile-visible dependency JARs.
    pub compile_dependency_jars: Vec<PathBuf>,

    /// Main compile dependencies exported to downstream projects.
    pub api_dependency_jars: Vec<PathBuf>,

    /// Main runtime-only dependency JARs.
    pub runtime_dependency_jars: Vec<PathBuf>,

    /// Test source directories
    pub test_source_dirs: Vec<PathBuf>,

    /// Test resource directories
    pub test_resource_dirs: Vec<PathBuf>,

    /// Test output directories
    pub test_output_dirs: Vec<PathBuf>,

    /// Test classpath output directories supplied by inter-project dependencies.
    pub test_dependency_output_dirs: Vec<PathBuf>,

    /// Test compile-only inter-project output directories.
    pub test_compile_dependency_output_dirs: Vec<PathBuf>,

    /// Test inter-project outputs exported to downstream compile classpaths.
    pub test_api_dependency_output_dirs: Vec<PathBuf>,

    /// Test dependency JARs
    pub test_dependency_jars: Vec<PathBuf>,

    /// Test compile-only and compile-visible dependency JARs.
    pub test_compile_dependency_jars: Vec<PathBuf>,

    /// Test compile dependencies exported to downstream test projects.
    pub test_api_dependency_jars: Vec<PathBuf>,

    /// Test runtime-only dependency JARs.
    pub test_runtime_dependency_jars: Vec<PathBuf>,

    /// Exact direct dependency resolution accounting for this classpath.
    pub resolution: GradleResolutionReport,
}

impl GradleClasspath {
    /// Create a new empty classpath
    pub fn new(project_name: String) -> Self {
        Self {
            project_path: format!(":{project_name}"),
            project_name,
            complete: true,
            structure_complete: true,
            project_root: PathBuf::new(),
            source_dirs: Vec::new(),
            resource_dirs: Vec::new(),
            output_dirs: Vec::new(),
            dependency_output_dirs: Vec::new(),
            compile_dependency_output_dirs: Vec::new(),
            api_dependency_output_dirs: Vec::new(),
            dependency_jars: Vec::new(),
            compile_dependency_jars: Vec::new(),
            api_dependency_jars: Vec::new(),
            runtime_dependency_jars: Vec::new(),
            test_source_dirs: Vec::new(),
            test_resource_dirs: Vec::new(),
            test_output_dirs: Vec::new(),
            test_dependency_output_dirs: Vec::new(),
            test_compile_dependency_output_dirs: Vec::new(),
            test_api_dependency_output_dirs: Vec::new(),
            test_dependency_jars: Vec::new(),
            test_compile_dependency_jars: Vec::new(),
            test_api_dependency_jars: Vec::new(),
            test_runtime_dependency_jars: Vec::new(),
            resolution: GradleResolutionReport::default(),
        }
    }

    /// Get all main classpath entries (output + dependencies)
    pub fn main_classpath(&self) -> Vec<PathBuf> {
        let mut classpath = Vec::new();
        classpath.extend_from_slice(&self.output_dirs);
        classpath.extend_from_slice(&self.compile_dependency_output_dirs);
        classpath.extend_from_slice(&self.dependency_output_dirs);
        classpath.extend_from_slice(&self.compile_dependency_jars);
        classpath.extend_from_slice(&self.dependency_jars);
        classpath.extend_from_slice(&self.runtime_dependency_jars);
        dedupe_paths(classpath)
    }

    /// Get all test classpath entries (including main classpath)
    pub fn test_classpath(&self) -> Vec<PathBuf> {
        let mut classpath = Vec::new();
        classpath.extend_from_slice(&self.test_output_dirs);
        classpath.extend_from_slice(&self.test_compile_dependency_output_dirs);
        classpath.extend_from_slice(&self.test_dependency_output_dirs);
        classpath.extend_from_slice(&self.test_compile_dependency_jars);
        classpath.extend_from_slice(&self.output_dirs);
        classpath.extend_from_slice(&self.compile_dependency_output_dirs);
        classpath.extend_from_slice(&self.dependency_output_dirs);
        classpath.extend_from_slice(&self.compile_dependency_jars);
        classpath.extend_from_slice(&self.dependency_jars);
        classpath.extend_from_slice(&self.runtime_dependency_jars);
        classpath.extend_from_slice(&self.test_runtime_dependency_jars);
        classpath.extend_from_slice(&self.test_dependency_jars);
        dedupe_paths(classpath)
    }

    /// Get all source directories (main + test)
    pub fn all_source_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        dirs.extend_from_slice(&self.source_dirs);
        dirs.extend_from_slice(&self.test_source_dirs);
        dirs
    }

    /// Get total number of classpath entries
    pub fn entry_count(&self) -> usize {
        self.output_dirs.len()
            + self.dependency_output_dirs.len()
            + self.compile_dependency_output_dirs.len()
            + self.api_dependency_output_dirs.len()
            + self.dependency_jars.len()
            + self.compile_dependency_jars.len()
            + self.api_dependency_jars.len()
            + self.runtime_dependency_jars.len()
            + self.test_output_dirs.len()
            + self.test_dependency_output_dirs.len()
            + self.test_compile_dependency_output_dirs.len()
            + self.test_api_dependency_output_dirs.len()
            + self.test_dependency_jars.len()
            + self.test_compile_dependency_jars.len()
            + self.test_api_dependency_jars.len()
            + self.test_runtime_dependency_jars.len()
    }

    /// The jars and other projects' output folders on one of Gradle's four
    /// classpaths. This project's own output folders are left out.
    ///
    /// The test jar lists already hold main's dependencies. Other projects'
    /// output folders are recorded for main only, so the test classpaths add
    /// those that main's `implementation` and `api` declarations bring.
    pub fn dependencies(&self, kind: ClasspathKind) -> Vec<PathBuf> {
        let main_runtime_dirs = || self.dependency_output_dirs.iter();
        let main_compile_and_runtime_dirs = || {
            self.compile_dependency_output_dirs
                .iter()
                .filter(|dir| self.dependency_output_dirs.contains(dir))
        };
        let entries: Vec<&PathBuf> = match kind {
            ClasspathKind::Compile => self
                .compile_dependency_jars
                .iter()
                .chain(&self.compile_dependency_output_dirs)
                .collect(),
            ClasspathKind::Runtime => self
                .dependency_jars
                .iter()
                .chain(&self.runtime_dependency_jars)
                .chain(main_runtime_dirs())
                .collect(),
            ClasspathKind::TestCompile => self
                .test_compile_dependency_jars
                .iter()
                .chain(&self.test_compile_dependency_output_dirs)
                .chain(main_compile_and_runtime_dirs())
                .collect(),
            ClasspathKind::TestRuntime => self
                .test_dependency_jars
                .iter()
                .chain(&self.test_runtime_dependency_jars)
                .chain(&self.test_dependency_output_dirs)
                .chain(main_runtime_dirs())
                .collect(),
        };
        dedupe_paths(entries.into_iter().cloned().collect())
    }
}

/// Gradle's four classpaths of a Java project: `compileClasspath`,
/// `runtimeClasspath`, `testCompileClasspath` and `testRuntimeClasspath`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClasspathKind {
    Compile,
    Runtime,
    TestCompile,
    TestRuntime,
}

/// Builder for constructing Gradle classpaths
pub struct GradleClasspathBuilder {
    resolver: GradleResolver,
}

impl GradleClasspathBuilder {
    /// Create a new classpath builder
    pub fn new() -> Self {
        Self {
            resolver: GradleResolver::new(),
        }
    }

    /// Create a builder with a custom resolver
    pub fn with_resolver(resolver: GradleResolver) -> Self {
        Self { resolver }
    }

    /// Build classpath for a Gradle project
    pub async fn build(
        &self,
        project: &GradleProject,
    ) -> Result<GradleClasspath, Box<dyn std::error::Error + Send + Sync>> {
        self.resolver.forget_cached_metadata();
        self.build_project(project).await
    }

    /// Build one project's classpath, reusing the POMs this builder already
    /// read for other projects of the same build.
    async fn build_project(
        &self,
        project: &GradleProject,
    ) -> Result<GradleClasspath, Box<dyn std::error::Error + Send + Sync>> {
        info!("Building classpath for project '{}'", project.name);

        let mut classpath = GradleClasspath::new(project.name.clone());
        classpath.project_root = project.root_dir.clone();
        classpath.project_path = project.project_path.clone();

        // Add source directories from source sets
        for source_set in &project.source_sets {
            if source_set.name == "main" {
                classpath
                    .source_dirs
                    .extend_from_slice(&source_set.java_dirs);
                classpath
                    .resource_dirs
                    .extend_from_slice(&source_set.resource_dirs);

                if let Some(ref output_dir) = source_set.output_dir {
                    classpath.output_dirs.push(output_dir.clone());
                }
            } else if source_set.name == "test" {
                classpath
                    .test_source_dirs
                    .extend_from_slice(&source_set.java_dirs);
                classpath
                    .test_resource_dirs
                    .extend_from_slice(&source_set.resource_dirs);

                if let Some(ref output_dir) = source_set.output_dir {
                    classpath.test_output_dirs.push(output_dir.clone());
                }
            }
        }
        // A convention plugin or a root `subprojects { }` block that the static
        // model did not see can apply the java plugin. Gradle then compiles the
        // conventional layout, so index it when no source set was parsed.
        if classpath.source_dirs.is_empty() {
            classpath.source_dirs =
                hyperion_layout::existing_source_dirs(&project.root_dir, "main");
        }
        if classpath.test_source_dirs.is_empty() {
            classpath.test_source_dirs =
                hyperion_layout::existing_source_dirs(&project.root_dir, "test");
        }
        // Also when no source set was parsed: a buildSrc convention plugin can
        // apply the java plugin, and Gradle then compiles the conventional layout.
        append_standard_language_outputs(&mut classpath.output_dirs, &project.root_dir, "main");
        append_standard_language_outputs(
            &mut classpath.test_output_dirs,
            &project.root_dir,
            "test",
        );

        // Resolve dependencies (including transitive)
        let resolution = self
            .resolver
            .resolve_with_cached_metadata(project, DEFAULT_TRANSITIVE_DEPTH)
            .await?;
        // Each list is one of Gradle's classpaths, as the build tool reports
        // them: the test lists include main's dependencies.
        classpath.compile_dependency_jars = resolution.main_compile_jars.clone();
        classpath.api_dependency_jars = resolution.main_api_jars.clone();
        classpath.dependency_jars = resolution.main_runtime_jars.clone();
        classpath.test_compile_dependency_jars = resolution.test_compile_jars.clone();
        classpath.test_api_dependency_jars = resolution.test_api_jars.clone();
        classpath.test_dependency_jars = resolution.test_runtime_jars.clone();
        classpath.resolution = resolution;
        classpath.complete = classpath.resolution.complete;

        info!(
            "Built classpath with {} main entries, {} test entries",
            classpath.main_classpath().len(),
            classpath.test_classpath().len()
        );

        debug!("Main classpath: {:?}", classpath.main_classpath());
        debug!("Test classpath: {:?}", classpath.test_classpath());

        Ok(classpath)
    }

    /// Build classpaths for every project of a build, and for the projects of
    /// the builds it includes with `includeBuild`.
    pub async fn build_multi_module(
        &self,
        root_project: &GradleProject,
    ) -> Result<Vec<GradleClasspath>, Box<dyn std::error::Error + Send + Sync>> {
        // Every build rereads POMs: a refresh must see edited files.
        self.resolver.forget_cached_metadata();
        let mut visited_builds = HashSet::from([canonical_dir(&root_project.root_dir)]);
        let classpaths = self
            .build_with_included_builds(root_project, &mut visited_builds)
            .await?;
        info!(
            "Built classpaths for {} projects of {}",
            classpaths.len(),
            root_project.name
        );
        Ok(classpaths)
    }

    async fn build_with_included_builds(
        &self,
        root_project: &GradleProject,
        visited_builds: &mut HashSet<PathBuf>,
    ) -> Result<Vec<GradleClasspath>, Box<dyn std::error::Error + Send + Sync>> {
        let mut classpaths = Vec::new();
        let mut projects = HashMap::new();
        projects.insert(root_project.project_path.clone(), root_project.clone());

        let mut included_builds = Vec::new();
        for subproject_name in &root_project.subprojects {
            let Some(subproject_dir) = root_project.subproject_dirs.get(subproject_name) else {
                warn!("Subproject '{subproject_name}' directory not found, skipping");
                continue;
            };
            if let Some(build_name) = subproject_name.strip_prefix("@build:") {
                included_builds.push((build_name, subproject_dir));
                continue;
            }
            let project_path = canonical_project_path(subproject_name);
            match super::parser::GradleParser::parse_subproject(
                subproject_dir,
                &project_path,
                root_project,
            )
            .await
            {
                Ok(mut subproject) => {
                    subproject.project_path = project_path.clone();
                    inherit_root_plugin_versions(&mut subproject, &root_project.plugins);
                    projects.insert(project_path, subproject);
                }
                Err(e) => {
                    warn!("Failed to parse subproject '{subproject_name}': {e}");
                    classpaths.extend(source_only_classpath(&project_path, subproject_dir));
                }
            }
        }

        // A producer is resolved before its consumers, so a versionless
        // declaration it passes on carries the version it resolved to.
        let mut resolved_versions: HashMap<String, HashMap<(String, String), String>> =
            HashMap::new();
        for project_path in dependency_order(&projects) {
            let project = &projects[&project_path];
            let consumer = with_project_exports(project, &projects, &resolved_versions);
            match self.build_project(&consumer).await {
                Ok(mut classpath) => {
                    resolved_versions.insert(
                        project_path.clone(),
                        classpath
                            .resolution
                            .direct_jars
                            .iter()
                            .filter_map(|(_, dependency, _)| {
                                Some((
                                    (dependency.group.clone(), dependency.artifact.clone()),
                                    dependency.version.clone()?,
                                ))
                            })
                            .collect(),
                    );
                    add_inter_project_dependencies(
                        &mut classpath,
                        project,
                        &root_project.subproject_dirs,
                    );
                    classpaths.push(classpath);
                }
                Err(e) if project_path == ":" => return Err(e),
                Err(e) => {
                    warn!("Failed to build classpath for subproject '{project_path}': {e}");
                    classpaths.extend(source_only_classpath(&project_path, &project.root_dir));
                }
            }
        }
        // The root's classpath comes first.
        if let Some(root_index) = classpaths
            .iter()
            .position(|classpath| classpath.project_path == ":")
        {
            let root = classpaths.remove(root_index);
            classpaths.insert(0, root);
        }

        add_transitive_inter_project_dependencies(&mut classpaths, &projects);

        // An included build is a separate build. Builds may include each
        // other, so each one is built once.
        for (build_name, build_dir) in included_builds {
            let included_path = canonical_project_path(&format!("@build:{build_name}"));
            if !visited_builds.insert(canonical_dir(build_dir)) {
                debug!("Included build '{build_name}' is already part of this workspace");
                continue;
            }
            let included = match super::parser::GradleParser::parse_project(build_dir).await {
                Ok(included_root) => {
                    Box::pin(self.build_with_included_builds(&included_root, visited_builds)).await
                }
                Err(e) => Err(e.into()),
            };
            match included {
                Ok(included_classpaths) => {
                    for mut classpath in included_classpaths {
                        classpath.project_path = if classpath.project_path == ":" {
                            included_path.clone()
                        } else {
                            format!("{included_path}{}", classpath.project_path)
                        };
                        classpaths.push(classpath);
                    }
                }
                Err(e) => {
                    warn!("Failed to build included build '{build_name}': {e}");
                    classpaths.extend(source_only_classpath(&included_path, build_dir));
                }
            }
        }

        Ok(classpaths)
    }
}

/// A consumer's classpath includes the external JARs its project dependencies
/// bring along: a module that depends on `:core` compiles against `:core`'s
/// `api` JARs and runs with `:core`'s runtime JARs, exactly like Gradle's
/// project-to-project variant selection.
fn append_standard_language_outputs(
    output_dirs: &mut Vec<PathBuf>,
    project_root: &std::path::Path,
    source_set: &str,
) {
    for language in hyperion_layout::JVM_LANGUAGES {
        let source_dir = project_root.join("src").join(source_set).join(language);
        let output_dir = hyperion_layout::gradle_class_dir(project_root, language, source_set);
        if (source_dir.is_dir() || output_dir.is_dir()) && !output_dirs.contains(&output_dir) {
            output_dirs.push(output_dir);
        }
    }
}

fn standard_language_outputs(project_root: &std::path::Path, source_set: &str) -> Vec<PathBuf> {
    let mut output_dirs = Vec::new();
    append_standard_language_outputs(&mut output_dirs, project_root, source_set);
    output_dirs
}

fn add_inter_project_dependencies(
    classpath: &mut GradleClasspath,
    project: &GradleProject,
    project_dirs: &std::collections::HashMap<String, PathBuf>,
) {
    for (config, referenced_project) in ordered_project_dependencies(project) {
        debug!(
            "Project '{}' depends on project '{}' (config: {:?})",
            project.name, referenced_project, config
        );
        let Some(referenced_root) = lookup_project_dir(project_dirs, referenced_project) else {
            debug!(
                "Referenced project '{}' not found while building '{}' classpath",
                referenced_project, project.name
            );
            classpath.complete = false;
            classpath.structure_complete = false;
            continue;
        };
        let referenced_outputs = standard_language_outputs(referenced_root, "main");
        let (runtime_outputs, compile_outputs, api_outputs) = if config.is_test() {
            (
                &mut classpath.test_dependency_output_dirs,
                &mut classpath.test_compile_dependency_output_dirs,
                &mut classpath.test_api_dependency_output_dirs,
            )
        } else {
            (
                &mut classpath.dependency_output_dirs,
                &mut classpath.compile_dependency_output_dirs,
                &mut classpath.api_dependency_output_dirs,
            )
        };
        for output_dir in referenced_outputs {
            if config.is_runtime() && !runtime_outputs.contains(&output_dir) {
                debug!(
                    "Adding inter-project runtime output for '{}': {:?}",
                    project.name, output_dir
                );
                runtime_outputs.push(output_dir.clone());
            }
            if config.is_compile() && !compile_outputs.contains(&output_dir) {
                debug!(
                    "Adding inter-project compile output for '{}': {:?}",
                    project.name, output_dir
                );
                compile_outputs.push(output_dir.clone());
            }
            if config.is_api() && !api_outputs.contains(&output_dir) {
                api_outputs.push(output_dir);
            }
        }
    }
}

/// Project paths with every project after the projects it depends on, outside
/// test configurations. Projects in a dependency cycle keep settings order.
fn dependency_order(projects: &HashMap<String, GradleProject>) -> Vec<String> {
    fn visit(
        path: &str,
        projects: &HashMap<String, GradleProject>,
        visiting: &mut HashSet<String>,
        ordered: &mut Vec<String>,
    ) {
        if ordered.iter().any(|done| done == path) || !visiting.insert(path.to_string()) {
            return;
        }
        if let Some(project) = projects.get(path) {
            for (configuration, dependency) in ordered_project_dependencies(project) {
                if !configuration.is_test() {
                    visit(
                        &canonical_project_path(dependency),
                        projects,
                        visiting,
                        ordered,
                    );
                }
            }
            ordered.push(path.to_string());
        }
    }
    let mut paths: Vec<&String> = projects.keys().collect();
    paths.sort();
    let mut ordered = Vec::new();
    let mut visiting = HashSet::new();
    for path in paths {
        visit(path, projects, &mut visiting, &mut ordered);
    }
    ordered
}

/// What a project passes on to a project that depends on it, as Gradle's
/// `apiElements` and `runtimeElements` variants: its `api` declarations for
/// compiling, and its `api`, `implementation` and `runtimeOnly` declarations
/// for running. Project dependencies pass theirs on through `api` for both,
/// and through `implementation` and `runtimeOnly` for running only.
#[derive(Default)]
struct ProjectExports {
    compile: Vec<GradleDependency>,
    runtime: Vec<GradleDependency>,
}

fn project_exports(
    path: &str,
    projects: &HashMap<String, GradleProject>,
    resolved_versions: &HashMap<String, HashMap<(String, String), String>>,
    visiting: &mut HashSet<String>,
) -> ProjectExports {
    use super::model::DependencyConfiguration as Configuration;
    let mut exports = ProjectExports::default();
    let Some(project) = projects.get(path) else {
        return exports;
    };
    if !visiting.insert(path.to_string()) {
        return exports;
    }
    let versions = resolved_versions.get(path);
    for dependency in &project.dependencies {
        let mut dependency = dependency.clone();
        if dependency.version.is_none() {
            dependency.version = versions
                .and_then(|versions| {
                    versions.get(&(dependency.group.clone(), dependency.artifact.clone()))
                })
                .cloned();
        }
        match dependency.configuration {
            Configuration::Api => {
                exports.compile.push(dependency.clone());
                exports.runtime.push(dependency);
            }
            Configuration::Implementation | Configuration::RuntimeOnly => {
                exports.runtime.push(dependency);
            }
            _ => {}
        }
    }
    for (configuration, dependency) in ordered_project_dependencies(project) {
        let passed_on = project_exports(
            &canonical_project_path(dependency),
            projects,
            resolved_versions,
            visiting,
        );
        match configuration {
            Configuration::Api => {
                exports.compile.extend(passed_on.compile);
                exports.runtime.extend(passed_on.runtime);
            }
            Configuration::Implementation | Configuration::RuntimeOnly => {
                exports.runtime.extend(passed_on.runtime);
            }
            _ => {}
        }
    }
    visiting.remove(path);
    exports
}

/// `consumer` with the declarations its project dependencies pass on to it,
/// so that resolving it settles version conflicts across both, as Gradle does.
fn with_project_exports(
    consumer: &GradleProject,
    projects: &HashMap<String, GradleProject>,
    resolved_versions: &HashMap<String, HashMap<(String, String), String>>,
) -> GradleProject {
    use super::model::DependencyConfiguration as Configuration;
    let mut extended = consumer.clone();
    for (configuration, dependency) in ordered_project_dependencies(consumer) {
        let mut visiting = HashSet::from([consumer.project_path.clone()]);
        let exports = project_exports(
            &canonical_project_path(dependency),
            projects,
            resolved_versions,
            &mut visiting,
        );
        let compile_as = match configuration {
            Configuration::Implementation
            | Configuration::Api
            | Configuration::CompileOnly
            | Configuration::TestImplementation
            | Configuration::TestCompileOnly => Some(configuration.clone()),
            _ => None,
        };
        let runtime_as = match configuration {
            Configuration::Implementation | Configuration::Api | Configuration::RuntimeOnly => {
                Some(Configuration::RuntimeOnly)
            }
            Configuration::TestImplementation | Configuration::TestRuntimeOnly => {
                Some(Configuration::TestRuntimeOnly)
            }
            Configuration::DevelopmentOnly => Some(Configuration::DevelopmentOnly),
            _ => None,
        };
        let added = compile_as
            .into_iter()
            .flat_map(|as_configuration| {
                exports
                    .compile
                    .iter()
                    .map(move |dependency| (as_configuration.clone(), dependency))
            })
            .chain(runtime_as.into_iter().flat_map(|as_configuration| {
                exports
                    .runtime
                    .iter()
                    .map(move |dependency| (as_configuration.clone(), dependency))
            }));
        for (as_configuration, dependency) in added {
            let mut dependency = dependency.clone();
            dependency.configuration = as_configuration;
            if !extended
                .dependencies
                .iter()
                .any(|existing| existing.same_declaration(&dependency))
            {
                extended.dependencies.push(dependency);
            }
        }
    }
    extended
}

/// A classpath with only the conventional source folders of a project whose
/// build could not be read, so its sources are still indexed. `None` when the
/// project has no such folder.
fn source_only_classpath(
    project_path: &str,
    project_dir: &std::path::Path,
) -> Option<GradleClasspath> {
    let name = project_path.rsplit(':').next().unwrap_or(project_path);
    let mut classpath = GradleClasspath::new(name.to_string());
    classpath.complete = false;
    classpath.structure_complete = false;
    classpath.project_root = project_dir.to_path_buf();
    classpath.project_path = project_path.to_string();
    classpath.source_dirs = hyperion_layout::existing_source_dirs(project_dir, "main");
    classpath.test_source_dirs = hyperion_layout::existing_source_dirs(project_dir, "test");
    (!classpath.source_dirs.is_empty() || !classpath.test_source_dirs.is_empty())
        .then_some(classpath)
}

/// Fill in the versions a subproject's plugins and Spring Boot BOM take from
/// its root build.
///
/// `plugins { id 'x' version '1' apply false }` in the root declares the
/// version of a plugin that subprojects apply without one.
/// `SpringBootPlugin.BOM_COORDINATES` carries the version of the Spring Boot
/// plugin on the build classpath, which the root declares even when the
/// subproject does not apply it.
fn inherit_root_plugin_versions(
    subproject: &mut GradleProject,
    root_plugins: &[super::model::GradlePlugin],
) {
    for plugin in &mut subproject.plugins {
        if plugin.version.is_none() {
            plugin.version = root_plugins
                .iter()
                .find(|root_plugin| root_plugin.id == plugin.id)
                .and_then(|root_plugin| root_plugin.version.clone());
        }
    }
    let boot_version_of = |plugins: &[super::model::GradlePlugin]| {
        plugins
            .iter()
            .find(|plugin| plugin.id == "org.springframework.boot")
            .and_then(|plugin| plugin.version.clone())
    };
    let boot_version =
        boot_version_of(&subproject.plugins).or_else(|| boot_version_of(root_plugins));
    let is_boot_bom = |group: &str, artifact: &str| {
        group == "org.springframework.boot" && artifact == "spring-boot-dependencies"
    };
    for dependency in &mut subproject.dependencies {
        if dependency.is_platform
            && dependency.version.is_none()
            && is_boot_bom(&dependency.group, &dependency.artifact)
        {
            dependency.version = boot_version.clone();
        }
    }
    for bom in &mut subproject.maven_boms {
        if bom.version.is_none() && is_boot_bom(&bom.group, &bom.artifact) {
            bom.version = boot_version.clone();
        }
    }
}

fn canonical_dir(dir: &std::path::Path) -> PathBuf {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

fn canonical_project_path(project_name: &str) -> String {
    let trimmed = project_name.trim();
    if trimmed.is_empty() || trimmed == ":" {
        ":".to_string()
    } else {
        format!(":{}", trimmed.trim_start_matches(':'))
    }
}

fn lookup_project_dir<'a>(
    project_dirs: &'a std::collections::HashMap<String, PathBuf>,
    project_name: &str,
) -> Option<&'a PathBuf> {
    project_dirs
        .get(project_name)
        .or_else(|| project_dirs.get(project_name.trim_start_matches(':')))
        .or_else(|| project_dirs.get(&canonical_project_path(project_name)))
}

fn ordered_project_dependencies(
    project: &GradleProject,
) -> Vec<(&super::model::DependencyConfiguration, &str)> {
    let mut dependencies = project
        .project_dependencies
        .iter()
        .flat_map(|(configuration, projects)| {
            projects
                .iter()
                .map(move |project| (configuration, project.as_str()))
        })
        .collect::<Vec<_>>();
    dependencies.sort_by(
        |(left_config, left_project), (right_config, right_project)| {
            format!("{left_config:?}")
                .cmp(&format!("{right_config:?}"))
                .then_with(|| left_project.cmp(right_project))
        },
    );
    dependencies
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DependencyVisibility {
    compile: bool,
    runtime: bool,
    api: bool,
}

impl DependencyVisibility {
    fn from_configuration(configuration: &super::model::DependencyConfiguration) -> Self {
        Self {
            compile: configuration.is_compile(),
            runtime: configuration.is_runtime(),
            api: configuration.is_api(),
        }
    }
}

struct InterProjectTraversal<'a> {
    consumer_index: usize,
    target_is_test: bool,
    visited: std::collections::HashSet<(String, DependencyVisibility)>,
    project_definitions: &'a std::collections::HashMap<String, GradleProject>,
    classpath_indices: &'a std::collections::HashMap<String, usize>,
}

fn add_transitive_inter_project_dependencies(
    classpaths: &mut [GradleClasspath],
    project_definitions: &std::collections::HashMap<String, GradleProject>,
) {
    let classpath_indices: std::collections::HashMap<String, usize> = classpaths
        .iter()
        .enumerate()
        .map(|(index, classpath)| (classpath.project_path.clone(), index))
        .collect();

    let mut definitions = project_definitions.iter().collect::<Vec<_>>();
    definitions.sort_unstable_by_key(|(name, _)| *name);
    for (project_name, project) in definitions {
        let project_path = if project_name.starts_with(':') {
            project_name.clone()
        } else {
            project.project_path.clone()
        };
        let Some(&consumer_index) = classpath_indices.get(&project_path) else {
            continue;
        };
        for (configuration, dependency) in ordered_project_dependencies(project) {
            let visibility = DependencyVisibility::from_configuration(configuration);
            let mut traversal = InterProjectTraversal {
                consumer_index,
                target_is_test: configuration.is_test(),
                visited: std::collections::HashSet::from([(project_path.clone(), visibility)]),
                project_definitions,
                classpath_indices: &classpath_indices,
            };
            add_project_dependency(dependency, visibility, classpaths, &mut traversal);
        }
    }
}

fn add_project_dependency(
    dependency_name: &str,
    visibility: DependencyVisibility,
    classpaths: &mut [GradleClasspath],
    traversal: &mut InterProjectTraversal<'_>,
) {
    let dependency_path = canonical_project_path(dependency_name);
    if !traversal
        .visited
        .insert((dependency_path.clone(), visibility))
    {
        return;
    }
    let Some(&dependency_index) = traversal.classpath_indices.get(&dependency_path) else {
        classpaths[traversal.consumer_index].complete = false;
        classpaths[traversal.consumer_index].structure_complete = false;
        return;
    };
    let dependency_classpath = classpaths[dependency_index].clone();
    let (runtime_outputs, compile_outputs, api_outputs) = if traversal.target_is_test {
        (
            &mut classpaths[traversal.consumer_index].test_dependency_output_dirs,
            &mut classpaths[traversal.consumer_index].test_compile_dependency_output_dirs,
            &mut classpaths[traversal.consumer_index].test_api_dependency_output_dirs,
        )
    } else {
        (
            &mut classpaths[traversal.consumer_index].dependency_output_dirs,
            &mut classpaths[traversal.consumer_index].compile_dependency_output_dirs,
            &mut classpaths[traversal.consumer_index].api_dependency_output_dirs,
        )
    };
    if visibility.runtime {
        for output_dir in dependency_classpath
            .output_dirs
            .iter()
            .chain(dependency_classpath.dependency_output_dirs.iter())
        {
            if !runtime_outputs.contains(output_dir) {
                runtime_outputs.push(output_dir.clone());
            }
        }
    }
    if visibility.compile {
        for output_dir in dependency_classpath
            .output_dirs
            .iter()
            .chain(dependency_classpath.api_dependency_output_dirs.iter())
        {
            if !compile_outputs.contains(output_dir) {
                compile_outputs.push(output_dir.clone());
            }
        }
    }
    if visibility.api {
        for output_dir in dependency_classpath
            .api_dependency_output_dirs
            .iter()
            .chain(dependency_classpath.output_dirs.iter())
        {
            if !api_outputs.contains(output_dir) {
                api_outputs.push(output_dir.clone());
            }
        }
    }
    let Some(dependency_project) = traversal
        .project_definitions
        .get(&dependency_path)
        .or_else(|| traversal.project_definitions.get(dependency_name))
    else {
        classpaths[traversal.consumer_index].complete = false;
        classpaths[traversal.consumer_index].structure_complete = false;
        return;
    };
    for (configuration, transitive_dependency) in ordered_project_dependencies(dependency_project) {
        if configuration.is_test() {
            continue;
        }
        // Only API project edges expose the producer's transitive compile
        // dependencies to this consumer. Implementation/compileOnly/
        // annotationProcessor still make the producer's own output available
        // above, but their dependencies are intentionally not exported.
        let child_visibility = DependencyVisibility {
            compile: visibility.compile && configuration.is_api(),
            runtime: visibility.runtime && configuration.is_runtime(),
            api: visibility.api && configuration.is_api(),
        };
        if !child_visibility.compile && !child_visibility.runtime {
            continue;
        }
        add_project_dependency(
            transitive_dependency,
            child_visibility,
            classpaths,
            traversal,
        );
    }
}

impl Default for GradleClasspathBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gradle::model::{DependencyConfiguration, SourceSet};

    #[test]
    fn test_classpath_creation() {
        let classpath = GradleClasspath::new("test-project".to_string());
        assert_eq!(classpath.project_name, "test-project");
        assert_eq!(classpath.entry_count(), 0);
    }

    #[test]
    fn test_main_classpath() {
        let mut classpath = GradleClasspath::new("test".to_string());
        classpath
            .output_dirs
            .push(PathBuf::from("/project/build/classes"));
        classpath
            .dependency_jars
            .push(PathBuf::from("/home/.m2/guava.jar"));

        let main_cp = classpath.main_classpath();
        assert_eq!(main_cp.len(), 2);
    }

    #[test]
    fn standard_outputs_include_groovy() {
        // The Groovy plugin's output directory is recognised for
        // inter-project dependencies like the Java one.
        let temp = tempfile::tempdir().unwrap();
        for language in ["java", "groovy"] {
            std::fs::create_dir_all(temp.path().join("src/main").join(language)).unwrap();
        }
        assert_eq!(
            standard_language_outputs(temp.path(), "main"),
            vec![
                temp.path().join("build/classes/java/main"),
                temp.path().join("build/classes/groovy/main"),
            ]
        );
    }

    #[test]
    fn inter_project_dependencies_keep_all_language_outputs_separate_from_jars() {
        let temp = tempfile::tempdir().unwrap();
        let core = temp.path().join("core");
        for language in ["java", "kotlin", "scala"] {
            std::fs::create_dir_all(core.join("src/main").join(language)).unwrap();
        }
        let mut app = GradleProject::new("app".to_string(), temp.path().join("app"));
        app.project_dependencies.insert(
            DependencyConfiguration::Implementation,
            vec!["core".to_string()],
        );
        let mut project_dirs = std::collections::HashMap::new();
        project_dirs.insert("core".to_string(), core.clone());
        let mut classpath = GradleClasspath::new("app".to_string());

        add_inter_project_dependencies(&mut classpath, &app, &project_dirs);

        assert_eq!(
            classpath.dependency_output_dirs,
            vec![
                core.join("build/classes/java/main"),
                core.join("build/classes/kotlin/main"),
                core.join("build/classes/scala/main"),
            ]
        );
        assert!(classpath.dependency_jars.is_empty());
    }

    #[test]
    fn missing_inter_project_dependency_marks_classpath_incomplete() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = GradleProject::new("app".to_string(), temp.path().join("app"));
        app.project_dependencies.insert(
            DependencyConfiguration::Implementation,
            vec!["missing".to_string()],
        );
        let mut classpath = GradleClasspath::new("app".to_string());

        add_inter_project_dependencies(&mut classpath, &app, &std::collections::HashMap::new());

        assert!(!classpath.complete);
    }

    #[test]
    fn inter_project_dependencies_include_transitive_runtime_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let app_root = temp.path().join("app");
        let service_root = temp.path().join("service");
        let core_root = temp.path().join("core");
        let mut app = GradleProject::new("app".to_string(), app_root.clone());
        app.project_dependencies.insert(
            DependencyConfiguration::Implementation,
            vec!["service".to_string()],
        );
        let mut service = GradleProject::new("service".to_string(), service_root.clone());
        service.project_dependencies.insert(
            DependencyConfiguration::Implementation,
            vec!["core".to_string()],
        );
        let core = GradleProject::new("core".to_string(), core_root.clone());

        let mut app_classpath = GradleClasspath::new("app".to_string());
        app_classpath.project_root = app_root;
        let mut service_classpath = GradleClasspath::new("service".to_string());
        service_classpath.project_root = service_root;
        service_classpath
            .output_dirs
            .push(PathBuf::from("/build/service/classes"));
        let mut core_classpath = GradleClasspath::new("core".to_string());
        core_classpath.project_root = core_root;
        core_classpath
            .output_dirs
            .push(PathBuf::from("/build/core/classes"));

        let mut classpaths = vec![app_classpath, service_classpath, core_classpath];
        let projects = [("app", app), ("service", service), ("core", core)]
            .into_iter()
            .map(|(name, project)| (name.to_string(), project))
            .collect();
        add_transitive_inter_project_dependencies(&mut classpaths, &projects);

        assert!(classpaths[0]
            .dependency_output_dirs
            .contains(&PathBuf::from("/build/core/classes")));
        assert!(!classpaths[0]
            .compile_dependency_output_dirs
            .contains(&PathBuf::from("/build/core/classes")));
    }

    #[test]
    fn api_project_dependencies_export_transitive_compile_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let app_root = temp.path().join("app");
        let service_root = temp.path().join("service");
        let core_root = temp.path().join("core");
        let mut app = GradleProject::new("app".to_string(), app_root.clone());
        app.project_dependencies.insert(
            DependencyConfiguration::Implementation,
            vec!["service".to_string()],
        );
        let mut service = GradleProject::new("service".to_string(), service_root.clone());
        service
            .project_dependencies
            .insert(DependencyConfiguration::Api, vec!["core".to_string()]);
        let core = GradleProject::new("core".to_string(), core_root.clone());

        let mut app_classpath = GradleClasspath::new("app".to_string());
        app_classpath.project_root = app_root;
        let mut service_classpath = GradleClasspath::new("service".to_string());
        service_classpath.project_root = service_root;
        service_classpath
            .output_dirs
            .push(PathBuf::from("/build/service/classes"));
        let mut core_classpath = GradleClasspath::new("core".to_string());
        core_classpath.project_root = core_root;
        core_classpath
            .output_dirs
            .push(PathBuf::from("/build/core/classes"));

        let mut classpaths = vec![app_classpath, service_classpath, core_classpath];
        let projects = [("app", app), ("service", service), ("core", core)]
            .into_iter()
            .map(|(name, project)| (name.to_string(), project))
            .collect();
        add_transitive_inter_project_dependencies(&mut classpaths, &projects);

        assert_eq!(
            classpaths[0].compile_dependency_output_dirs,
            vec![
                PathBuf::from("/build/service/classes"),
                PathBuf::from("/build/core/classes")
            ]
        );
    }

    #[test]
    fn test_test_classpath() {
        let mut classpath = GradleClasspath::new("test".to_string());
        classpath
            .output_dirs
            .push(PathBuf::from("/project/build/classes/main"));
        classpath
            .dependency_jars
            .push(PathBuf::from("/home/.m2/guava.jar"));
        classpath
            .test_output_dirs
            .push(PathBuf::from("/project/build/classes/test"));
        classpath
            .test_dependency_jars
            .push(PathBuf::from("/home/.m2/junit.jar"));

        let test_cp = classpath.test_classpath();
        assert_eq!(test_cp.len(), 4); // 2 main + 2 test
    }

    #[tokio::test]
    async fn test_build_classpath() {
        let mut project = GradleProject::new("test".to_string(), PathBuf::from("/test"));

        // Add source sets
        project.source_sets.push(SourceSet::main(&project.root_dir));
        project.source_sets.push(SourceSet::test(&project.root_dir));

        let builder = GradleClasspathBuilder::new();
        let classpath = builder.build(&project).await.unwrap();

        assert_eq!(classpath.project_name, "test");
        assert!(!classpath.source_dirs.is_empty());
        assert!(!classpath.test_source_dirs.is_empty());
    }

    #[tokio::test]
    async fn conventional_outputs_without_parsed_source_sets() {
        // A project that gets the java plugin from a buildSrc convention
        // plugin has no parsed source sets. Its consumers still list its
        // conventional output, and source scopes map that output back to the
        // project's sources.
        let temp = tempfile::tempdir().unwrap();
        for source_set in ["main", "test"] {
            std::fs::create_dir_all(temp.path().join("src").join(source_set).join("java")).unwrap();
        }
        let project = GradleProject::new("utils".to_string(), temp.path().to_path_buf());

        let classpath = GradleClasspathBuilder::new().build(&project).await.unwrap();

        assert_eq!(
            classpath.output_dirs,
            vec![temp.path().join("build/classes/java/main")]
        );
        assert_eq!(
            classpath.test_output_dirs,
            vec![temp.path().join("build/classes/java/test")]
        );
    }
}
