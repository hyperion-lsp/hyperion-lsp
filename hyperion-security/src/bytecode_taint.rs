// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Bytecode-derived library taint summaries and transitive JAR sink ingestion.
//!
//! Bridges `hyperion_bytecode::taint_summary` into `hyperion-security`'s
//! [`MethodSummaryRegistry`] and [`SinkRegistry`], allowing the scanner to:
//! - Track taint precisely through compiled third-party library helpers (including
//!   eliminating false positives on pure constant-returning or sanitizing library methods)
//! - Automatically discover direct and multi-hop transitive sinks inside project JARs
//!   without hand-written YAML rule packs.

use crate::finding::VulnType;
use crate::method_summaries::{MethodSummary, MethodSummaryRegistry, TaintBehavior};
use crate::sinks::SinkRegistry;
use hyperion_bytecode::taint_summary::{
    analyze_class_batch, analyze_jar, BytecodeMethodSummary, BytecodeSinkKind, BytecodeTaintReport,
};
use hyperion_workspace::{ArchiveCache, ArchiveCacheInput, ArchiveCacheKind, ArchiveFileVersion};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Summary metrics for bytecode taint ingestion across JARs or class buffers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BytecodeAnalysisStats {
    /// Number of JAR archives successfully read.
    pub jars_analyzed: usize,
    /// Number of `.class` files analyzed.
    pub classes_analyzed: usize,
    /// Number of `.class` files skipped (parse errors, metadata, or limits).
    pub classes_skipped: usize,
    /// Number of method taint summaries registered into [`MethodSummaryRegistry`].
    pub methods_summarized: usize,
    /// Number of direct or transitive sink patterns registered into [`SinkRegistry`].
    pub transitive_sinks_discovered: usize,
}

impl BytecodeAnalysisStats {
    /// Merge another stats record into `self`.
    pub const fn merge(&mut self, other: &Self) {
        self.jars_analyzed += other.jars_analyzed;
        self.classes_analyzed += other.classes_analyzed;
        self.classes_skipped += other.classes_skipped;
        self.methods_summarized += other.methods_summarized;
        self.transitive_sinks_discovered += other.transitive_sinks_discovered;
    }
}

/// Map a bytecode-level sink category into a `hyperion-security` [`VulnType`].
#[must_use]
pub const fn map_sink_kind(kind: BytecodeSinkKind) -> VulnType {
    match kind {
        BytecodeSinkKind::SqlInjection => VulnType::SqlInjection,
        BytecodeSinkKind::CommandInjection => VulnType::CommandInjection,
        BytecodeSinkKind::PathTraversal => VulnType::PathTraversal,
        BytecodeSinkKind::Ssrf => VulnType::Ssrf,
        BytecodeSinkKind::Xxe => VulnType::XxeInjection,
        BytecodeSinkKind::LdapInjection => VulnType::LdapInjection,
        BytecodeSinkKind::Deserialization => VulnType::UnsafeDeserialization,
        BytecodeSinkKind::CodeInjection => VulnType::ExpressionLanguageInjection,
        BytecodeSinkKind::Xss => VulnType::Xss,
        BytecodeSinkKind::OpenRedirect => VulnType::OpenRedirect,
        BytecodeSinkKind::TemplateInjection => VulnType::TemplateInjection,
        BytecodeSinkKind::LogInjection => VulnType::LogInjection,
    }
}

/// Persisted [`BytecodeTaintReport`] of one JAR. Increase `format` when the
/// report's encoding or the analysis in `hyperion_bytecode::taint_summary` changes.
const TAINT_REPORT_CACHE: ArchiveCacheKind = ArchiveCacheKind {
    name: "bytecode-taint",
    format: 1,
};

/// Analyze one JAR, or return the report an earlier run stored for the same file generation.
fn analyze_jar_cached(
    path: &Path,
    cache: Option<&ArchiveCache>,
) -> std::io::Result<BytecodeTaintReport> {
    let generation = || ArchiveFileVersion::capture(path, u64::MAX).ok();
    let Some((cache, version)) = cache.zip(generation()) else {
        return analyze_jar(path);
    };
    let inputs = [ArchiveCacheInput { path, version }];
    if let Some(report) = cache.load(TAINT_REPORT_CACHE, &inputs) {
        return Ok(report);
    }
    let mut report = analyze_jar(path)?;
    // The rest is never registered, so there is no point in storing it.
    report.summaries.retain(is_registrable);
    // Only a report of the generation it is filed under may be reused.
    if generation() == Some(version) {
        cache.store(TAINT_REPORT_CACHE, &inputs, &report);
    }
    Ok(report)
}

/// Analyze multiple `.jar` archives in parallel and return all extracted bytecode summaries.
///
/// With the process [`ArchiveCache`] installed, only archives that changed since they were
/// last analyzed are read, and only summaries that can be registered are returned.
#[must_use]
pub fn analyze_jars_parallel(
    jar_paths: &[PathBuf],
) -> (Vec<BytecodeMethodSummary>, BytecodeAnalysisStats) {
    analyze_jars_parallel_with_cache(jar_paths, ArchiveCache::for_process())
}

fn analyze_jars_parallel_with_cache(
    jar_paths: &[PathBuf],
    cache: Option<&ArchiveCache>,
) -> (Vec<BytecodeMethodSummary>, BytecodeAnalysisStats) {
    let jar_reports: Vec<_> = jar_paths
        .par_iter()
        .filter(|path| path.is_file())
        .filter_map(|path| match analyze_jar_cached(path, cache) {
            Ok(report) => {
                debug!(
                    jar = %path.display(),
                    classes = report.classes_analyzed,
                    summaries = report.summaries.len(),
                    "Analyzed JAR bytecode for taint summaries"
                );
                Some(report)
            }
            Err(err) => {
                warn!(
                    jar = %path.display(),
                    error = %err,
                    "Failed to analyze JAR bytecode for taint summaries"
                );
                None
            }
        })
        .collect();

    let mut stats = BytecodeAnalysisStats::default();
    let mut all_summaries = Vec::new();
    for report in jar_reports {
        stats.jars_analyzed += 1;
        stats.classes_analyzed += report.classes_analyzed;
        stats.classes_skipped += report.classes_skipped;
        all_summaries.extend(report.summaries);
    }

    info!(
        jars = stats.jars_analyzed,
        classes = stats.classes_analyzed,
        methods = all_summaries.len(),
        "Completed parallel JAR bytecode taint extraction"
    );

    (all_summaries, stats)
}

/// Analyze a batch of raw `.class` byte buffers and register summaries + sinks.
pub fn ingest_class_buffers(
    class_buffers: &[&[u8]],
    method_summaries: &mut MethodSummaryRegistry,
    sink_registry: &mut SinkRegistry,
) -> BytecodeAnalysisStats {
    let report = analyze_class_batch(class_buffers);
    let (methods_summarized, transitive_sinks_discovered) =
        register_bytecode_summaries(&report.summaries, method_summaries, sink_registry);
    BytecodeAnalysisStats {
        jars_analyzed: 0,
        classes_analyzed: report.classes_analyzed,
        classes_skipped: report.classes_skipped,
        methods_summarized,
        transitive_sinks_discovered,
    }
}

/// Whether [`register_bytecode_summaries`] has any use for `summary`.
fn is_registrable(summary: &BytecodeMethodSummary) -> bool {
    // Constructors are handled at `new` sites rather than method-call summary lookup.
    summary.method_name != "<init>"
        && summary.method_name != "<clinit>"
        // Avoid overriding core java.lang.Object universal methods (toString/equals/hashCode).
        && summary.class_internal_name != "java/lang/Object"
        && !summary.class_simple_name.is_empty()
}

/// Register extracted bytecode method summaries into `MethodSummaryRegistry` and `SinkRegistry`.
///
/// Returns `(methods_summarized, transitive_sinks_discovered)`.
pub fn register_bytecode_summaries(
    summaries: &[BytecodeMethodSummary],
    method_summaries: &mut MethodSummaryRegistry,
    sink_registry: &mut SinkRegistry,
) -> (usize, usize) {
    let mut methods_summarized = 0usize;
    let mut sinks_registered = 0usize;

    for summary in summaries {
        if !is_registrable(summary) {
            continue;
        }

        // 1. Register taint propagation behavior into MethodSummaryRegistry.
        let behaviors = derive_taint_behaviors(summary);
        for behavior in behaviors {
            method_summaries.register(MethodSummary::exact(
                summary.method_name.clone(),
                Some(summary.class_simple_name.clone()),
                behavior.clone(),
            ));
            if summary.class_fqn != summary.class_simple_name {
                method_summaries.register(MethodSummary::exact(
                    summary.method_name.clone(),
                    Some(summary.class_fqn.clone()),
                    behavior,
                ));
            }
            methods_summarized += 1;
        }

        // 2. Register discovered direct/transitive sinks into SinkRegistry.
        for flow in &summary.sink_flows {
            let mut receiver_types = HashSet::new();
            receiver_types.insert(summary.class_simple_name.clone());
            receiver_types.insert(summary.class_fqn.clone());

            let mut method_names = HashSet::new();
            method_names.insert(summary.method_name.clone());

            sink_registry.register_pattern(
                receiver_types,
                method_names,
                map_sink_kind(flow.sink_kind),
                flow.param_indices.clone(),
                flow.taints_from_receiver,
            );
            sinks_registered += 1;
        }
    }

    (methods_summarized, sinks_registered)
}

fn derive_taint_behaviors(summary: &BytecodeMethodSummary) -> Vec<TaintBehavior> {
    let mut behaviors = Vec::new();

    let receiver_mut_params = summary.receiver_tainting_param_indices();
    if summary.returns_void {
        for arg_index in receiver_mut_params {
            behaviors.push(TaintBehavior::TaintsReceiver { arg_index });
        }
        return behaviors;
    }

    if summary.is_pure_constant_return {
        behaviors.push(TaintBehavior::AlwaysClean);
        return behaviors;
    }

    let propagates_receiver = summary.propagates_receiver_to_return();
    let return_params = summary.return_param_indices();

    match (propagates_receiver, return_params.as_slice()) {
        (true, []) => behaviors.push(TaintBehavior::PropagatesReceiver),
        (true, [..]) => behaviors.push(TaintBehavior::PropagatesAll),
        (false, []) => {
            if summary.returns_primitive_safe {
                behaviors.push(TaintBehavior::AlwaysClean);
            }
        }
        (false, [arg_index]) => behaviors.push(TaintBehavior::PropagatesArg {
            arg_index: *arg_index,
        }),
        (false, indices) => behaviors.push(TaintBehavior::CombinesArgs {
            arg_indices: indices.to_vec(),
        }),
    }

    // If a fluent/mutating method also stores an arg into `this`, register that too
    // when it doesn't duplicate return propagation.
    if behaviors.is_empty() {
        for arg_index in receiver_mut_params {
            behaviors.push(TaintBehavior::TaintsReceiver { arg_index });
        }
    }

    behaviors
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_bytecode::java_producer::JavaBytecodeProducer;
    use hyperion_bytecode::producer::{BytecodeProducer, CompilationContext};
    use std::io::Write;

    fn write_jar(path: &Path, source: &str) {
        let producer = JavaBytecodeProducer::new();
        let _ = producer
            .compile(source, "Library.java", &CompilationContext::default())
            .expect("compile library");
        let mut jar = zip::ZipWriter::new(std::fs::File::create(path).expect("create JAR"));
        for (name, bytes) in producer.produce_all_classes().expect("produce classes") {
            jar.start_file(
                format!("{name}.class"),
                zip::write::SimpleFileOptions::default(),
            )
            .expect("start class entry");
            jar.write_all(&bytes).expect("write class entry");
        }
        jar.finish().expect("finish JAR");
    }

    /// What a scanner learns from `jar`: the registrable summaries, in order.
    fn registrable(summaries: &[BytecodeMethodSummary]) -> Vec<String> {
        summaries
            .iter()
            .filter(|summary| is_registrable(summary))
            .map(|summary| format!("{summary:?}"))
            .collect()
    }

    #[test]
    fn a_cached_report_equals_a_fresh_analysis_until_the_jar_changes() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let cache = ArchiveCache::new(temp.path().join("cache"));
        let jar = temp.path().join("library.jar");
        write_jar(
            &jar,
            r"public class Library {
                public Library() {}
                public String same(String value) { return value; }
                public String fixed(String value) { return null; }
            }",
        );
        let jars = [jar.clone()];

        let (uncached, uncached_stats) = analyze_jars_parallel_with_cache(&jars, None);
        let expected = registrable(&uncached);
        assert_eq!(expected.len(), 2, "{expected:?}");
        for run in ["stores the report", "reads it back"] {
            let (summaries, stats) = analyze_jars_parallel_with_cache(&jars, Some(&cache));
            assert_eq!(registrable(&summaries), expected, "{run}");
            assert_eq!(stats, uncached_stats, "{run}");
        }

        write_jar(
            &jar,
            "public class Library { public String other(String value) { return value; } }",
        );
        let (summaries, _) = analyze_jars_parallel_with_cache(&jars, Some(&cache));
        let names: Vec<_> = summaries
            .iter()
            .filter(|summary| is_registrable(summary))
            .map(|summary| summary.method_name.as_str())
            .collect();
        assert_eq!(names, ["other"]);
    }
}
