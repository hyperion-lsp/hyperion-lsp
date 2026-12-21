// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Hot Code Replace (`VirtualMachine.RedefineClasses`).
//!
//! Redefines already-loaded classes in a live debuggee JVM from updated
//! `.class` files or base64-encoded bytecode, invalidates cached metadata and
//! line tables for the redefined classes, and rebinds breakpoints to the new
//! line numbers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use hyperion_jdwp::commands::Command;
use hyperion_jdwp::error::JdwpError;
use hyperion_jdwp::replies::{self, VmCapabilities};

use super::presentation::jni_sig_to_display;
use super::DebugSession;
use crate::types::{RedefineClassInput, RedefineClassesArguments, RedefineClassesResponseBody};

static HCR_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

impl DebugSession {
    /// Query and cache `VirtualMachine.CapabilitiesNew` from the debuggee.
    pub(super) async fn vm_capabilities(&mut self) -> Result<VmCapabilities, String> {
        if let Some(caps) = self.vm_capabilities {
            return Ok(caps);
        }
        let reply = self
            .conn()?
            .send_command(Command::vm_capabilities_new())
            .await
            .map_err(|e| format!("failed to query VM capabilities: {e}"))?;
        let mut data = reply.data;
        let caps = replies::parse_vm_capabilities_new(&mut data)
            .map_err(|e| format!("failed to decode VM capabilities: {e}"))?;
        self.vm_capabilities = Some(caps);
        Ok(caps)
    }

    /// Handle a DAP `redefineClasses` / `hotCodeReplace` request.
    ///
    /// Supports three input modes:
    /// 1. Explicit `classes` / `classFiles` (bytecode or `.class` paths).
    /// 2. `sourceFiles` (`.java` / `.kt` files): compiled with `javac -g` / `kotlinc`
    ///    against the session classpath into a temporary directory, then every
    ///    emitted `.class` (including inner/lambda classes) is redefined live.
    /// 3. Empty arguments (`{}`): automatically discovers `.class` files (or
    ///    `.java`/`.kt` source files) modified since session start or the last
    ///    Hot Code Replace, compiles any modified sources, and redefines them.
    pub async fn handle_redefine_classes(
        &mut self,
        args: RedefineClassesArguments,
    ) -> Result<RedefineClassesResponseBody, String> {
        let mut inputs = args.classes;
        for path in args.class_files {
            inputs.push(RedefineClassInput {
                class_name: None,
                class_file_path: Some(path),
                bytecode_base64: None,
            });
        }

        let effective_classpath = self.effective_hcr_classpath(args.classpath.as_deref());
        let mut temp_dirs: Vec<TempDirGuard> = Vec::new();

        // Separate any `.class` files accidentally passed in `source_files`.
        let mut source_paths: Vec<PathBuf> = Vec::new();
        for raw in args.source_files {
            let path = PathBuf::from(&raw);
            if path.extension().and_then(|e| e.to_str()) == Some("class") {
                inputs.push(RedefineClassInput {
                    class_name: None,
                    class_file_path: Some(raw),
                    bytecode_base64: None,
                });
            } else {
                source_paths.push(path);
            }
        }

        // Zero-arg auto-discovery: find modified `.class` files first, or else
        // modified `.java`/`.kt` sources since session start / last HCR.
        if inputs.is_empty() && source_paths.is_empty() {
            let modified_classes =
                self.discover_modified_class_files(effective_classpath.as_deref());
            if modified_classes.is_empty() {
                source_paths = self.discover_modified_source_files();
            } else {
                for path in modified_classes {
                    inputs.push(RedefineClassInput {
                        class_name: None,
                        class_file_path: Some(path.to_string_lossy().into_owned()),
                        bytecode_base64: None,
                    });
                }
            }
        }

        if !source_paths.is_empty() {
            let (guard, compiled_classes) =
                compile_sources_for_hcr(&source_paths, effective_classpath.as_deref()).await?;
            temp_dirs.push(guard);
            for path in compiled_classes {
                inputs.push(RedefineClassInput {
                    class_name: None,
                    class_file_path: Some(path.to_string_lossy().into_owned()),
                    bytecode_base64: None,
                });
            }
        }

        if inputs.is_empty() {
            return Ok(RedefineClassesResponseBody {
                changed_classes: Vec::new(),
                not_loaded_classes: Vec::new(),
                message: Some("No modified classes or sources found since last reload".to_owned()),
            });
        }

        let caps = self.vm_capabilities().await?;
        if !caps.can_redefine_classes {
            return Err(
                "target JVM does not support class redefinition (canRedefineClasses=false)".into(),
            );
        }

        let id_sizes = *self.id_sizes()?;
        let mut to_redefine: Vec<(u64, u8, String, Vec<u8>)> = Vec::new();
        let mut not_loaded_classes: Vec<String> = Vec::new();

        for input in inputs {
            let bytecode = load_class_bytes(&input)?;
            let signature = match input.class_name.as_deref() {
                Some(name) if !name.trim().is_empty() => normalize_class_signature(name),
                _ => {
                    let internal = parse_class_file_internal_name(&bytecode)?;
                    format!("L{internal};")
                }
            };
            let display = jni_sig_to_display(&signature);

            let reply = self
                .conn()?
                .send_command(Command::vm_classes_by_signature(&signature))
                .await
                .map_err(|e| format!("failed to look up loaded class {display}: {e}"))?;
            let mut data = reply.data;
            let loaded = replies::parse_classes_by_signature(&mut data, &id_sizes)
                .map_err(|e| format!("failed to decode classes for {display}: {e}"))?;

            let prepared: Vec<_> = loaded.into_iter().filter(|c| c.status & 2 != 0).collect();
            if prepared.is_empty() {
                not_loaded_classes.push(display);
                continue;
            }
            for class in prepared {
                self.types
                    .by_signature
                    .insert(signature.clone(), class.type_id);
                self.types
                    .signature_by_id
                    .insert(class.type_id, signature.clone());
                to_redefine.push((
                    class.type_id,
                    class.ref_type_tag,
                    display.clone(),
                    bytecode.clone(),
                ));
            }
        }

        drop(temp_dirs);

        if to_redefine.is_empty() {
            let message = if not_loaded_classes.is_empty() {
                Some("No loaded classes matched".to_owned())
            } else {
                Some(format!(
                    "Class(es) not yet loaded in JVM: {}",
                    not_loaded_classes.join(", ")
                ))
            };
            return Ok(RedefineClassesResponseBody {
                changed_classes: Vec::new(),
                not_loaded_classes,
                message,
            });
        }

        let wire_pairs: Vec<(u64, &[u8])> = to_redefine
            .iter()
            .map(|(type_id, _, _, bytes)| (*type_id, bytes.as_slice()))
            .collect();
        self.conn()?
            .send_command(Command::vm_redefine_classes(&wire_pairs, &id_sizes))
            .await
            .map_err(format_redefine_error)?;

        let mut changed_classes = Vec::with_capacity(to_redefine.len());
        let mut redefined_ids = Vec::with_capacity(to_redefine.len());
        for (class_id, ref_type_tag, display, _) in to_redefine {
            self.invalidate_class_metadata(class_id);
            redefined_ids.push((class_id, ref_type_tag));
            if !changed_classes.contains(&display) {
                changed_classes.push(display);
            }
        }
        self.variables.cached.clear();
        self.last_hcr_at = SystemTime::now();

        let bp_events = self.rebind_classes_after_redefine(&redefined_ids).await;
        self.pending_breakpoint_events.extend(bp_events);

        let obsolete_active_frame = self
            .variables
            .scopes
            .values()
            .any(|scope| redefined_ids.iter().any(|(cid, _)| *cid == scope.class_id));
        let suffix = if obsolete_active_frame && caps.can_pop_frames {
            " (paused frame is stale: use restartFrame)"
        } else {
            ""
        };

        let message = Some(format!(
            "Hot Code Replace: reloaded {} class{}: {}{}",
            changed_classes.len(),
            if changed_classes.len() == 1 { "" } else { "es" },
            changed_classes.join(", "),
            suffix
        ));
        Ok(RedefineClassesResponseBody {
            changed_classes,
            not_loaded_classes,
            message,
        })
    }

    fn effective_hcr_classpath(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(cp) = explicit.filter(|s| !s.trim().is_empty()) {
            return Some(cp.to_owned());
        }
        if let Some(cp) = self.classpath.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(cp.to_owned());
        }
        let root = self.project_root.as_deref()?;
        let sep = if cfg!(windows) { ";" } else { ":" };
        let candidates = discover_output_dirs(root);
        if candidates.is_empty() {
            None
        } else {
            Some(
                candidates
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(sep),
            )
        }
    }

    fn discover_modified_class_files(&self, classpath: Option<&str>) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(cp) = classpath {
            for entry in std::env::split_paths(cp) {
                if entry.is_dir() && !dirs.contains(&entry) {
                    dirs.push(entry);
                }
            }
        }
        if let Some(root) = self.project_root.as_deref() {
            for dir in discover_output_dirs(root) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        let mut modified = Vec::new();
        for dir in dirs {
            collect_modified_files(&dir, &["class"], self.last_hcr_at, &mut modified, 0);
        }
        modified.sort();
        modified.dedup();
        modified
    }

    fn discover_modified_source_files(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for r in &self.source_roots {
            if r.is_dir() && !roots.contains(r) {
                roots.push(r.clone());
            }
        }
        if let Some(root) = self.project_root.as_deref() {
            let root_buf = root.to_path_buf();
            if root_buf.is_dir() && !roots.contains(&root_buf) {
                roots.push(root_buf);
            }
        }
        let mut modified = Vec::new();
        for root in roots {
            collect_modified_files(&root, &["java", "kt"], self.last_hcr_at, &mut modified, 0);
        }
        modified.sort();
        modified.dedup();
        modified
    }

    fn invalidate_class_metadata(&mut self, class_id: u64) {
        self.types.methods.remove(&class_id);
        self.types.fields.remove(&class_id);
        self.types.supertypes.remove(&class_id);
        self.types.source_files.remove(&class_id);
        self.types
            .line_tables
            .retain(|&(cid, _), _| cid != class_id);
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create() -> Result<Self, String> {
        let id = HCR_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hyperion-dap-hcr-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create HCR temp directory: {e}"))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn discover_output_dirs(root: &Path) -> Vec<PathBuf> {
    const REL_DIRS: &[&str] = &[
        "target/classes",
        "target/test-classes",
        "build/classes/java/main",
        "build/classes/java/test",
        "build/classes/kotlin/main",
        "build/classes/kotlin/test",
        "out/production",
        "out",
        "bin",
    ];
    let mut dirs: Vec<PathBuf> = REL_DIRS
        .iter()
        .map(|rel| root.join(rel))
        .filter(|p| p.is_dir())
        .collect();
    // Single-level multi-module projects (e.g. `app/build/classes/java/main`).
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let sub = entry.path();
            if !sub.is_dir() {
                continue;
            }
            if let Some(name) = sub.file_name().and_then(|n| n.to_str()) {
                if name.starts_with('.') || matches!(name, "target" | "build" | "node_modules") {
                    continue;
                }
            }
            for rel in REL_DIRS {
                let candidate = sub.join(rel);
                if candidate.is_dir() && !dirs.contains(&candidate) {
                    dirs.push(candidate);
                }
            }
        }
    }
    dirs
}

fn collect_modified_files(
    dir: &Path,
    exts: &[&str],
    since: SystemTime,
    out: &mut Vec<PathBuf>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let skip = name.starts_with('.')
                    || (exts != ["class"]
                        && matches!(name, "target" | "build" | "node_modules" | "out" | "bin"));
                if skip {
                    continue;
                }
            }
            collect_modified_files(&path, exts, since, out, depth + 1);
        } else if meta.is_file() {
            let matches_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.contains(&e));
            if matches_ext && meta.modified().is_ok_and(|mtime| mtime > since) {
                out.push(path);
            }
        }
    }
}

fn collect_all_class_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_all_class_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("class") {
            out.push(path);
        }
    }
}

fn find_tool(name: &str) -> PathBuf {
    if let Some(java_home) = std::env::var_os("JAVA_HOME") {
        let candidate = PathBuf::from(java_home).join("bin").join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

/// Starts building a compiler command that runs in `out_dir`, the temporary
/// directory of one Hot Code Replace, and not in the adapter's working
/// directory (see [`hyperion_layout::absolute_path`]).
fn compiler_command(program: PathBuf, out_dir: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.current_dir(out_dir);
    command
}

async fn compile_sources_for_hcr(
    sources: &[PathBuf],
    classpath: Option<&str>,
) -> Result<(TempDirGuard, Vec<PathBuf>), String> {
    compile_sources_with_processor_path(sources, classpath, None).await
}

async fn compile_sources_with_processor_path(
    sources: &[PathBuf],
    classpath: Option<&str>,
    processor_path: Option<&Path>,
) -> Result<(TempDirGuard, Vec<PathBuf>), String> {
    let sources: Vec<PathBuf> = sources
        .iter()
        .map(|source| hyperion_layout::absolute_path(source))
        .collect();
    let classpath = classpath
        .filter(|s| !s.trim().is_empty())
        .map(|cp| hyperion_layout::absolute_class_path(cp.as_ref()));
    let java_files: Vec<&PathBuf> = sources
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("java"))
        .collect();
    let kotlin_files: Vec<&PathBuf> = sources
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("kt"))
        .collect();

    let guard = TempDirGuard::create()?;
    let out_dir = guard.0.clone();

    if !java_files.is_empty() {
        let mut cmd = compiler_command(find_tool("javac"), &out_dir);
        cmd.arg(hyperion_layout::javac_temp_dir_arg(&out_dir));
        if let Some(path) = processor_path {
            cmd.arg("-processorpath")
                .arg(hyperion_layout::absolute_path(path));
        }
        cmd.arg("-g").arg("-d").arg(&out_dir);
        if let Some(cp) = &classpath {
            cmd.arg("-cp").arg(cp);
        }
        for file in &java_files {
            cmd.arg(file);
        }
        let output = cmd
            .output()
            .await
            .map_err(|e| format!("Hot Code Replace failed to run javac: {e}"))?;
        if !output.status.success() {
            let stderr = hyperion_layout::compiler_output(&output.stderr)
                .trim()
                .to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(format!("Hot Code Replace compilation failed:\n{detail}"));
        }
    }

    if !kotlin_files.is_empty() {
        let mut cmd = compiler_command(PathBuf::from("kotlinc"), &out_dir);
        cmd.arg("-d").arg(&out_dir);
        if let Some(cp) = &classpath {
            cmd.arg("-cp").arg(cp);
        }
        for file in &kotlin_files {
            cmd.arg(file);
        }
        let output = cmd
            .output()
            .await
            .map_err(|e| format!("Hot Code Replace failed to run kotlinc: {e}"))?;
        if !output.status.success() {
            let stderr = hyperion_layout::compiler_output(&output.stderr)
                .trim()
                .to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(format!(
                "Hot Code Replace Kotlin compilation failed:\n{detail}"
            ));
        }
    }

    let mut classes = Vec::new();
    collect_all_class_files(&out_dir, &mut classes);
    classes.sort();
    Ok((guard, classes))
}

fn load_class_bytes(input: &RedefineClassInput) -> Result<Vec<u8>, String> {
    if let Some(b64) = input.bytecode_base64.as_deref() {
        return decode_base64(b64);
    }
    if let Some(path) = input.class_file_path.as_deref() {
        return std::fs::read(path).map_err(|e| format!("failed to read class file '{path}': {e}"));
    }
    Err("each redefineClasses entry must provide classFilePath or bytecodeBase64".to_owned())
}

fn format_redefine_error(error: JdwpError) -> String {
    match error {
        JdwpError::Protocol(hyperion_jdwp::error::JdwpErrorCode(code)) => {
            let detail = match code {
                60 => "invalid class file format",
                61 => "circular class definition",
                62 => "new bytecode failed JVM verification",
                63 => "adding methods is not supported by this JVM",
                64 => "adding or removing fields (schema change) is not supported by this JVM",
                66 => "changing class hierarchy is not supported by this JVM",
                67 => "deleting methods is not supported by this JVM",
                68 => "unsupported class file version",
                69 => "class name in bytecode does not match the loaded class",
                70 => "changing class modifiers is not supported by this JVM",
                71 => "changing method modifiers is not supported by this JVM",
                99 => "RedefineClasses is not implemented by this JVM",
                _ => return format!("Hot Code Replace failed (JDWP error {code})"),
            };
            format!("Hot Code Replace failed: {detail} (JDWP error {code})")
        }
        other => format!("Hot Code Replace failed: {other}"),
    }
}

/// Normalize a class name (`com.example.Foo`, `com/example/Foo`, or
/// `Lcom/example/Foo;`) into a JNI signature (`Lcom/example/Foo;`).
pub(crate) fn normalize_class_signature(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.starts_with('L') && trimmed.ends_with(';') {
        return trimmed.replace('.', "/");
    }
    format!("L{};", trimmed.replace('.', "/"))
}

/// Parse the JVM internal name (`com/example/Foo`) of `this_class` directly
/// from a `.class` file's constant pool header.
pub(crate) fn parse_class_file_internal_name(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() < 10 || &bytes[..4] != b"\xCA\xFE\xBA\xBE" {
        return Err("invalid .class file: missing 0xCAFEBABE magic header".to_owned());
    }
    let cp_count = read_u16(bytes, 8)? as usize;
    if cp_count == 0 {
        return Err("invalid .class file: empty constant pool".to_owned());
    }

    let mut utf8s: Vec<Option<String>> = vec![None; cp_count];
    let mut class_name_indices: Vec<Option<u16>> = vec![None; cp_count];

    let mut pos = 10usize;
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = *bytes
            .get(pos)
            .ok_or("truncated constant pool in .class file")?;
        pos += 1;
        match tag {
            1 => {
                // CONSTANT_Utf8
                let len = read_u16(bytes, pos)? as usize;
                pos += 2;
                let slice = bytes
                    .get(pos..pos + len)
                    .ok_or("truncated Utf8 entry in .class file")?;
                utf8s[idx] = Some(String::from_utf8_lossy(slice).into_owned());
                pos += len;
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                // Integer, Float, Fieldref, Methodref, InterfaceMethodref, NameAndType, Dynamic, InvokeDynamic
                pos += 4;
            }
            5 | 6 => {
                // Long, Double take two constant pool slots
                pos += 8;
                idx += 1;
            }
            7 => {
                // CONSTANT_Class
                let name_index = read_u16(bytes, pos)?;
                class_name_indices[idx] = Some(name_index);
                pos += 2;
            }
            8 | 16 | 19 | 20 => {
                // String, MethodType, Module, Package
                pos += 2;
            }
            15 => {
                // MethodHandle
                pos += 3;
            }
            other => {
                return Err(format!(
                    "unsupported constant pool tag {other} in .class file"
                ));
            }
        }
        idx += 1;
    }

    // access_flags (u2), this_class (u2)
    let this_class_index = read_u16(bytes, pos + 2)? as usize;
    let name_index = class_name_indices
        .get(this_class_index)
        .and_then(|v| *v)
        .ok_or("invalid this_class index in .class file")? as usize;
    utf8s
        .get(name_index)
        .and_then(Clone::clone)
        .ok_or_else(|| "invalid this_class Utf8 entry in .class file".to_owned())
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or("unexpected end of .class file")?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

/// Standard RFC 4648 base64 decoder (ignores ASCII whitespace).
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !filtered.len().is_multiple_of(4) {
        return Err("invalid base64 bytecode length".to_owned());
    }
    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    for chunk in filtered.as_chunks::<4>().0 {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = b64_val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = b64_val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding".to_owned());
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 character '{}'", byte as char)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Source of an annotation processor that makes `javac` crash: its task
    /// listener throws, which `javac` reports as "An exception has occurred
    /// in the compiler" (exit code 4).
    const CRASHING_PROCESSOR: &str = r#"
import javax.annotation.processing.*;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import java.util.Set;
import com.sun.source.util.*;

@SupportedAnnotationTypes("*")
public class Boom extends AbstractProcessor {
    @Override public SourceVersion getSupportedSourceVersion() { return SourceVersion.latest(); }
    @Override public synchronized void init(ProcessingEnvironment env) {
        super.init(env);
        JavacTask.instance(env).addTaskListener(new TaskListener() {
            @Override public void finished(TaskEvent event) {
                if (event.getKind() == TaskEvent.Kind.ANALYZE) {
                    throw new IllegalStateException("listener blew up");
                }
            }
        });
    }
    @Override public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment round) {
        return false;
    }
}
"#;

    /// Compiles [`CRASHING_PROCESSOR`] into `dir` and registers it as a
    /// service on the annotation processor path.
    fn crashing_processor_path(dir: &Path) -> PathBuf {
        let source = dir.join("Boom.java");
        fs::write(&source, CRASHING_PROCESSOR).expect("write processor");
        let compiled = std::process::Command::new("javac")
            .arg("-proc:none")
            .arg("-d")
            .arg(dir)
            .arg(&source)
            .output()
            .expect("javac");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let services = dir.join("META-INF").join("services");
        fs::create_dir_all(&services).expect("mkdir services");
        fs::write(
            services.join("javax.annotation.processing.Processor"),
            "Boom\n",
        )
        .expect("register processor");
        dir.to_path_buf()
    }

    /// The `javac.<timestamp>.args` files in `dir`. A crashing `javac` writes
    /// one into its working directory.
    fn javac_crash_dumps(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("javac.") && name.ends_with(".args")
            })
            .collect()
    }

    /// Auto reload compiles on every save while debugging. The adapter's
    /// working directory is the user's project, so a crashing `javac` used to
    /// leave a `javac.<timestamp>.args` file there each time.
    #[tokio::test]
    async fn a_crashing_hot_code_replace_compile_leaves_no_dump_in_the_working_directory() {
        if !std::process::Command::new("javac")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let processor = dir.path().join("processor");
        fs::create_dir_all(&processor).expect("mkdir processor");
        let source = dir.path().join("A.java");
        fs::write(&source, "class A {}\n").expect("write source");
        let processor_path = crashing_processor_path(&processor);
        let adapter_dir = std::env::current_dir().expect("working directory");
        let dumps_before = javac_crash_dumps(&adapter_dir);

        let result =
            compile_sources_with_processor_path(&[source], None, Some(&processor_path)).await;

        let littered: Vec<PathBuf> = javac_crash_dumps(&adapter_dir)
            .into_iter()
            .filter(|dump| !dumps_before.contains(dump))
            .collect();
        for dump in &littered {
            let _ = fs::remove_file(dump);
        }
        let error = result.err().expect("the processor crashes javac");
        assert!(error.contains("listener blew up"), "{error}");
        assert!(
            !error.contains(".args"),
            "the output points at a dump that is removed with the run: {error}"
        );
        assert_eq!(littered, Vec::<PathBuf>::new());
    }

    /// A class path entry relative to the adapter's working directory keeps
    /// its meaning when the compiler runs in another directory.
    #[tokio::test]
    async fn hot_code_replace_resolves_a_relative_class_path_against_the_working_directory() {
        if !std::process::Command::new("javac")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let adapter_dir = std::env::current_dir().expect("working directory");
        let dir = tempfile::tempdir_in(&adapter_dir).expect("tempdir");
        let library = dir.path().join("library");
        fs::create_dir_all(&library).expect("mkdir library");
        let dependency = dir.path().join("Dependency.java");
        fs::write(&dependency, "public class Dependency {}\n").expect("write dependency");
        let compiled = std::process::Command::new("javac")
            .arg("-d")
            .arg(&library)
            .arg(&dependency)
            .output()
            .expect("javac");
        assert!(compiled.status.success());
        let source = dir.path().join("User.java");
        fs::write(&source, "class User { Dependency dependency; }\n").expect("write source");
        let relative_library = library
            .strip_prefix(&adapter_dir)
            .expect("the library is below the working directory");
        let relative_source = source
            .strip_prefix(&adapter_dir)
            .expect("the source is below the working directory")
            .to_path_buf();

        let (_guard, classes) =
            compile_sources_for_hcr(&[relative_source], relative_library.to_str())
                .await
                .expect("the relative class path and source resolve");

        assert_eq!(classes.len(), 1);
        assert!(classes[0].ends_with("User.class"), "{classes:?}");
    }

    #[test]
    fn normalizes_dotted_slashed_and_jni_class_names() {
        assert_eq!(
            normalize_class_signature("com.example.App"),
            "Lcom/example/App;"
        );
        assert_eq!(
            normalize_class_signature("com/example/App"),
            "Lcom/example/App;"
        );
        assert_eq!(
            normalize_class_signature("Lcom/example/App;"),
            "Lcom/example/App;"
        );
    }

    #[test]
    fn parses_this_class_name_with_two_slot_cp_entry() {
        let mut class_bytes = Vec::new();
        class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        class_bytes.extend_from_slice(&0u16.to_be_bytes()); // minor
        class_bytes.extend_from_slice(&65u16.to_be_bytes()); // major
        class_bytes.extend_from_slice(&5u16.to_be_bytes()); // cp_count = 5 (indices 1..4)
                                                            // #1: Long (takes #1 and #2)
        class_bytes.push(5);
        class_bytes.extend_from_slice(&42i64.to_be_bytes());
        // #3: Utf8 "com/example/Reloaded"
        let name = b"com/example/Reloaded";
        class_bytes.push(1);
        class_bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        class_bytes.extend_from_slice(name);
        // #4: Class -> #3
        class_bytes.push(7);
        class_bytes.extend_from_slice(&3u16.to_be_bytes());
        // access_flags = 0x0021, this_class = #4
        class_bytes.extend_from_slice(&0x0021u16.to_be_bytes());
        class_bytes.extend_from_slice(&4u16.to_be_bytes());

        assert_eq!(
            parse_class_file_internal_name(&class_bytes).unwrap(),
            "com/example/Reloaded"
        );
    }

    #[test]
    fn decodes_standard_base64() {
        assert_eq!(decode_base64("yv66vg==").unwrap(), b"\xCA\xFE\xBA\xBE");
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert!(decode_base64("not!valid").is_err());
    }
}
