// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Virtual source resolution for JDK and dependency frames (DAP `source` request).
//!
//! When a stack frame refers to a class without a local workspace file, we assign
//! a stable `sourceReference > 0` and serve its source on demand from:
//! 1. Attached `-sources.jar` archives next to classpath JARs (Maven & Gradle caches).
//! 2. The active JDK's `lib/src.zip` (JDK 9+ modular layout) or `src.zip` (JDK 8).
//! 3. `javap -c -l -p` bytecode disassembly fallback so every frame is inspectable.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use super::DebugSession;
use crate::types::{Source, SourceArguments, SourceResponseBody};

impl DebugSession {
    /// Allocate or look up a `sourceReference` for a non-workspace class frame.
    pub(super) fn register_virtual_source(
        &mut self,
        class_signature: String,
        file_name: String,
    ) -> Source {
        let source_ref = self
            .virtual_sources
            .allocate(class_signature, file_name.clone());
        Source {
            name: Some(file_name),
            path: None,
            source_reference: Some(source_ref),
        }
    }

    /// Handle DAP `source` request for a previously issued `sourceReference`.
    pub async fn handle_source(
        &mut self,
        args: SourceArguments,
    ) -> Result<SourceResponseBody, String> {
        let source_ref = if args.source_reference != 0 {
            args.source_reference
        } else {
            args.source
                .as_ref()
                .and_then(|s| s.source_reference)
                .unwrap_or(0)
        };
        if source_ref == 0 {
            return Err("missing sourceReference".to_owned());
        }

        let entry = self
            .virtual_sources
            .by_ref
            .get(&source_ref)
            .cloned()
            .ok_or_else(|| format!("unknown sourceReference {source_ref}"))?;

        if let Some((content, mime_type)) = entry.content {
            return Ok(SourceResponseBody { content, mime_type });
        }

        let classpath = self.classpath.clone();
        let jdk_src_zip = self.resolve_jdk_src_zip();
        let class_signature = entry.class_signature.clone();
        let file_name = entry.file_name.clone();

        let (content, mime_type) = tokio::task::spawn_blocking(move || {
            resolve_virtual_source_content(
                &class_signature,
                &file_name,
                classpath.as_deref(),
                jdk_src_zip.as_deref(),
            )
        })
        .await
        .map_err(|e| format!("source lookup task failed: {e}"))?;

        if let Some(cached) = self.virtual_sources.by_ref.get_mut(&source_ref) {
            cached.content = Some((content.clone(), mime_type.clone()));
        }

        Ok(SourceResponseBody { content, mime_type })
    }

    fn resolve_jdk_src_zip(&mut self) -> Option<PathBuf> {
        if self.virtual_sources.jdk_src_zip_searched {
            return self.virtual_sources.jdk_src_zip.clone();
        }
        let found = find_jdk_src_zip();
        self.virtual_sources.jdk_src_zip_searched = true;
        self.virtual_sources.jdk_src_zip.clone_from(&found);
        found
    }
}

fn mime_type_for_file(file_name: &str) -> Option<String> {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let mime = match ext.as_deref() {
        Some("java") => "text/x-java-source",
        Some("kt" | "kts") => "text/x-kotlin",
        Some("scala") => "text/x-scala",
        Some("groovy") => "text/x-groovy",
        _ => "text/plain",
    };
    Some(mime.to_owned())
}

fn package_prefix_from_signature(signature: &str) -> String {
    let inner = signature
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(signature);
    match inner.rfind('/') {
        Some(idx) => inner[..=idx].to_owned(),
        None => String::new(),
    }
}

fn fqn_from_signature(signature: &str) -> String {
    signature
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(signature)
        .replace('/', ".")
}

fn resolve_virtual_source_content(
    class_signature: &str,
    file_name: &str,
    classpath: Option<&str>,
    jdk_src_zip: Option<&Path>,
) -> (String, Option<String>) {
    let package_prefix = package_prefix_from_signature(class_signature);
    let relative_entry = format!("{package_prefix}{file_name}");

    // 1. Search attached `-sources.jar` next to classpath JARs.
    if let Some(cp) = classpath {
        for jar_path in candidate_source_jars(cp) {
            if let Some(source) = read_entry_from_zip(&jar_path, &relative_entry) {
                return (source, mime_type_for_file(file_name));
            }
        }
    }

    // 2. Search JDK `src.zip` (supports both modular `<mod>/java/...` and flat `java/...`).
    if let Some(src_zip) = jdk_src_zip {
        if let Some(source) = read_entry_from_zip(src_zip, &relative_entry) {
            return (source, mime_type_for_file(file_name));
        }
    }

    // 3. Pure-Rust structured bytecode decompiler (zero external process).
    let fqn = fqn_from_signature(class_signature);
    if let Some(decompiled) = decompile_from_classpath(class_signature, classpath) {
        return (decompiled, Some("text/x-java-source".to_owned()));
    }

    // 4. Fallback: `javap -c -l -p` bytecode disassembly (e.g. JDK jrt modules).
    if let Some(disasm) = disassemble_with_javap(&fqn, classpath) {
        return (
            format!(
                "// Bytecode disassembly for {fqn} ({file_name} not found in -sources.jar or JDK src.zip)\n\n{disasm}"
            ),
            Some("text/plain".to_owned()),
        );
    }

    (
        format!(
            "// Source unavailable for {fqn} ({file_name})\n// Attach -sources.jar or install a JDK with lib/src.zip to view original source.\n"
        ),
        Some("text/plain".to_owned()),
    )
}

/// Locate the compiled `.class` bytes on the classpath (directory or JAR) and
/// render a clean Java-like decompilation using `hyperion-bytecode`.
fn decompile_from_classpath(class_signature: &str, classpath: Option<&str>) -> Option<String> {
    let cp = classpath?;
    let internal = class_signature
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(class_signature);
    let rel_class = format!("{internal}.class");

    for entry in std::env::split_paths(cp) {
        if entry.is_dir() {
            let class_path = entry.join(&rel_class);
            if let Ok(bytes) = std::fs::read(&class_path) {
                if let Some(rendered) = hyperion_bytecode::stub::decompile_class_for_debug(&bytes) {
                    return Some(rendered);
                }
            }
        } else if entry
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jar") || e.eq_ignore_ascii_case("zip"))
        {
            if let Some(bytes) = read_bytes_from_zip(&entry, &rel_class) {
                if let Some(rendered) = hyperion_bytecode::stub::decompile_class_for_debug(&bytes) {
                    return Some(rendered);
                }
            }
        }
    }
    None
}

fn read_bytes_from_zip(zip_path: &Path, entry_name: &str) -> Option<Vec<u8>> {
    let file = File::open(zip_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Derive candidate `-sources.jar` paths from a JVM classpath string.
fn candidate_source_jars(classpath: &str) -> Vec<PathBuf> {
    let mut jars = Vec::new();
    for entry in std::env::split_paths(classpath) {
        let Some(ext) = entry.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("jar") {
            continue;
        }
        let Some(stem) = entry.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.ends_with("-sources") {
            if entry.is_file() {
                jars.push(entry);
            }
            continue;
        }
        // Maven layout: `<dir>/<artifact>-<version>-sources.jar`
        if let Some(parent) = entry.parent() {
            let sibling = parent.join(format!("{stem}-sources.jar"));
            if sibling.is_file() {
                jars.push(sibling);
            }
            // Gradle cache layout: `<version>/<hash1>/<artifact>-<version>.jar`
            // with sources at `<version>/<hash2>/<artifact>-<version>-sources.jar`.
            if let Some(version_dir) = parent.parent() {
                let target_name = format!("{stem}-sources.jar");
                if let Ok(entries) = std::fs::read_dir(version_dir) {
                    for hash_dir in entries.flatten() {
                        let candidate = hash_dir.path().join(&target_name);
                        if candidate.is_file() {
                            jars.push(candidate);
                        }
                    }
                }
            }
        }
    }
    jars
}

/// Read `relative_entry` (e.g. `java/util/ArrayList.java`) from a zip/jar archive.
/// Matches either an exact path or a modular JDK path (`<module>/<relative_entry>`).
fn read_entry_from_zip(archive_path: &Path, relative_entry: &str) -> Option<String> {
    let file = File::open(archive_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;

    // Fast path: exact match (Maven/Gradle -sources.jar or JDK 8 src.zip).
    if let Ok(mut entry) = archive.by_name(relative_entry) {
        let mut content = String::new();
        entry.read_to_string(&mut content).ok()?;
        return Some(content);
    }

    // Modular JDK 9+ src.zip path: `<module>/<package>/<File>.java`.
    let suffix = format!("/{relative_entry}");
    let matched_name = (0..archive.len()).find_map(|idx| {
        let entry = archive.by_index(idx).ok()?;
        let name = entry.name().ok()?;
        if name.ends_with(&suffix) {
            Some(name.into_owned())
        } else {
            None
        }
    })?;

    let mut entry = archive.by_name(&matched_name).ok()?;
    let mut content = String::new();
    entry.read_to_string(&mut content).ok()?;
    Some(content)
}

fn find_jdk_src_zip() -> Option<PathBuf> {
    let mut homes = Vec::new();
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        if !java_home.trim().is_empty() {
            homes.push(PathBuf::from(java_home));
        }
    }
    // Check `which java` -> resolve symlinks -> grandparent (`.../bin/java` -> `.../`).
    if let Some(java_bin) = find_on_path("java") {
        let resolved = std::fs::canonicalize(&java_bin).unwrap_or(java_bin);
        if let Some(home) = resolved.parent().and_then(Path::parent) {
            homes.push(home.to_path_buf());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = ProcessCommand::new("/usr/libexec/java_home").output() {
            if output.status.success() {
                let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !raw.is_empty() {
                    homes.push(PathBuf::from(raw));
                }
            }
        }
    }

    for home in homes {
        let lib_src = home.join("lib").join("src.zip");
        if lib_src.is_file() {
            return Some(lib_src);
        }
        let root_src = home.join("src.zip");
        if root_src.is_file() {
            return Some(root_src);
        }
    }
    None
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn disassemble_with_javap(fqn: &str, classpath: Option<&str>) -> Option<String> {
    let mut cmd = ProcessCommand::new("javap");
    cmd.args(["-c", "-l", "-p"]);
    if let Some(cp) = classpath.filter(|c| !c.trim().is_empty()) {
        cmd.arg("-cp").arg(cp);
    }
    cmd.arg(fqn);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_flat_and_modular_entries_from_source_archives() {
        let dir = tempfile::tempdir().unwrap();
        let jar_path = dir.path().join("demo-1.0-sources.jar");
        {
            let file = File::create(&jar_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("com/example/Helper.java", options)
                .unwrap();
            writer
                .write_all(b"package com.example;\nclass Helper {}\n")
                .unwrap();
            writer
                .start_file("java.base/java/util/FakeList.java", options)
                .unwrap();
            writer
                .write_all(b"package java.util;\npublic class FakeList {}\n")
                .unwrap();
            writer.finish().unwrap();
        }

        assert_eq!(
            read_entry_from_zip(&jar_path, "com/example/Helper.java").as_deref(),
            Some("package com.example;\nclass Helper {}\n")
        );
        assert_eq!(
            read_entry_from_zip(&jar_path, "java/util/FakeList.java").as_deref(),
            Some("package java.util;\npublic class FakeList {}\n")
        );
        assert_eq!(
            read_entry_from_zip(&jar_path, "com/example/Missing.java"),
            None
        );
    }

    #[test]
    fn resolves_sibling_sources_jar_from_classpath() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("mylib-2.0.jar");
        let sources_jar = dir.path().join("mylib-2.0-sources.jar");
        File::create(&jar).unwrap();
        {
            let file = File::create(&sources_jar).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("org/acme/Util.java", options).unwrap();
            writer
                .write_all(b"package org.acme;\npublic class Util {}\n")
                .unwrap();
            writer.finish().unwrap();
        }

        let (content, mime) = resolve_virtual_source_content(
            "Lorg/acme/Util;",
            "Util.java",
            Some(&jar.to_string_lossy()),
            None,
        );
        assert!(content.contains("public class Util"));
        assert_eq!(mime.as_deref(), Some("text/x-java-source"));
    }
}
