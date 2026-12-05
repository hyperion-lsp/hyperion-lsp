// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Automatic offline Maven and Gradle classpath & dependency discovery for security scans.
//!
//! Uses `hyperion-build` to inspect `pom.xml`, `build.gradle`, `build.gradle.kts`,
//! and `gradle.lockfile` files under a workspace root, resolving:
//! 1. Compiled dependency `.jar` paths from local caches (`~/.m2/repository`, `~/.gradle/caches`)
//!    so `SecurityScanner` can automatically extract JVM bytecode taint summaries and transitive
//!    sinks without requiring manual `--jar` flags.
//! 2. Direct and transitive Maven coordinates (`group:artifact:version`) with provenance paths
//!    for OSV/CVE vulnerability matching and call-graph reachability analysis.

use hyperion_build::gradle::{GradleParser, GradleResolver};
use hyperion_build::maven::{MavenParser, MavenResolver};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Configuration for automatic offline classpath & dependency discovery.
#[derive(Debug, Clone)]
pub struct ClasspathDiscoveryOptions {
    /// Override Maven local repository directory (defaults to `~/.m2/repository`).
    pub maven_local: Option<PathBuf>,
    /// Override Gradle cache directory (defaults to `~/.gradle/caches`).
    pub gradle_cache: Option<PathBuf>,
    /// Maximum transitive dependency depth (default: 6).
    pub max_depth: usize,
    /// Include test-scoped dependency JARs on the discovered classpath.
    pub include_test_jars: bool,
}

impl Default for ClasspathDiscoveryOptions {
    fn default() -> Self {
        Self {
            maven_local: None,
            gradle_cache: None,
            max_depth: 6,
            include_test_jars: false,
        }
    }
}

/// A resolved JVM dependency discovered from Maven, Gradle, or lockfiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedDependency {
    pub group_id: String,
    pub artifact_id: String,
    pub version: String,
    /// Build file or lockfile that led to this dependency.
    pub build_file: PathBuf,
    /// Resolved local `.jar` file on disk, if present in cache.
    pub jar_path: Option<PathBuf>,
    /// Whether this dependency entered transitively rather than as a direct declaration.
    pub is_transitive: bool,
    /// Shortest known dependency chain (`direct -> ... -> transitive`), when available.
    pub dependency_path: Vec<String>,
}

impl ResolvedDependency {
    /// Canonical `group:artifact:version` coordinate string.
    #[must_use]
    pub fn coordinate(&self) -> String {
        format!("{}:{}:{}", self.group_id, self.artifact_id, self.version)
    }
}

/// Output of automatic workspace classpath and dependency discovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceClasspath {
    /// Deduplicated local `.jar` paths resolved from Maven/Gradle caches.
    pub resolved_jars: Vec<PathBuf>,
    /// Deduplicated direct and transitive dependency coordinates.
    pub dependencies: Vec<ResolvedDependency>,
    /// Number of Maven project directories inspected.
    pub maven_projects: usize,
    /// Number of Gradle project directories inspected.
    pub gradle_projects: usize,
    /// Number of `gradle.lockfile` files parsed.
    pub lockfiles_parsed: usize,
}

impl WorkspaceClasspath {
    /// Return all `(group_id, artifact_id, version)` triples for advisory/OSV lookups.
    #[must_use]
    pub fn coordinates(&self) -> Vec<(String, String, String)> {
        self.dependencies
            .iter()
            .map(|d| (d.group_id.clone(), d.artifact_id.clone(), d.version.clone()))
            .collect()
    }
}

/// Discover Maven/Gradle classpath JARs and direct/transitive dependency coordinates under `root`.
///
/// Operates strictly offline against local `~/.m2/repository` and `~/.gradle/caches`
/// (or custom directories supplied via [`ClasspathDiscoveryOptions`]).
pub async fn discover_workspace_classpath(
    root: &Path,
    options: &ClasspathDiscoveryOptions,
) -> WorkspaceClasspath {
    let mut result = WorkspaceClasspath::default();
    if !root.exists() {
        return result;
    }

    let search_root = if root.is_dir() {
        root.to_path_buf()
    } else {
        match root.parent() {
            Some(p) => p.to_path_buf(),
            None => return result,
        }
    };

    let maven_local = options
        .maven_local
        .clone()
        .unwrap_or_else(default_maven_local_dir);
    let gradle_cache = options
        .gradle_cache
        .clone()
        .unwrap_or_else(default_gradle_cache_dir);

    let maven_resolver = MavenResolver::with_repository(maven_local.clone());
    let gradle_resolver = GradleResolver::with_cache_dirs(gradle_cache, maven_local.clone());

    let mut jar_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dep_map: HashMap<(String, String, String), ResolvedDependency> = HashMap::new();
    let mut maven_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut gradle_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut lockfiles: Vec<PathBuf> = Vec::new();

    for entry in WalkDir::new(&search_root)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| !is_skipped_dir(e.path()))
        .flatten()
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(parent) = path.parent() else {
            continue;
        };
        match name {
            "pom.xml" => {
                maven_dirs.insert(parent.to_path_buf());
            }
            "build.gradle" | "build.gradle.kts" => {
                gradle_dirs.insert(parent.to_path_buf());
            }
            "gradle.lockfile" => {
                lockfiles.push(path.to_path_buf());
            }
            _ => {}
        }
    }

    // 1. Resolve Maven projects (including parent POMs, BOMs, profiles, and transitive JARs).
    for maven_dir in &maven_dirs {
        let Ok(mut project) = MavenParser::parse_project(maven_dir).await else {
            continue;
        };
        result.maven_projects += 1;
        let _ = maven_resolver.resolve_parent_pom(&mut project).await;
        let _ = maven_resolver.resolve_bom_imports(&mut project).await;
        let activation_ctx =
            hyperion_build::maven::activation::ProfileActivationContext::new(maven_dir.clone());
        let _ = maven_resolver
            .activate_profiles(&mut project, &activation_ctx)
            .await;
        let _ = maven_resolver.finalize_project_dependencies(&mut project);

        let pom_path = maven_dir.join("pom.xml");
        let mut direct_coords: HashSet<(String, String)> = HashSet::new();
        for dep in &project.dependencies {
            if let Some(version) = dep.version.as_deref() {
                let v = version.trim();
                if !v.is_empty() && !v.starts_with("${") {
                    direct_coords.insert((dep.group_id.clone(), dep.artifact_id.clone()));
                    upsert_dependency(
                        &mut dep_map,
                        ResolvedDependency {
                            group_id: dep.group_id.clone(),
                            artifact_id: dep.artifact_id.clone(),
                            version: v.to_string(),
                            build_file: pom_path.clone(),
                            jar_path: None,
                            is_transitive: false,
                            dependency_path: vec![format!(
                                "{}:{}:{v}",
                                dep.group_id, dep.artifact_id
                            )],
                        },
                    );
                }
            }
        }

        let report = maven_resolver
            .resolve_dependencies_with_report(&project, options.max_depth)
            .await;
        let selected_jars = if options.include_test_jars {
            &report.resolved_jars
        } else if !report.main_jars.is_empty() {
            &report.main_jars
        } else {
            &report.resolved_jars
        };

        for jar in selected_jars {
            if jar.is_file() {
                jar_set.insert(jar.clone());
            }
            if let Some((g, a, v)) = infer_maven_coords_from_jar_path(jar, &maven_local) {
                let is_direct = direct_coords.contains(&(g.clone(), a.clone()));
                upsert_dependency(
                    &mut dep_map,
                    ResolvedDependency {
                        group_id: g.clone(),
                        artifact_id: a.clone(),
                        version: v.clone(),
                        build_file: pom_path.clone(),
                        jar_path: Some(jar.clone()),
                        is_transitive: !is_direct,
                        dependency_path: vec![format!("{g}:{a}:{v}")],
                    },
                );
            }
        }
    }

    // 2. Resolve Gradle projects (including subprojects, BOMs, and transitive dependency graph).
    for gradle_dir in &gradle_dirs {
        let Ok(project) = GradleParser::parse_project(gradle_dir).await else {
            continue;
        };
        result.gradle_projects += 1;

        let build_file = if gradle_dir.join("build.gradle.kts").is_file() {
            gradle_dir.join("build.gradle.kts")
        } else {
            gradle_dir.join("build.gradle")
        };

        let mut direct_coords: HashSet<(String, String)> = HashSet::new();
        for dep in &project.dependencies {
            if dep.is_platform {
                continue;
            }
            if let Some(version) = dep.version.as_deref() {
                let v = version.trim();
                if !v.is_empty() && !v.starts_with('$') {
                    direct_coords.insert((dep.group.clone(), dep.artifact.clone()));
                    upsert_dependency(
                        &mut dep_map,
                        ResolvedDependency {
                            group_id: dep.group.clone(),
                            artifact_id: dep.artifact.clone(),
                            version: v.to_string(),
                            build_file: build_file.clone(),
                            jar_path: None,
                            is_transitive: false,
                            dependency_path: vec![format!("{}:{}:{v}", dep.group, dep.artifact)],
                        },
                    );
                }
            }
        }

        if let Ok(report) = gradle_resolver
            .resolve_dependencies_with_report(&project, options.max_depth)
            .await
        {
            let selected_jars = if options.include_test_jars {
                &report.jar_paths
            } else if !report.main_jars.is_empty() {
                &report.main_jars
            } else {
                &report.jar_paths
            };

            let mut jar_by_coord: HashMap<String, PathBuf> = HashMap::new();
            for (art, jar) in &report.resolved_artifacts {
                if let Some(ver) = &art.version {
                    jar_by_coord
                        .insert(format!("{}:{}:{ver}", art.group, art.artifact), jar.clone());
                }
            }

            for jar in selected_jars {
                if jar.is_file() {
                    jar_set.insert(jar.clone());
                }
            }

            for (art, jar) in &report.resolved_artifacts {
                if let Some(ver) = &art.version {
                    let coord = format!("{}:{}:{ver}", art.group, art.artifact);
                    let path_chain = report
                        .explain_path(&coord)
                        .unwrap_or_else(|| vec![coord.clone()]);
                    let is_transitive = path_chain.len() > 1
                        && !direct_coords.contains(&(art.group.clone(), art.artifact.clone()));
                    upsert_dependency(
                        &mut dep_map,
                        ResolvedDependency {
                            group_id: art.group.clone(),
                            artifact_id: art.artifact.clone(),
                            version: ver.clone(),
                            build_file: build_file.clone(),
                            jar_path: Some(jar.clone()),
                            is_transitive,
                            dependency_path: path_chain,
                        },
                    );
                }
            }

            for edge in &report.dependency_edges {
                if let Some((g, a, v)) = parse_gav(&edge.to) {
                    let path_chain = report
                        .explain_path(&edge.to)
                        .unwrap_or_else(|| vec![edge.to.clone()]);
                    let is_transitive = path_chain.len() > 1
                        && !direct_coords.contains(&(g.to_string(), a.to_string()));
                    upsert_dependency(
                        &mut dep_map,
                        ResolvedDependency {
                            group_id: g.to_string(),
                            artifact_id: a.to_string(),
                            version: v.to_string(),
                            build_file: build_file.clone(),
                            jar_path: jar_by_coord.get(&edge.to).cloned(),
                            is_transitive,
                            dependency_path: path_chain,
                        },
                    );
                }
            }
        }
    }

    // 3. Parse gradle.lockfile files for pinned direct + transitive coordinates.
    for lockfile in &lockfiles {
        if let Ok(content) = std::fs::read_to_string(lockfile) {
            result.lockfiles_parsed += 1;
            for dep in parse_gradle_lockfile(lockfile, &content) {
                upsert_dependency(&mut dep_map, dep);
            }
        }
    }

    result.resolved_jars = jar_set.into_iter().collect();
    let mut deps: Vec<ResolvedDependency> = dep_map.into_values().collect();
    deps.sort_by(|a, b| {
        (&a.group_id, &a.artifact_id, &a.version).cmp(&(&b.group_id, &b.artifact_id, &b.version))
    });
    result.dependencies = deps;
    result
}

/// Parse a `gradle.lockfile` into [`ResolvedDependency`] entries.
#[must_use]
pub fn parse_gradle_lockfile(lockfile_path: &Path, content: &str) -> Vec<ResolvedDependency> {
    let mut deps = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("empty=") {
            continue;
        }
        let coord = trimmed.split('=').next().unwrap_or("").trim();
        if let Some((g, a, v)) = parse_gav(coord) {
            deps.push(ResolvedDependency {
                group_id: g.to_string(),
                artifact_id: a.to_string(),
                version: v.to_string(),
                build_file: lockfile_path.to_path_buf(),
                jar_path: None,
                is_transitive: true,
                dependency_path: vec![format!("{g}:{a}:{v}")],
            });
        }
    }
    deps
}

fn upsert_dependency(
    map: &mut HashMap<(String, String, String), ResolvedDependency>,
    incoming: ResolvedDependency,
) {
    let key = (
        incoming.group_id.clone(),
        incoming.artifact_id.clone(),
        incoming.version.clone(),
    );
    match map.get_mut(&key) {
        Some(existing) => {
            if existing.jar_path.is_none() && incoming.jar_path.is_some() {
                existing.jar_path = incoming.jar_path;
            }
            // Prefer direct declaration over transitive, and prefer richer provenance paths.
            if existing.is_transitive && !incoming.is_transitive {
                existing.is_transitive = false;
                existing.build_file = incoming.build_file;
            }
            if incoming.dependency_path.len() > existing.dependency_path.len() {
                existing.dependency_path = incoming.dependency_path;
            }
        }
        None => {
            map.insert(key, incoming);
        }
    }
}

/// Infer `(groupId, artifactId, version)` from a standard Maven repository JAR path:
/// `<repo>/<group/segments>/<artifact>/<version>/<artifact>-<version>.jar`.
#[must_use]
pub fn infer_maven_coords_from_jar_path(
    jar_path: &Path,
    maven_local: &Path,
) -> Option<(String, String, String)> {
    let rel = jar_path.strip_prefix(maven_local).ok()?;
    let comps: Vec<&str> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    // Need at least: group_seg / artifact / version / file.jar
    if comps.len() < 4 {
        return None;
    }
    let version = comps[comps.len() - 2];
    let artifact = comps[comps.len() - 3];
    let group_segments = &comps[..comps.len() - 3];
    if group_segments.is_empty() || artifact.is_empty() || version.is_empty() {
        return None;
    }
    Some((
        group_segments.join("."),
        artifact.to_string(),
        version.to_string(),
    ))
}

fn parse_gav(raw: &str) -> Option<(&str, &str, &str)> {
    let mut parts = raw.trim().split(':');
    let g = parts.next()?.trim();
    let a = parts.next()?.trim();
    let v = parts.next()?.trim();
    if g.is_empty() || a.is_empty() || v.is_empty() {
        return None;
    }
    Some((g, a, v))
}

fn default_maven_local_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".m2").join("repository")
}

fn default_gradle_cache_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".gradle").join("caches")
}

fn is_skipped_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                ".git" | "target" | "build" | "node_modules" | ".gradle" | ".idea" | "out"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gradle_lockfile_coordinates() {
        let content = "\
# This is a Gradle generated file for dependency locking.
org.yaml:snakeyaml:1.33=compileClasspath,runtimeClasspath
org.apache.commons:commons-text:1.9=runtimeClasspath
empty=annotationProcessor
";
        let deps = parse_gradle_lockfile(Path::new("gradle.lockfile"), content);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].coordinate(), "org.yaml:snakeyaml:1.33");
        assert_eq!(deps[1].coordinate(), "org.apache.commons:commons-text:1.9");
    }

    #[test]
    fn infers_maven_coordinates_from_m2_jar_path() {
        let repo = Path::new("/home/dev/.m2/repository");
        let jar = Path::new(
            "/home/dev/.m2/repository/org/apache/commons/commons-text/1.9/commons-text-1.9.jar",
        );
        assert_eq!(
            infer_maven_coords_from_jar_path(jar, repo),
            Some((
                "org.apache.commons".to_string(),
                "commons-text".to_string(),
                "1.9".to_string()
            ))
        );
    }
}
