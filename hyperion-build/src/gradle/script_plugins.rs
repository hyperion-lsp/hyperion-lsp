// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Convention plugins written as build scripts (precompiled script plugins).
//!
//! A build keeps configuration that many projects share in a script such as
//! `buildSrc/src/main/kotlin/demo.java-conventions.gradle.kts`, or in an
//! included build such as `build-logic`. A project applies it with
//! `plugins { id("demo.java-conventions") }`. Gradle turns each script into a
//! plugin whose id is the file name, prefixed by the package a Kotlin script
//! declares.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A convention plugin script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPlugin {
    pub path: PathBuf,
    pub kotlin_dsl: bool,
}

/// Enough for any real `buildSrc`, small enough to keep a stray huge folder
/// from slowing down every refresh.
const MAX_SCRIPT_FILES: usize = 2_000;

/// The script plugins a build can apply, by plugin id: those in `buildSrc`
/// and in the builds it includes. An included build may keep its scripts in
/// one of its own projects, such as `build-logic/conventions`.
pub(crate) fn find_script_plugins<'a>(
    build_root: &Path,
    included_builds: impl IntoIterator<Item = &'a Path>,
) -> HashMap<String, ScriptPlugin> {
    let mut plugin_projects = vec![build_root.join("buildSrc")];
    for included in included_builds {
        plugin_projects.push(included.to_path_buf());
        if let Ok(entries) = std::fs::read_dir(included) {
            plugin_projects.extend(
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.join("src/main").is_dir()),
            );
        }
    }

    let mut plugins = HashMap::new();
    let mut seen_files = 0;
    for project in plugin_projects {
        for (language_dir, kotlin_dsl) in [("src/main/kotlin", true), ("src/main/groovy", false)] {
            let mut pending = vec![project.join(language_dir)];
            while let Some(dir) = pending.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    seen_files += 1;
                    if seen_files > MAX_SCRIPT_FILES {
                        return plugins;
                    }
                    let path = entry.path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if let Some(id) = plugin_id(&path, kotlin_dsl) {
                        plugins
                            .entry(id)
                            .or_insert(ScriptPlugin { path, kotlin_dsl });
                    }
                }
            }
        }
    }
    plugins
}

/// `demo.java-conventions` for `demo.java-conventions.gradle.kts`, or
/// `com.acme.java` for `java.gradle.kts` declaring `package com.acme`.
fn plugin_id(path: &Path, kotlin_dsl: bool) -> Option<String> {
    let file_name = path.file_name()?.to_str()?;
    let suffix = if kotlin_dsl { ".gradle.kts" } else { ".gradle" };
    let name = file_name.strip_suffix(suffix)?;
    if name.is_empty() || (name == "settings") {
        return None;
    }
    if !kotlin_dsl {
        return Some(name.to_string());
    }
    let content = crate::io::read_utf8_file_bounded(path, 64 * 1024).ok()?;
    let package = content
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("package "))
        .map(|package| package.trim().trim_end_matches(';').to_string());
    Some(match package {
        Some(package) if !package.is_empty() => format!("{package}.{name}"),
        _ => name.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn scripts_in_buildsrc_and_in_an_included_builds_project_are_found() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(
            &root.join("buildSrc/src/main/kotlin/demo.java-conventions.gradle.kts"),
            "plugins { java }\n",
        );
        write(
            &root.join("buildSrc/src/main/groovy/legacy.gradle"),
            "apply plugin: 'java'\n",
        );
        write(
            &root.join("build-logic/conventions/src/main/kotlin/library.gradle.kts"),
            "package com.acme\n\nplugins { `java-library` }\n",
        );
        write(
            &root.join("build-logic/settings.gradle.kts"),
            "include(\"conventions\")\n",
        );

        let plugins = find_script_plugins(root, [root.join("build-logic").as_path()]);

        let mut ids: Vec<_> = plugins.keys().cloned().collect();
        ids.sort();
        assert_eq!(ids, ["com.acme.library", "demo.java-conventions", "legacy"]);
        assert!(plugins["demo.java-conventions"].kotlin_dsl);
        assert!(!plugins["legacy"].kotlin_dsl);
    }
}
