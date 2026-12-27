// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Unified Java + Kotlin workspace semantic index for SAST.
//!
//! Bridges Hyperion's Java and Kotlin parsers into a fast, parallel workspace model
//! without requiring a full compiler build:
//! - **Class/interface hierarchy** (`extends` / `implements` across Java and Kotlin) so
//!   custom subclasses inherit framework source/sink/sanitizer semantics (e.g., a custom
//!   `HttpServletRequestWrapper` subclass or custom `JdbcTemplate` subclass).
//! - **Spring / CDI / Guice DI bean resolution** (`@Service`, `@Repository`, `@Component`,
//!   `@Primary`, `@Qualifier`, `@Bean`) so interface-typed injected fields/parameters
//!   resolve to their concrete implementation class(es).
//! - **Declared method return types + fluent/Stream/Optional propagation** so chained calls
//!   like `Optional.of(raw).map(String::trim).orElse("default")` or
//!   `items.stream().map(x -> x).collect(Collectors.joining(","))` preserve exact receiver
//!   types and taint flow.
//! - **Polymorphic & cross-language Java <-> Kotlin parameter-to-sink summaries** so calling
//!   an interface method (Java -> interface -> Java impl), a Kotlin service from Java, or a
//!   Java repository from Kotlin flags downstream sinks with cross-file data-flow steps.

use crate::finding::{Location, VulnType};
use crate::method_summaries::{
    MethodKeyRef, MethodSummary, SummaryLookup, SummaryMap, TaintBehavior,
};
use crate::scanner::utilities::{simple_class_type_name, SecurityScanner};
use crate::taint::VulnTypes;
use hyperion_kotlin::{SyntaxKind as KtKind, SyntaxNode as KtNode};
use hyperion_parser::syntax::{SyntaxKind as JavaKind, SyntaxNode as JavaNode};
use hyperion_parser::{Lexer, Parser};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type IndexMap<K, V> = hashbrown::HashMap<K, V>;

/// Semantic metadata for a Java or Kotlin type declaration.
#[derive(Debug, Clone, Default)]
pub struct TypeRecord {
    pub name: String,
    pub is_interface: bool,
    pub is_abstract: bool,
    pub direct_supertypes: Vec<String>,
    pub is_spring_bean: bool,
    pub is_primary: bool,
    pub qualifiers: Vec<String>,
}

/// Declared return type of a Java or Kotlin method, including the first generic type argument
/// when present (e.g., `Optional<String>` -> `raw_type = "Optional"`, `type_arg = Some("String")`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnTypeInfo {
    pub raw_type: String,
    pub type_arg: Option<String>,
}

/// Cross-file / polymorphic summary stating that passing tainted data into `param_index`
/// of `callee_class.callee_method` reaches a security sink of type `vuln_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamSinkSummary {
    pub param_index: usize,
    pub vuln_type: VulnType,
    pub callee_class: String,
    pub callee_method: String,
    pub sink_location: Location,
    pub sink_snippet: String,
}

/// Per-file extraction bundle merged in parallel into [`WorkspaceSemanticIndex`].
#[derive(Default)]
struct FileSemanticContribution {
    types: Vec<TypeRecord>,
    /// `@Bean` methods in `@Configuration` classes: `(returned_interface_or_type, concrete_impl_type, is_primary, qualifier)`.
    bean_factories: Vec<(String, String, bool, Option<String>)>,
    method_returns: Vec<((String, String), ReturnTypeInfo)>,
    param_sinks: Vec<((String, String), ParamSinkSummary)>,
    kotlin_summaries: Vec<((String, String), MethodSummary)>,
}

/// Unified workspace semantic index shared across Java and Kotlin SAST passes.
#[derive(Debug, Default, Clone)]
pub struct WorkspaceSemanticIndex {
    /// Simple type name -> type record.
    pub types: IndexMap<String, TypeRecord>,
    /// Supertype name -> direct subtype names.
    pub direct_subtypes: IndexMap<String, Vec<String>>,
    /// Declared `@Bean` mappings: interface/return type -> concrete bean targets `(impl_name, is_primary, qualifier)`.
    pub bean_bindings: IndexMap<String, Vec<(String, bool, Option<String>)>>,
    /// `(ClassName, method_name) -> ReturnTypeInfo`.
    pub method_returns: IndexMap<(String, String), ReturnTypeInfo>,
    /// `(ClassName, method_name) -> Vec<ParamSinkSummary>`.
    pub param_sinks: IndexMap<(String, String), Vec<ParamSinkSummary>>,
    /// Cross-language Kotlin method/function return-taint summaries merged into workspace summaries.
    pub kotlin_summaries: SummaryMap,
    /// Dispatch targets of every type that has any, for a call that names no
    /// qualifier. Filled on first use, once the index is complete.
    unqualified_targets: OnceLock<IndexMap<String, Vec<String>>>,
}

impl WorkspaceSemanticIndex {
    /// Build a semantic index in parallel across all `.java` and `.kt` files in `files`.
    #[must_use]
    pub fn from_files(scanner: &SecurityScanner, files: &[PathBuf]) -> Self {
        let contributions: Vec<FileSemanticContribution> = files
            .par_iter()
            .filter_map(|path| {
                let ext = path.extension().and_then(|e| e.to_str())?;
                if ext != "java" && ext != "kt" {
                    return None;
                }
                let source = std::fs::read_to_string(path).ok()?;
                if ext == "java" {
                    Some(extract_java_file(scanner, path, &source))
                } else {
                    Some(extract_kotlin_file(scanner, path, &source))
                }
            })
            .collect();

        let mut index = Self::default();
        for contrib in contributions {
            for rec in contrib.types {
                for sup in &rec.direct_supertypes {
                    let entry = index.direct_subtypes.entry(sup.clone()).or_default();
                    if !entry.contains(&rec.name) {
                        entry.push(rec.name.clone());
                    }
                }
                index
                    .types
                    .entry(rec.name.clone())
                    .and_modify(|existing| merge_type_record(existing, &rec))
                    .or_insert(rec);
            }
            for (iface, impl_ty, is_primary, qual) in contrib.bean_factories {
                index
                    .bean_bindings
                    .entry(iface)
                    .or_default()
                    .push((impl_ty, is_primary, qual));
            }
            for (key, ret) in contrib.method_returns {
                index.method_returns.entry(key).or_insert(ret);
            }
            for (key, sink) in contrib.param_sinks {
                let list = index.param_sinks.entry(key).or_default();
                if !list.iter().any(|existing| {
                    existing.param_index == sink.param_index
                        && existing.vuln_type == sink.vuln_type
                        && existing.callee_class == sink.callee_class
                }) {
                    list.push(sink);
                }
            }
            for (key, summary) in contrib.kotlin_summaries {
                index.kotlin_summaries.entry(key).or_insert(summary);
            }
        }

        index
    }

    /// Returns `true` if no semantic information has been indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
            && self.method_returns.is_empty()
            && self.param_sinks.is_empty()
            && self.kotlin_summaries.is_empty()
    }

    /// Return all transitive supertypes of `type_name` (not including `type_name` itself).
    #[must_use]
    pub fn supertypes_of(&self, type_name: &str) -> Vec<String> {
        let has_supertypes = self
            .types
            .get(type_name)
            .is_some_and(|record| !record.direct_supertypes.is_empty())
            || !builtin_supertypes(type_name).is_empty();
        if !has_supertypes {
            return Vec::new();
        }

        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut result = Vec::new();
        visited.insert(type_name.to_string());

        if let Some(rec) = self.types.get(type_name) {
            for sup in &rec.direct_supertypes {
                if visited.insert(sup.clone()) {
                    queue.push_back(sup.clone());
                }
            }
        }
        // Built-in JDK/Servlet convenience hierarchy links for common wrappers.
        for builtin_sup in builtin_supertypes(type_name) {
            if visited.insert(builtin_sup.to_string()) {
                queue.push_back(builtin_sup.to_string());
            }
        }

        while let Some(cur) = queue.pop_front() {
            result.push(cur.clone());
            if let Some(rec) = self.types.get(&cur) {
                for sup in &rec.direct_supertypes {
                    if visited.insert(sup.clone()) {
                        queue.push_back(sup.clone());
                    }
                }
            }
            for builtin_sup in builtin_supertypes(&cur) {
                if visited.insert(builtin_sup.to_string()) {
                    queue.push_back(builtin_sup.to_string());
                }
            }
        }
        result
    }

    /// Check whether `sub_type` is equal to or transitively extends/implements `ancestor`.
    #[must_use]
    pub fn is_subtype_of(&self, sub_type: &str, ancestor: &str) -> bool {
        if sub_type == ancestor {
            return true;
        }
        self.supertypes_of(sub_type).iter().any(|s| s == ancestor)
    }

    /// Return all concrete (non-interface, non-abstract) implementations/subclasses of `type_name`.
    #[must_use]
    pub fn implementations_of(&self, type_name: &str) -> Vec<String> {
        if !self.direct_subtypes.contains_key(type_name) {
            return Vec::new();
        }

        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut impls = Vec::new();
        visited.insert(type_name.to_string());
        queue.push_back(type_name.to_string());

        while let Some(cur) = queue.pop_front() {
            if let Some(children) = self.direct_subtypes.get(&cur) {
                for child in children {
                    if visited.insert(child.clone()) {
                        if let Some(rec) = self.types.get(child) {
                            if !rec.is_interface && !rec.is_abstract {
                                impls.push(child.clone());
                            }
                        } else {
                            impls.push(child.clone());
                        }
                        queue.push_back(child.clone());
                    }
                }
            }
        }
        impls
    }

    /// Resolve concrete implementation class(es) for an interface/abstract type using
    /// Spring DI metadata (`@Qualifier`, `@Primary`, `@Bean`, `@Service`/`@Repository`/`@Component`),
    /// falling back to all concrete subtypes in the workspace.
    #[must_use]
    pub fn resolve_di_targets(&self, type_name: &str, qualifier: Option<&str>) -> Vec<String> {
        self.di_targets(type_name, qualifier).into_owned()
    }

    fn di_targets(&self, type_name: &str, qualifier: Option<&str>) -> Cow<'_, [String]> {
        if qualifier.is_some() {
            return Cow::Owned(self.compute_di_targets(type_name, qualifier));
        }
        let targets = self.unqualified_targets.get_or_init(|| {
            self.direct_subtypes
                .keys()
                .chain(self.bean_bindings.keys())
                .map(|name| (name.clone(), self.compute_di_targets(name, None)))
                .collect()
        });
        Cow::Borrowed(targets.get(type_name).map_or(&[], Vec::as_slice))
    }

    fn compute_di_targets(&self, type_name: &str, qualifier: Option<&str>) -> Vec<String> {
        let mut candidates: Vec<(String, bool, Vec<String>, bool)> = Vec::new();

        // 1. Explicit `@Bean` bindings in `@Configuration` classes.
        if let Some(bindings) = self.bean_bindings.get(type_name) {
            for (impl_ty, is_primary, qual) in bindings {
                let quals = qual.iter().cloned().collect();
                candidates.push((impl_ty.clone(), *is_primary, quals, true));
            }
        }

        // 2. Concrete subtypes in the class hierarchy.
        for impl_name in self.implementations_of(type_name) {
            if candidates.iter().any(|(n, _, _, _)| n == &impl_name) {
                continue;
            }
            if let Some(rec) = self.types.get(&impl_name) {
                candidates.push((
                    impl_name,
                    rec.is_primary,
                    rec.qualifiers.clone(),
                    rec.is_spring_bean,
                ));
            } else {
                candidates.push((impl_name, false, Vec::new(), false));
            }
        }

        if candidates.is_empty() {
            return Vec::new();
        }

        // Prefer explicit `@Qualifier("name")` match when specified at injection site.
        if let Some(q) = qualifier {
            let matched: Vec<String> = candidates
                .iter()
                .filter(|(name, _, quals, _)| {
                    quals.iter().any(|cand_q| cand_q.eq_ignore_ascii_case(q))
                        || name.eq_ignore_ascii_case(q)
                })
                .map(|(n, _, _, _)| n.clone())
                .collect();
            if !matched.is_empty() {
                return matched;
            }
        }

        // Next, prefer `@Primary` bean(s).
        let primary: Vec<String> = candidates
            .iter()
            .filter(|(_, is_primary, _, _)| *is_primary)
            .map(|(n, _, _, _)| n.clone())
            .collect();
        if !primary.is_empty() {
            return primary;
        }

        // Next, prefer annotated Spring beans over non-bean test stubs/mocks.
        let beans: Vec<String> = candidates
            .iter()
            .filter(|(_, _, _, is_bean)| *is_bean)
            .map(|(n, _, _, _)| n.clone())
            .collect();
        if !beans.is_empty() {
            return beans;
        }

        candidates.into_iter().map(|(n, _, _, _)| n).collect()
    }

    /// Resolve candidate target class names for a method call on `receiver_type`:
    /// includes `receiver_type` itself, its DI/polymorphic concrete implementations (when
    /// `receiver_type` is an interface or abstract class), and its supertypes.
    #[must_use]
    pub fn dispatch_targets(&self, receiver_type: &str, qualifier: Option<&str>) -> Vec<String> {
        let mut targets = vec![receiver_type.to_string()];

        for impl_ty in self.di_targets(receiver_type, qualifier).iter() {
            if !targets.contains(impl_ty) {
                targets.push(impl_ty.clone());
            }
        }
        for sup in self.supertypes_of(receiver_type) {
            if !targets.contains(&sup) {
                targets.push(sup);
            }
        }
        targets
    }

    /// Look up cross-file / polymorphic parameter-to-sink summaries for `receiver_type.method_name`.
    #[must_use]
    pub fn param_sinks_for(
        &self,
        receiver_type: &str,
        method_name: &str,
        qualifier: Option<&str>,
    ) -> Vec<ParamSinkSummary> {
        let mut out = Vec::new();
        if self.param_sinks.is_empty() {
            return out;
        }
        for target in self.dispatch_targets(receiver_type, qualifier) {
            if let Some(sinks) = self.param_sinks.get(&MethodKeyRef(&target, method_name)) {
                for s in sinks {
                    if !out.iter().any(|e: &ParamSinkSummary| {
                        e.param_index == s.param_index
                            && e.vuln_type == s.vuln_type
                            && e.callee_class == s.callee_class
                    }) {
                        out.push(s.clone());
                    }
                }
            }
        }
        out
    }

    /// Resolve a return-taint [`MethodSummary`] polymorphically across `receiver_type`,
    /// its Spring DI / concrete implementations, and its supertypes.
    ///
    /// When an interface has multiple concrete implementations, we combine conservatively:
    /// if any implementation propagates/returns taint, the polymorphic call can return taint;
    /// if every resolved implementation returns sanitized taint for the same `VulnTypes`,
    /// the intersection of `sanitized_for` is preserved!
    #[must_use]
    pub fn lookup_polymorphic_summary(
        &self,
        receiver_type: &str,
        method_name: &str,
        qualifier: Option<&str>,
        summaries: &impl SummaryLookup,
    ) -> Option<MethodSummary> {
        if let Some(direct) = summaries.summary(receiver_type, method_name) {
            return Some(direct.clone());
        }

        // Check DI-resolved concrete implementations first.
        let impls = self.di_targets(receiver_type, qualifier);
        let impl_summaries: Vec<&MethodSummary> = impls
            .iter()
            .filter_map(|cls| summaries.summary(cls, method_name))
            .collect();
        if !impl_summaries.is_empty() {
            return Some(merge_polymorphic_summaries(
                receiver_type,
                method_name,
                &impl_summaries,
            ));
        }

        // Fall back to inherited methods on supertypes.
        for sup in self.supertypes_of(receiver_type) {
            if let Some(sup_sum) = summaries.summary(&sup, method_name) {
                return Some(sup_sum.clone());
            }
        }
        None
    }

    /// Resolve the return type of `receiver_type.method_name(...)`, consulting:
    /// 1. Standard JDK fluent / `Optional` / `Stream` / `Collection` / `StringBuilder` rules
    /// 2. Workspace Java + Kotlin declared method return types (including inherited & DI impls)
    #[must_use]
    pub fn resolve_method_return_type(
        &self,
        receiver_type: &str,
        receiver_type_arg: Option<&str>,
        method_name: &str,
    ) -> Option<ReturnTypeInfo> {
        // 1. Built-in JDK fluent / Stream / Optional / Collection return types.
        if let Some(builtin) =
            resolve_builtin_fluent_return_type(receiver_type, receiver_type_arg, method_name)
        {
            return Some(builtin);
        }

        // 2. Workspace declared return types (direct, DI impl, or supertype).
        for target in self.dispatch_targets(receiver_type, None) {
            if let Some(ret) = self.method_returns.get(&MethodKeyRef(&target, method_name)) {
                return Some(ret.clone());
            }
        }

        None
    }
}

fn builtin_supertypes(type_name: &str) -> &'static [&'static str] {
    match type_name {
        "HttpServletRequestWrapper" => &["HttpServletRequest", "ServletRequest"],
        "HttpServletResponseWrapper" => &["HttpServletResponse", "ServletResponse"],
        "NamedParameterJdbcTemplate" => &["JdbcTemplate"],
        "PreparedStatement" | "CallableStatement" => &["Statement"],
        "ArrayList" | "LinkedList" | "CopyOnWriteArrayList" => &["List", "Collection"],
        "HashSet" | "LinkedHashSet" | "TreeSet" => &["Set", "Collection"],
        "HashMap" | "LinkedHashMap" | "TreeMap" | "ConcurrentHashMap" | "Properties" => &["Map"],
        "StringBuilder" | "StringBuffer" => &["CharSequence"],
        _ => &[],
    }
}

fn resolve_builtin_fluent_return_type(
    receiver_type: &str,
    receiver_type_arg: Option<&str>,
    method_name: &str,
) -> Option<ReturnTypeInfo> {
    match (receiver_type, method_name) {
        // Optional<T> fluent API
        ("Optional", "of" | "ofNullable" | "filter" | "map" | "flatMap" | "or") => {
            Some(ReturnTypeInfo {
                raw_type: "Optional".to_string(),
                type_arg: receiver_type_arg.map(ToString::to_string),
            })
        }
        ("Optional", "get" | "orElse" | "orElseGet" | "orElseThrow") => Some(ReturnTypeInfo {
            raw_type: receiver_type_arg.unwrap_or("String").to_string(),
            type_arg: None,
        }),
        // Collection -> Stream
        (
            "List" | "ArrayList" | "LinkedList" | "Set" | "HashSet" | "Collection",
            "stream" | "parallelStream",
        ) => Some(ReturnTypeInfo {
            raw_type: "Stream".to_string(),
            type_arg: receiver_type_arg.map(ToString::to_string),
        }),
        // Stream<T> fluent API
        (
            "Stream",
            "filter" | "map" | "flatMap" | "sorted" | "distinct" | "limit" | "skip" | "peek",
        ) => Some(ReturnTypeInfo {
            raw_type: "Stream".to_string(),
            type_arg: receiver_type_arg.map(ToString::to_string),
        }),
        ("Stream", "findFirst" | "findAny" | "min" | "max" | "reduce") => Some(ReturnTypeInfo {
            raw_type: "Optional".to_string(),
            type_arg: receiver_type_arg.map(ToString::to_string),
        }),
        ("Stream", "toList") => Some(ReturnTypeInfo {
            raw_type: "List".to_string(),
            type_arg: receiver_type_arg.map(ToString::to_string),
        }),
        ("Stream", "collect") => Some(ReturnTypeInfo {
            raw_type: "String".to_string(),
            type_arg: None,
        }),
        // StringBuilder / StringBuffer fluent chaining
        (
            "StringBuilder" | "StringBuffer",
            "append" | "insert" | "replace" | "delete" | "reverse",
        ) => Some(ReturnTypeInfo {
            raw_type: receiver_type.to_string(),
            type_arg: None,
        }),
        ("StringBuilder" | "StringBuffer", "toString") => Some(ReturnTypeInfo {
            raw_type: "String".to_string(),
            type_arg: None,
        }),
        // Servlet / Spring common getters
        ("HttpServletResponse", "getWriter") => Some(ReturnTypeInfo {
            raw_type: "PrintWriter".to_string(),
            type_arg: None,
        }),
        ("HttpServletResponse", "getOutputStream") => Some(ReturnTypeInfo {
            raw_type: "ServletOutputStream".to_string(),
            type_arg: None,
        }),
        ("HttpServletRequest", "getSession") => Some(ReturnTypeInfo {
            raw_type: "HttpSession".to_string(),
            type_arg: None,
        }),
        _ => None,
    }
}

fn merge_type_record(existing: &mut TypeRecord, incoming: &TypeRecord) {
    existing.is_interface &= incoming.is_interface;
    existing.is_abstract &= incoming.is_abstract;
    existing.is_spring_bean |= incoming.is_spring_bean;
    existing.is_primary |= incoming.is_primary;
    for sup in &incoming.direct_supertypes {
        if !existing.direct_supertypes.contains(sup) {
            existing.direct_supertypes.push(sup.clone());
        }
    }
    for q in &incoming.qualifiers {
        if !existing.qualifiers.contains(q) {
            existing.qualifiers.push(q.clone());
        }
    }
}

fn merge_polymorphic_summaries(
    interface_name: &str,
    method_name: &str,
    impls: &[&MethodSummary],
) -> MethodSummary {
    if impls.len() == 1 {
        let mut s = impls[0].clone();
        s.class_name = Some(interface_name.to_string());
        return s;
    }

    let mut any_always_tainted = false;
    let mut combined_args: Vec<usize> = Vec::new();
    let mut shared_sanitized: Option<VulnTypes> = None;
    let mut all_derived = true;

    for s in impls {
        match &s.taint_behavior {
            TaintBehavior::AlwaysTainted => {
                any_always_tainted = true;
                all_derived &= s.derived_trust;
            }
            TaintBehavior::PropagatesArg { arg_index } => {
                if !combined_args.contains(arg_index) {
                    combined_args.push(*arg_index);
                }
                shared_sanitized = Some(match shared_sanitized {
                    Some(prev) => prev & s.sanitized_for,
                    None => s.sanitized_for,
                });
                all_derived &= s.derived_trust;
            }
            TaintBehavior::CombinesArgs { arg_indices } => {
                for idx in arg_indices {
                    if !combined_args.contains(idx) {
                        combined_args.push(*idx);
                    }
                }
                shared_sanitized = Some(match shared_sanitized {
                    Some(prev) => prev & s.sanitized_for,
                    None => s.sanitized_for,
                });
                all_derived &= s.derived_trust;
            }
            TaintBehavior::PropagatesAll => {
                any_always_tainted = true;
                all_derived &= s.derived_trust;
            }
            TaintBehavior::AlwaysClean
            | TaintBehavior::PropagatesReceiver
            | TaintBehavior::TaintsReceiver { .. }
            | TaintBehavior::TaintsReceiverFromValue { .. } => {}
        }
    }

    let taint_behavior = if any_always_tainted {
        TaintBehavior::AlwaysTainted
    } else if combined_args.len() == 1 {
        TaintBehavior::PropagatesArg {
            arg_index: combined_args[0],
        }
    } else if !combined_args.is_empty() {
        TaintBehavior::CombinesArgs {
            arg_indices: combined_args,
        }
    } else {
        TaintBehavior::AlwaysClean
    };

    let mut merged = MethodSummary::exact(method_name, Some(interface_name), taint_behavior);
    merged.sanitized_for = shared_sanitized.unwrap_or_else(VulnTypes::empty);
    merged.derived_trust =
        all_derived && !matches!(merged.taint_behavior, TaintBehavior::AlwaysClean);
    merged
}

// ============================================================================
// Java file semantic extraction
// ============================================================================

fn java_body_start(node: &JavaNode) -> Option<rowan::TextSize> {
    node.children()
        .find(|c| c.kind() == JavaKind::BLOCK_STMT)
        .map(|b| b.text_range().start())
        .or_else(|| {
            node.children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .find(|t| t.kind() == JavaKind::L_BRACE)
                .map(|b| b.text_range().start())
        })
}

fn extract_java_file(
    scanner: &SecurityScanner,
    path: &Path,
    source: &str,
) -> FileSemanticContribution {
    let mut contrib = FileSemanticContribution::default();
    let tokens = Lexer::new(source).collect();
    let (green_node, _errors) = Parser::parse(tokens);
    let root = JavaNode::new_root(green_node);
    let lines = crate::anchor::LineTable::new(source);

    for desc in root.descendants() {
        match desc.kind() {
            JavaKind::CLASS_DECL
            | JavaKind::INTERFACE_DECL
            | JavaKind::RECORD_DECL
            | JavaKind::ENUM_DECL => {
                let annotations = JavaDeclAnnotations::of(&desc);
                let Some(record) = extract_java_type_record(&desc, &annotations) else {
                    continue;
                };
                let class_name = record.name.clone();
                let is_config = annotations.has("Configuration");

                // Extract field types of this class for resolving method sinks inside its methods.
                let field_types = extract_java_class_fields(&desc);

                // Inspect direct methods inside the class declaration.
                for member in desc.children() {
                    if member.kind() != JavaKind::METHOD_DECL {
                        continue;
                    }
                    if let Some((method_name, ret_info)) = extract_java_method_return_type(&member)
                    {
                        // Check `@Bean` factory methods in `@Configuration` classes.
                        let bean = is_config
                            .then(|| JavaDeclAnnotations::of(&member))
                            .filter(|annotations| annotations.has("Bean"));
                        if let Some(annotations) = bean {
                            if let Some(impl_ty) = extract_java_bean_return_new_type(&member) {
                                let is_primary = annotations.has("Primary");
                                let qualifier = annotations
                                    .qualifier()
                                    .or_else(|| Some(method_name.clone()));
                                contrib.bean_factories.push((
                                    ret_info.raw_type.clone(),
                                    impl_ty,
                                    is_primary,
                                    qualifier,
                                ));
                            }
                        }
                        contrib
                            .method_returns
                            .push(((class_name.clone(), method_name), ret_info));
                    }

                    // Extract parameter-to-sink summaries for non-abstract methods.
                    if !record.is_interface {
                        extract_java_method_param_sinks(
                            scanner,
                            path,
                            &lines,
                            &class_name,
                            &field_types,
                            &member,
                            &mut contrib.param_sinks,
                        );
                    }
                }

                contrib.types.push(record);
            }
            _ => {}
        }
    }

    contrib
}

fn extract_java_type_record(
    node: &JavaNode,
    annotations: &JavaDeclAnnotations,
) -> Option<TypeRecord> {
    let is_interface = node.kind() == JavaKind::INTERFACE_DECL;
    let body_start = java_body_start(node);

    let mut name: Option<String> = None;
    let mut seen_decl_kw = false;
    let mut in_supers = false;
    let mut direct_supertypes = Vec::new();
    let mut is_abstract = false;

    for elem in node.children_with_tokens() {
        if let Some(bs) = body_start {
            if elem.text_range().start() >= bs {
                break;
            }
        }
        match elem {
            rowan::NodeOrToken::Token(tok) => match tok.kind() {
                JavaKind::ABSTRACT_KW => is_abstract = true,
                JavaKind::CLASS_KW
                | JavaKind::INTERFACE_KW
                | JavaKind::RECORD_KW
                | JavaKind::ENUM_KW => {
                    seen_decl_kw = true;
                }
                JavaKind::EXTENDS_KW | JavaKind::IMPLEMENTS_KW => {
                    in_supers = true;
                }
                JavaKind::IDENT if seen_decl_kw && name.is_none() => {
                    name = Some(tok.text().to_string());
                }
                _ => {}
            },
            rowan::NodeOrToken::Node(child) => {
                if child.kind() == JavaKind::MODIFIER {
                    let mod_text = child.text().to_string();
                    if mod_text.contains("abstract") {
                        is_abstract = true;
                    }
                } else if in_supers && child.kind() == JavaKind::CLASS_TYPE {
                    if let Some(sup) = simple_class_type_name(&child) {
                        if !direct_supertypes.contains(&sup) {
                            direct_supertypes.push(sup);
                        }
                    }
                }
            }
        }
    }

    let name = name?;
    let is_spring_bean = annotations.has("Service")
        || annotations.has("Repository")
        || annotations.has("Component")
        || annotations.has("Controller")
        || annotations.has("RestController");
    let is_primary = annotations.has("Primary");
    let mut qualifiers = Vec::new();
    if let Some(q) = annotations.qualifier() {
        qualifiers.push(q);
    }
    // Also capture explicit bean name in `@Service("myName")` / `@Component("myName")`.
    for stereotype in ["Service", "Repository", "Component"] {
        if let Some(bean_name) = annotations.string_arg(stereotype) {
            if !qualifiers.contains(&bean_name) {
                qualifiers.push(bean_name);
            }
        }
    }

    Some(TypeRecord {
        name,
        is_interface,
        is_abstract,
        direct_supertypes,
        is_spring_bean,
        is_primary,
        qualifiers,
    })
}

/// The annotations of one declaration, by simple name.
///
/// Finding them walks the declaration header, so a declaration that is asked
/// about several annotations collects them once.
struct JavaDeclAnnotations(Vec<(String, JavaNode)>);

impl JavaDeclAnnotations {
    fn of(node: &JavaNode) -> Self {
        let mut found = Vec::new();

        // 1. Preceding MODIFIER_LIST sibling (hyperion-parser attaches annotations here for top-level/member decls).
        if let Some(prev) = node.prev_sibling() {
            if prev.kind() == JavaKind::MODIFIER_LIST {
                found.extend(
                    prev.descendants()
                        .filter(|desc| desc.kind() == JavaKind::ANNOTATION),
                );
            }
        }

        // 2. Direct/nested ANNOTATION nodes in the declaration header (before `{` / block body).
        //    Descendants come in source order, so the walk ends where the body starts.
        let body_start = java_body_start(node);
        found.extend(
            node.descendants()
                .take_while(|desc| body_start.is_none_or(|bs| desc.text_range().start() < bs))
                .filter(|desc| desc.kind() == JavaKind::ANNOTATION),
        );

        Self(
            found
                .into_iter()
                .map(|annotation| (java_annotation_simple_name(&annotation), annotation))
                .collect(),
        )
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(simple, _)| simple == name)
    }

    /// The non-empty string literal passed to the annotation called `name`.
    fn string_arg(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .filter(|(simple, _)| simple == name)
            .find_map(|(_, annotation)| {
                let literal = annotation
                    .descendants()
                    .find(|desc| desc.kind() == JavaKind::LITERAL_EXPR)?;
                let raw = literal.text().to_string();
                raw.trim()
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                    .filter(|inner| !inner.is_empty())
                    .map(ToString::to_string)
            })
    }

    fn qualifier(&self) -> Option<String> {
        self.string_arg("Qualifier")
    }
}

/// `Service` for `@org.example.Service("name")`.
fn java_annotation_simple_name(annotation: &JavaNode) -> String {
    let text = annotation.text().to_string();
    text.trim_start_matches('@')
        .split('(')
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn extract_java_bean_return_new_type(method_node: &JavaNode) -> Option<String> {
    let body = method_node
        .children()
        .find(|c| c.kind() == JavaKind::BLOCK_STMT)?;
    for ret in body.descendants() {
        if ret.kind() != JavaKind::RETURN_STMT {
            continue;
        }
        for new_expr in ret.descendants() {
            if new_expr.kind() == JavaKind::NEW_EXPR {
                if let Some(ct) = new_expr
                    .children()
                    .find(|c| c.kind() == JavaKind::CLASS_TYPE)
                {
                    return simple_class_type_name(&ct);
                }
            }
        }
    }
    None
}

fn extract_java_method_return_type(method_node: &JavaNode) -> Option<(String, ReturnTypeInfo)> {
    let mut ret_type: Option<ReturnTypeInfo> = None;
    let mut method_name: Option<String> = None;

    for elem in method_node.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Node(n) => {
                if n.kind() == JavaKind::CLASS_TYPE && ret_type.is_none() {
                    if let Some(raw) = simple_class_type_name(&n) {
                        let type_arg = extract_first_java_type_arg(&n);
                        ret_type = Some(ReturnTypeInfo {
                            raw_type: raw,
                            type_arg,
                        });
                    }
                } else if n.kind() == JavaKind::PRIMITIVE_TYPE && ret_type.is_none() {
                    let raw = n.text().to_string().trim().to_string();
                    if raw != "void" && !raw.is_empty() {
                        ret_type = Some(ReturnTypeInfo {
                            raw_type: raw,
                            type_arg: None,
                        });
                    }
                } else if n.kind() == JavaKind::PARAM_LIST || n.kind() == JavaKind::BLOCK_STMT {
                    break;
                }
            }
            rowan::NodeOrToken::Token(tok) => {
                if tok.kind() == JavaKind::IDENT && ret_type.is_some() && method_name.is_none() {
                    method_name = Some(tok.text().to_string());
                }
            }
        }
    }

    Some((method_name?, ret_type?))
}

/// Extract the first simple generic type argument from a `CLASS_TYPE` node
/// (e.g., `Optional<String>` -> `Some("String")`, `List<Owner>` -> `Some("Owner")`).
#[must_use]
pub fn extract_first_java_type_arg(class_type: &JavaNode) -> Option<String> {
    let type_args = class_type
        .children()
        .find(|c| c.kind() == JavaKind::TYPE_ARGS)?;
    let inner_ct = type_args
        .descendants()
        .find(|d| d.kind() == JavaKind::CLASS_TYPE)?;
    simple_class_type_name(&inner_ct)
}

fn extract_java_class_fields(class_node: &JavaNode) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    for child in class_node.children() {
        if child.kind() != JavaKind::FIELD_DECL {
            continue;
        }
        let Some(ty) = child
            .children()
            .find(|c| c.kind() == JavaKind::CLASS_TYPE)
            .and_then(|ct| simple_class_type_name(&ct))
        else {
            continue;
        };
        let mut past_type = false;
        for elem in child.children_with_tokens() {
            match elem {
                rowan::NodeOrToken::Node(n)
                    if matches!(
                        n.kind(),
                        JavaKind::CLASS_TYPE | JavaKind::ARRAY_TYPE | JavaKind::PRIMITIVE_TYPE
                    ) =>
                {
                    past_type = true;
                }
                rowan::NodeOrToken::Token(tok) => {
                    if tok.kind() == JavaKind::EQ || tok.kind() == JavaKind::SEMICOLON {
                        break;
                    }
                    if past_type && tok.kind() == JavaKind::IDENT {
                        fields.insert(tok.text().to_string(), ty.clone());
                    }
                }
                rowan::NodeOrToken::Node(_) => {}
            }
        }
    }
    fields
}

/// Fast lightweight parameter-to-sink extractor for Java methods.
///
/// Tracks which local variables depend on each parameter index `i` (propagating through
/// local variable initializers and assignments, clearing on sanitizers) and records any
/// registered sink call whose arguments reference parameter `i` or its derived locals.
fn extract_java_method_param_sinks(
    scanner: &SecurityScanner,
    path: &Path,
    lines: &crate::anchor::LineTable<'_>,
    class_name: &str,
    field_types: &HashMap<String, String>,
    method_node: &JavaNode,
    out: &mut Vec<((String, String), ParamSinkSummary)>,
) {
    let Some(body) = method_node
        .children()
        .find(|c| c.kind() == JavaKind::BLOCK_STMT)
    else {
        return;
    };

    // Extract method name and parameters.
    let mut method_name: Option<String> = None;
    let mut params: Vec<(String, Option<String>)> = Vec::new();
    for elem in method_node.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Token(tok) if tok.kind() == JavaKind::IDENT => {
                method_name = Some(tok.text().to_string());
            }
            rowan::NodeOrToken::Node(n) if n.kind() == JavaKind::PARAM_LIST => {
                for p in n.children() {
                    if p.kind() != JavaKind::PARAM {
                        continue;
                    }
                    let ty = p
                        .children()
                        .find(|c| c.kind() == JavaKind::CLASS_TYPE)
                        .and_then(|ct| simple_class_type_name(&ct));
                    let name = p
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                        .filter(|t| t.kind() == JavaKind::IDENT)
                        .last()
                        .map(|t| t.text().to_string());
                    if let Some(n) = name {
                        params.push((n, ty));
                    }
                }
                break;
            }
            _ => {}
        }
    }
    let Some(method_name) = method_name else {
        return;
    };
    if params.is_empty() {
        return;
    }

    // Track variable -> set of parameter indices flowing into it, plus local var types and
    // per-vulnerability sanitizer masks.
    let mut var_origins: HashMap<String, Vec<usize>> = HashMap::new();
    let mut var_types: HashMap<String, String> = field_types.clone();
    let mut var_sanitized: HashMap<String, VulnTypes> = HashMap::new();
    for (idx, (p_name, p_ty)) in params.iter().enumerate() {
        var_origins.insert(p_name.clone(), vec![idx]);
        if let Some(ty) = p_ty {
            var_types.insert(p_name.clone(), ty.clone());
        }
    }

    // Single linear pass over statements/expressions in body.
    for desc in body.descendants() {
        match desc.kind() {
            JavaKind::LOCAL_VAR_DECL => {
                let decl_ty = desc
                    .children()
                    .find(|c| c.kind() == JavaKind::CLASS_TYPE)
                    .and_then(|ct| simple_class_type_name(&ct));
                let mut var_name = None;
                let mut saw_eq = false;
                let mut init_node = None;
                for elem in desc.children_with_tokens() {
                    match elem {
                        rowan::NodeOrToken::Token(t) if t.kind() == JavaKind::EQ => {
                            saw_eq = true;
                        }
                        rowan::NodeOrToken::Token(t) if !saw_eq && t.kind() == JavaKind::IDENT => {
                            var_name = Some(t.text().to_string());
                        }
                        rowan::NodeOrToken::Node(n)
                            if saw_eq
                                && crate::scanner::utilities::is_expr_kind(n.kind())
                                && init_node.is_none() =>
                        {
                            init_node = Some(n);
                        }
                        _ => {}
                    }
                }
                if let Some(vn) = var_name {
                    if let Some(ty) = decl_ty {
                        var_types.insert(vn.clone(), ty);
                    }
                    if let Some(init) = init_node {
                        let san = java_expr_top_level_sanitized_vulns(&init, scanner, &var_types);
                        if san == VulnTypes::all_vulns() {
                            var_origins.remove(&vn);
                            var_sanitized.insert(vn, san);
                        } else {
                            let origins = collect_referenced_param_origins(&init, &var_origins);
                            if !origins.is_empty() {
                                var_origins.insert(vn.clone(), origins);
                                if !san.is_empty() {
                                    var_sanitized.insert(vn, san);
                                }
                            }
                        }
                    }
                }
            }
            JavaKind::METHOD_CALL_EXPR => {
                let Some((recv_name, callee_method)) = parse_simple_java_call(&desc) else {
                    continue;
                };
                let recv_type = recv_name
                    .as_deref()
                    .and_then(|r| var_types.get(r).map(String::as_str).or(Some(r)));
                let Some(sink_pattern) = scanner
                    .sink_registry
                    .get_sink_pattern(recv_type, &callee_method)
                else {
                    continue;
                };
                let vuln_type = sink_pattern.vuln_type;
                // Skip Spring MVC model XSS in helper summary pass (handled by template analyzer).
                if vuln_type == VulnType::Xss
                    && matches!(callee_method.as_str(), "addAttribute" | "addObject" | "put")
                {
                    continue;
                }
                // Check vulnerable arguments (and receiver if tainted_receiver) of the sink call,
                // pruning any expression subtree sanitized for `vuln_type`.
                let Some(arg_list) = desc.children().find(|c| c.kind() == JavaKind::ARG_LIST)
                else {
                    continue;
                };
                let args: Vec<JavaNode> = arg_list
                    .children()
                    .filter(|c| crate::scanner::utilities::is_expr_kind(c.kind()))
                    .collect();

                let mut arg_origins = Vec::new();
                if sink_pattern.tainted_param_indices.is_empty() {
                    for arg in &args {
                        collect_unsanitized_java_param_origins(
                            arg,
                            vuln_type,
                            scanner,
                            &var_origins,
                            &var_types,
                            &var_sanitized,
                            &mut arg_origins,
                        );
                    }
                } else {
                    for &idx in &sink_pattern.tainted_param_indices {
                        if let Some(arg) = args.get(idx) {
                            collect_unsanitized_java_param_origins(
                                arg,
                                vuln_type,
                                scanner,
                                &var_origins,
                                &var_types,
                                &var_sanitized,
                                &mut arg_origins,
                            );
                        }
                    }
                }
                if sink_pattern.tainted_receiver {
                    if let Some(ref recv) = recv_name {
                        let is_sanitized = var_sanitized
                            .get(recv)
                            .is_some_and(|s| s.contains(VulnTypes::from_vuln_type(vuln_type)));
                        if !is_sanitized {
                            if let Some(idxs) = var_origins.get(recv) {
                                for &i in idxs {
                                    if !arg_origins.contains(&i) {
                                        arg_origins.push(i);
                                    }
                                }
                            }
                        }
                    }
                }
                if arg_origins.is_empty() {
                    continue;
                }
                let range = desc.text_range();
                let (start_line, start_col) = lines.line_col(range.start());
                let (end_line, end_col) = lines.line_col(range.end());
                let loc = Location {
                    file: path.to_path_buf(),
                    line: start_line,
                    column: start_col,
                    end_line,
                    end_column: end_col,
                };
                let snippet = desc.text().to_string();
                for param_index in arg_origins {
                    out.push((
                        (class_name.to_string(), method_name.clone()),
                        ParamSinkSummary {
                            param_index,
                            vuln_type,
                            callee_class: class_name.to_string(),
                            callee_method: method_name.clone(),
                            sink_location: loc.clone(),
                            sink_snippet: snippet.clone(),
                        },
                    ));
                }
            }
            _ => {}
        }
    }
}

fn parse_simple_java_call(call: &JavaNode) -> Option<(Option<String>, String)> {
    let mut idents = Vec::new();
    let mut has_dot = false;
    for elem in call.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Token(tok) => {
                if tok.kind() == JavaKind::DOT {
                    has_dot = true;
                } else if tok.kind() == JavaKind::IDENT {
                    idents.push(tok.text().to_string());
                }
            }
            rowan::NodeOrToken::Node(n) => {
                if n.kind() == JavaKind::ARG_LIST {
                    break;
                }
                if n.kind() == JavaKind::NAME_EXPR {
                    if let Some(tok) = n
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                        .find(|t| t.kind() == JavaKind::IDENT)
                    {
                        idents.push(tok.text().to_string());
                    }
                } else if n.kind() == JavaKind::FIELD_ACCESS_EXPR {
                    if let Some(tok) = n
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                        .filter(|t| t.kind() == JavaKind::IDENT)
                        .last()
                    {
                        idents.push(tok.text().to_string());
                    }
                } else if n.kind() == JavaKind::METHOD_CALL_EXPR {
                    // Chained call like `Runtime.getRuntime().exec(cmd)` or `ESAPI.encoder().encodeForHTML(x)`
                    let txt = n.text().to_string();
                    if txt.contains("getRuntime") {
                        idents.push("Runtime".to_string());
                    } else if txt.contains("getWriter") {
                        idents.push("PrintWriter".to_string());
                    } else if txt.contains("getOutputStream") {
                        idents.push("ServletOutputStream".to_string());
                    } else if txt.contains("ESAPI.encoder") || txt.contains(".encoder()") {
                        idents.push("Encoder".to_string());
                    }
                }
            }
        }
    }

    if has_dot && idents.len() >= 2 {
        let method = idents.pop()?;
        let recv = idents.pop();
        Some((recv, method))
    } else if !idents.is_empty() {
        let method = idents.pop()?;
        Some((None, method))
    } else {
        None
    }
}

fn java_call_sanitized_vulns(
    call: &JavaNode,
    scanner: &SecurityScanner,
    var_types: &HashMap<String, String>,
) -> VulnTypes {
    let Some((recv_name, method_name)) = parse_simple_java_call(call) else {
        return VulnTypes::empty();
    };
    let recv_type = recv_name
        .as_deref()
        .and_then(|r| var_types.get(r).map(String::as_str).or(Some(r)));

    // Numeric/UUID parsers neutralize all injection classes.
    if matches!(
        recv_type,
        Some(
            "Integer"
                | "Long"
                | "Short"
                | "Byte"
                | "Float"
                | "Double"
                | "BigInteger"
                | "BigDecimal"
                | "UUID"
        )
    ) && matches!(
        method_name.as_str(),
        "parseInt"
            | "parseLong"
            | "parseShort"
            | "parseByte"
            | "parseFloat"
            | "parseDouble"
            | "valueOf"
            | "decode"
            | "fromString"
    ) {
        return VulnTypes::all_vulns();
    }

    if let Some(san) = scanner
        .sanitizer_registry
        .is_sanitizer(recv_type, &method_name)
    {
        return san;
    }
    if let Some(san) = scanner.sanitizer_registry.is_sanitizer(None, &method_name) {
        return san;
    }
    detect_inline_sanitizer_vulns(&format!("{method_name}("))
}

fn java_expr_top_level_sanitized_vulns(
    expr: &JavaNode,
    scanner: &SecurityScanner,
    var_types: &HashMap<String, String>,
) -> VulnTypes {
    if expr.kind() == JavaKind::METHOD_CALL_EXPR {
        return java_call_sanitized_vulns(expr, scanner, var_types);
    }
    if expr.kind() == JavaKind::PAREN_EXPR {
        if let Some(inner) = expr
            .children()
            .find(|c| crate::scanner::utilities::is_expr_kind(c.kind()))
        {
            return java_expr_top_level_sanitized_vulns(&inner, scanner, var_types);
        }
    }
    VulnTypes::empty()
}

fn collect_unsanitized_java_param_origins(
    node: &JavaNode,
    vuln_type: VulnType,
    scanner: &SecurityScanner,
    var_origins: &HashMap<String, Vec<usize>>,
    var_types: &HashMap<String, String>,
    var_sanitized: &HashMap<String, VulnTypes>,
    out: &mut Vec<usize>,
) {
    if node.kind() == JavaKind::METHOD_CALL_EXPR {
        let san = java_call_sanitized_vulns(node, scanner, var_types);
        if san.contains(VulnTypes::from_vuln_type(vuln_type)) {
            return;
        }
    }

    for elem in node.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Node(child) => {
                collect_unsanitized_java_param_origins(
                    &child,
                    vuln_type,
                    scanner,
                    var_origins,
                    var_types,
                    var_sanitized,
                    out,
                );
            }
            rowan::NodeOrToken::Token(tok) if tok.kind() == JavaKind::IDENT => {
                let name = tok.text();
                let is_sanitized = var_sanitized
                    .get(name)
                    .is_some_and(|s| s.contains(VulnTypes::from_vuln_type(vuln_type)));
                if !is_sanitized {
                    if let Some(idxs) = var_origins.get(name) {
                        for &i in idxs {
                            if !out.contains(&i) {
                                out.push(i);
                            }
                        }
                    }
                }
            }
            rowan::NodeOrToken::Token(_) => {}
        }
    }
}

fn collect_referenced_param_origins(
    node: &JavaNode,
    var_origins: &HashMap<String, Vec<usize>>,
) -> Vec<usize> {
    let mut found = Vec::new();
    for tok in node
        .descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
    {
        if tok.kind() == JavaKind::IDENT {
            if let Some(idxs) = var_origins.get(tok.text()) {
                for &i in idxs {
                    if !found.contains(&i) {
                        found.push(i);
                    }
                }
            }
        }
    }
    found
}

// ============================================================================
// Kotlin file semantic extraction (hierarchy, DI beans, return types,
// cross-language param-to-sink & return-taint summaries)
// ============================================================================

/// Text of the nodes of one Kotlin file.
///
/// Nested calls and properties repeat the text of everything inside them, so
/// it is read from the source rather than put together from the tree.
struct KotlinText<'a> {
    source: &'a str,
    /// Whether the tree covers all of `source`, which makes offsets match.
    is_lossless: bool,
}

impl<'a> KotlinText<'a> {
    fn new(source: &'a str, root: &KtNode) -> Self {
        Self {
            source,
            is_lossless: usize::from(root.text_range().len()) == source.len(),
        }
    }

    fn of(&self, node: &KtNode) -> Cow<'a, str> {
        let range = node.text_range();
        self.source
            .get(range.start().into()..range.end().into())
            .filter(|_| self.is_lossless)
            .map_or_else(|| Cow::Owned(node.text().to_string()), Cow::Borrowed)
    }
}

fn extract_kotlin_file(
    scanner: &SecurityScanner,
    path: &Path,
    source: &str,
) -> FileSemanticContribution {
    let mut contrib = FileSemanticContribution::default();
    let parse_tree = hyperion_kotlin::parse(source);
    let root = KtNode::new_root(parse_tree.green_node);
    let lines = crate::anchor::LineTable::new(source);
    let text = KotlinText::new(source, &root);

    // Top-level Kotlin file class name (JVM convention: `Foo.kt` -> `FooKt`).
    let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("File");
    let top_level_class = format!("{file_stem}Kt");

    // Extract top-level functions (callable from Java as `FooKt.fn(...)` or from Kotlin as `fn(...)`).
    for child in root.children() {
        if child.kind() == KtKind::FUNCTION_DECL {
            extract_kotlin_function_semantics(
                scanner,
                path,
                &lines,
                &text,
                &top_level_class,
                &HashMap::new(),
                &child,
                &mut contrib,
            );
            // Also register under empty/wildcard class name `""` for unqualified Kotlin calls.
            extract_kotlin_function_semantics(
                scanner,
                path,
                &lines,
                &text,
                "",
                &HashMap::new(),
                &child,
                &mut contrib,
            );
        }
    }

    // Extract classes, interfaces, and objects.
    for desc in root.descendants() {
        if !matches!(
            desc.kind(),
            KtKind::CLASS_DECL | KtKind::INTERFACE_DECL | KtKind::OBJECT_DECL
        ) {
            continue;
        }
        let Some(rec) = extract_kotlin_type_record(&desc) else {
            continue;
        };
        let class_name = rec.name.clone();
        let prop_types = extract_kotlin_class_properties(&desc);

        // Extract methods inside `CLASS_BODY` (and `COMPANION_OBJECT`).
        if let Some(body) = desc.children().find(|c| c.kind() == KtKind::CLASS_BODY) {
            for member in body.children() {
                if member.kind() == KtKind::FUNCTION_DECL && !rec.is_interface {
                    extract_kotlin_function_semantics(
                        scanner,
                        path,
                        &lines,
                        &text,
                        &class_name,
                        &prop_types,
                        &member,
                        &mut contrib,
                    );
                } else if member.kind() == KtKind::COMPANION_OBJECT {
                    for comp_child in member.descendants() {
                        if comp_child.kind() == KtKind::FUNCTION_DECL {
                            extract_kotlin_function_semantics(
                                scanner,
                                path,
                                &lines,
                                &text,
                                &class_name,
                                &prop_types,
                                &comp_child,
                                &mut contrib,
                            );
                        }
                    }
                }
            }
        }

        contrib.types.push(rec);
    }

    contrib
}

fn extract_kotlin_type_record(node: &KtNode) -> Option<TypeRecord> {
    let is_interface = node.kind() == KtKind::INTERFACE_DECL;
    let body_start = node
        .children()
        .find(|c| c.kind() == KtKind::CLASS_BODY)
        .map(|b| b.text_range().start());

    let mut name: Option<String> = None;
    let mut seen_decl_kw = false;
    let mut seen_colon = false;
    let mut direct_supertypes = Vec::new();
    let mut is_abstract = false;

    for elem in node.children_with_tokens() {
        if let Some(bs) = body_start {
            if elem.text_range().start() >= bs {
                break;
            }
        }
        match elem {
            rowan::NodeOrToken::Token(tok) => match tok.kind() {
                KtKind::CLASS_KW | KtKind::INTERFACE_KW | KtKind::OBJECT_KW => {
                    seen_decl_kw = true;
                }
                KtKind::COLON if name.is_some() => {
                    seen_colon = true;
                }
                KtKind::IDENT if seen_decl_kw && name.is_none() => {
                    name = Some(tok.text().to_string());
                }
                _ => {}
            },
            rowan::NodeOrToken::Node(child) => {
                if child.kind() == KtKind::MODIFIERS {
                    if child.text().to_string().contains("abstract") {
                        is_abstract = true;
                    }
                } else if seen_colon && child.kind() == KtKind::TYPE_REF {
                    if let Some(sup) = kotlin_simple_type_name(&child) {
                        if !direct_supertypes.contains(&sup) {
                            direct_supertypes.push(sup);
                        }
                    }
                }
            }
        }
    }

    let name = name?;
    let header_text: String = node
        .children()
        .take_while(|c| c.kind() != KtKind::CLASS_BODY)
        .map(|c| c.text().to_string())
        .collect::<Vec<_>>()
        .join(" ");

    let is_spring_bean = header_text.contains("@Service")
        || header_text.contains("@Repository")
        || header_text.contains("@Component")
        || header_text.contains("@Controller")
        || header_text.contains("@RestController");
    let is_primary = header_text.contains("@Primary");

    let mut qualifiers = Vec::new();
    if let Some(idx) = header_text.find("@Qualifier") {
        if let Some(q) = extract_first_quoted(&header_text[idx..]) {
            qualifiers.push(q);
        }
    }

    Some(TypeRecord {
        name,
        is_interface,
        is_abstract,
        direct_supertypes,
        is_spring_bean,
        is_primary,
        qualifiers,
    })
}

fn extract_kotlin_class_properties(class_node: &KtNode) -> HashMap<String, String> {
    let mut out = HashMap::new();
    // Primary constructor properties (`class Foo(private val jdbc: JdbcTemplate)`).
    if let Some(param_list) = class_node
        .children()
        .find(|c| c.kind() == KtKind::PARAMETER_LIST)
    {
        for p in param_list.children() {
            if p.kind() == KtKind::PARAMETER {
                if let Some((name, Some(ty))) = kotlin_param_name_and_type(&p) {
                    out.insert(name, ty);
                }
            }
        }
    }
    // Class body properties.
    if let Some(body) = class_node
        .children()
        .find(|c| c.kind() == KtKind::CLASS_BODY)
    {
        for member in body.children() {
            if member.kind() == KtKind::PROPERTY_DECL {
                if let Some((name, Some(ty))) = kotlin_prop_name_and_type(&member) {
                    out.insert(name, ty);
                }
            }
        }
    }
    out
}

fn extract_kotlin_function_semantics(
    scanner: &SecurityScanner,
    path: &Path,
    lines: &crate::anchor::LineTable<'_>,
    text: &KotlinText<'_>,
    class_name: &str,
    prop_types: &HashMap<String, String>,
    func: &KtNode,
    contrib: &mut FileSemanticContribution,
) {
    let Some(fn_name) = kotlin_function_name(func) else {
        return;
    };
    let params = kotlin_function_params(func);

    // Record return type if declared (`fun foo(...): ReturnType`).
    if let Some(ret_info) = kotlin_function_return_type(func) {
        if !class_name.is_empty() {
            contrib
                .method_returns
                .push(((class_name.to_string(), fn_name.clone()), ret_info));
        }
    }

    // Track parameter origins through local properties and check sinks + return expressions.
    let mut var_origins: HashMap<String, Vec<usize>> = HashMap::new();
    let mut var_types: HashMap<String, String> = prop_types.clone();
    let mut var_sanitized: HashMap<String, VulnTypes> = HashMap::new();
    for (idx, (p_name, p_ty)) in params.iter().enumerate() {
        var_origins.insert(p_name.clone(), vec![idx]);
        if let Some(ty) = p_ty {
            var_types.insert(p_name.clone(), ty.clone());
        }
    }

    // Walk local property declarations inside function body.
    for desc in func.descendants() {
        if desc.kind() == KtKind::PROPERTY_DECL {
            if let Some((prop_name, prop_ty)) = kotlin_prop_name_and_type(&desc) {
                if let Some(ty) = prop_ty {
                    var_types.insert(prop_name.clone(), ty);
                }
                if let Some((_, rhs)) = text.of(&desc).split_once('=') {
                    let origins = collect_kt_ident_origins(rhs, &var_origins);
                    if !origins.is_empty() {
                        var_origins.insert(prop_name.clone(), origins);
                        let san = detect_inline_sanitizer_vulns(rhs);
                        if !san.is_empty() {
                            var_sanitized.insert(prop_name, san);
                        }
                    }
                }
            }
        }
    }

    // 1. Parameter-to-sink extraction for calls inside this Kotlin function.
    for desc in func.descendants() {
        if desc.kind() != KtKind::CALL_EXPR {
            continue;
        }
        let call_text = text.of(&desc);
        let Some((recv, callee_method, args_text)) = split_kotlin_call_text(&call_text) else {
            continue;
        };
        let recv_type = recv
            .as_deref()
            .and_then(|r| var_types.get(r).map(String::as_str).or(Some(r)));
        let Some(vuln_type) = scanner.sink_registry.is_sink(recv_type, &callee_method) else {
            continue;
        };
        let vuln_mask = VulnTypes::from_vuln_type(vuln_type);
        let mut arg_origins = Vec::new();
        for ident in extract_kt_idents(&args_text) {
            if var_sanitized
                .get(&ident)
                .is_some_and(|s| s.contains(vuln_mask))
            {
                continue;
            }
            if let Some(idxs) = var_origins.get(&ident) {
                for &i in idxs {
                    if !arg_origins.contains(&i) {
                        arg_origins.push(i);
                    }
                }
            }
        }
        if arg_origins.is_empty() {
            continue;
        }
        // Skip if sanitized inline for this vuln type.
        if detect_inline_sanitizer_vulns(&args_text).contains(vuln_mask) {
            continue;
        }
        let range = desc.text_range();
        let (start_line, start_col) = lines.line_col(range.start());
        let (end_line, end_col) = lines.line_col(range.end());
        let loc = Location {
            file: path.to_path_buf(),
            line: start_line,
            column: start_col,
            end_line,
            end_column: end_col,
        };
        for param_index in arg_origins {
            contrib.param_sinks.push((
                (class_name.to_string(), fn_name.clone()),
                ParamSinkSummary {
                    param_index,
                    vuln_type,
                    callee_class: class_name.to_string(),
                    callee_method: fn_name.clone(),
                    sink_location: loc.clone(),
                    sink_snippet: call_text.to_string(),
                },
            ));
        }
    }

    // 2. Return-taint summary for cross-file / cross-language Java <-> Kotlin return values.
    let mut returned_origins: Vec<usize> = Vec::new();
    let mut returned_sanitized: Option<VulnTypes> = None;
    let mut saw_return = false;

    // Expression-body function: `fun clean(s: String) = HtmlUtils.htmlEscape(s)`
    let has_block = func.children().any(|c| c.kind() == KtKind::BLOCK);
    if has_block {
        for desc in func.descendants() {
            if desc.kind() == KtKind::RETURN_EXPR {
                saw_return = true;
                let txt = text.of(&desc);
                let expr_txt = txt.trim_start_matches("return").trim();
                let origins = collect_kt_ident_origins(expr_txt, &var_origins);
                for i in origins {
                    if !returned_origins.contains(&i) {
                        returned_origins.push(i);
                    }
                }
                let mut san = detect_inline_sanitizer_vulns(expr_txt);
                for ident in extract_kt_idents(expr_txt) {
                    if let Some(vs) = var_sanitized.get(&ident) {
                        san |= *vs;
                    }
                }
                returned_sanitized = Some(match returned_sanitized {
                    Some(prev) => prev & san,
                    None => san,
                });
            }
        }
    } else if let Some((_, rhs)) = text.of(func).split_once('=') {
        saw_return = true;
        let origins = collect_kt_ident_origins(rhs, &var_origins);
        for i in origins {
            if !returned_origins.contains(&i) {
                returned_origins.push(i);
            }
        }
        let san = detect_inline_sanitizer_vulns(rhs);
        returned_sanitized = Some(san);
    }

    if saw_return {
        let behavior = if returned_origins.is_empty() {
            TaintBehavior::AlwaysClean
        } else if returned_origins.len() == 1 {
            TaintBehavior::PropagatesArg {
                arg_index: returned_origins[0],
            }
        } else {
            TaintBehavior::CombinesArgs {
                arg_indices: returned_origins,
            }
        };
        let cls_opt = if class_name.is_empty() {
            None
        } else {
            Some(class_name)
        };
        let mut summary = MethodSummary::exact(&fn_name, cls_opt, behavior);
        if let Some(san) = returned_sanitized {
            if san == VulnTypes::all_vulns() {
                summary.taint_behavior = TaintBehavior::AlwaysClean;
            } else {
                summary.sanitized_for = san;
            }
        }
        contrib
            .kotlin_summaries
            .push(((class_name.to_string(), fn_name), summary));
    }
}

fn kotlin_simple_type_name(type_ref: &KtNode) -> Option<String> {
    let raw = type_ref.text().to_string();
    let before_generics = raw.split('<').next().unwrap_or(&raw);
    let before_args = before_generics.split('(').next().unwrap_or(before_generics);
    let trimmed = before_args.trim().trim_end_matches('?').trim();
    let simple = trimmed.rsplit('.').next()?.trim();
    if simple.is_empty() {
        None
    } else {
        Some(simple.to_string())
    }
}

fn kotlin_function_name(func: &KtNode) -> Option<String> {
    let mut seen_fun = false;
    for elem in func.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if tok.kind() == KtKind::FUN_KW {
                seen_fun = true;
            } else if seen_fun && tok.kind() == KtKind::IDENT {
                return Some(tok.text().to_string());
            }
        } else if let Some(n) = elem.as_node() {
            if n.kind() == KtKind::PARAMETER_LIST {
                break;
            }
        }
    }
    None
}

fn kotlin_function_params(func: &KtNode) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let Some(plist) = func.children().find(|c| c.kind() == KtKind::PARAMETER_LIST) else {
        return out;
    };
    for p in plist.children() {
        if p.kind() == KtKind::PARAMETER {
            if let Some(pair) = kotlin_param_name_and_type(&p) {
                out.push(pair);
            }
        }
    }
    out
}

fn kotlin_param_name_and_type(param: &KtNode) -> Option<(String, Option<String>)> {
    let mut name = None;
    for elem in param.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if tok.kind() == KtKind::COLON {
                break;
            }
            if tok.kind() == KtKind::IDENT {
                name = Some(tok.text().to_string());
            }
        }
    }
    let ty = param
        .children()
        .find(|c| c.kind() == KtKind::TYPE_REF)
        .and_then(|tr| kotlin_simple_type_name(&tr));
    Some((name?, ty))
}

fn kotlin_prop_name_and_type(prop: &KtNode) -> Option<(String, Option<String>)> {
    let mut seen_kw = false;
    let mut name = None;
    for elem in prop.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if matches!(tok.kind(), KtKind::VAL_KW | KtKind::VAR_KW) {
                seen_kw = true;
            } else if seen_kw && tok.kind() == KtKind::IDENT && name.is_none() {
                name = Some(tok.text().to_string());
            } else if tok.kind() == KtKind::EQ {
                break;
            }
        }
    }
    let ty = prop
        .children()
        .find(|c| c.kind() == KtKind::TYPE_REF)
        .and_then(|tr| kotlin_simple_type_name(&tr));
    Some((name?, ty))
}

fn kotlin_function_return_type(func: &KtNode) -> Option<ReturnTypeInfo> {
    let mut past_params = false;
    for elem in func.children_with_tokens() {
        if let Some(n) = elem.as_node() {
            if n.kind() == KtKind::PARAMETER_LIST {
                past_params = true;
            } else if past_params && n.kind() == KtKind::TYPE_REF {
                let raw = kotlin_simple_type_name(n)?;
                let text = n.text().to_string();
                let type_arg = text.split('<').nth(1).and_then(|rest| {
                    let arg = rest.split(['>', ',']).next()?.trim().trim_end_matches('?');
                    if arg.is_empty() {
                        None
                    } else {
                        Some(arg.rsplit('.').next().unwrap_or(arg).to_string())
                    }
                });
                return Some(ReturnTypeInfo {
                    raw_type: raw,
                    type_arg,
                });
            } else if n.kind() == KtKind::BLOCK {
                break;
            }
        }
    }
    None
}

fn split_kotlin_call_text(call_text: &str) -> Option<(Option<String>, String, String)> {
    let paren = call_text.find('(')?;
    let head = call_text[..paren].trim();
    let args = call_text[paren + 1..].trim_end_matches(')').to_string();
    if let Some((recv_part, method)) = head.rsplit_once('.') {
        let recv_clean = recv_part.trim().trim_end_matches('?').trim();
        let recv_ident = recv_clean
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Some((recv_ident, method.trim().to_string(), args))
    } else {
        Some((None, head.to_string(), args))
    }
}

fn extract_kt_idents(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            if cur
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty()
        && cur
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        out.push(cur);
    }
    out
}

fn collect_kt_ident_origins(text: &str, var_origins: &HashMap<String, Vec<usize>>) -> Vec<usize> {
    let mut out = Vec::new();
    for ident in extract_kt_idents(text) {
        if let Some(idxs) = var_origins.get(&ident) {
            for &i in idxs {
                if !out.contains(&i) {
                    out.push(i);
                }
            }
        }
    }
    out
}

fn detect_inline_sanitizer_vulns(expr_text: &str) -> VulnTypes {
    let mut san = VulnTypes::empty();
    if expr_text.contains(".toInt(")
        || expr_text.contains(".toIntOrNull(")
        || expr_text.contains(".toLong(")
        || expr_text.contains(".toLongOrNull(")
        || expr_text.contains("Integer.parseInt")
        || expr_text.contains("UUID.fromString")
    {
        return VulnTypes::all_vulns();
    }
    if expr_text.contains("htmlEscape(")
        || expr_text.contains("encodeForHTML(")
        || expr_text.contains("escapeHtml4(")
        || expr_text.contains("forHtml(")
    {
        san |= VulnTypes::XSS;
    }
    if expr_text.contains("encodeForSQL(") {
        san |= VulnTypes::SQL_INJECTION;
    }
    if expr_text.contains("encodeForLDAP(") {
        san |= VulnTypes::LDAP_INJECTION;
    }
    if expr_text.contains("encodeForXPath(") {
        san |= VulnTypes::XPATH_INJECTION;
    }
    san
}

fn extract_first_quoted(s: &str) -> Option<String> {
    let start = s.find('"')? + 1;
    let end = s[start..].find('"')?;
    let val = &s[start..start + end];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScanConfig;

    #[test]
    fn resolves_java_hierarchy_and_spring_di_primary_and_qualifier() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("UserRepo.java"),
            "public interface UserRepo { void deleteRaw(String name); }\n",
        )
        .expect("write");
        std::fs::write(
            dir.path().join("JdbcUserRepo.java"),
            r#"
            import org.springframework.stereotype.Repository;
            import org.springframework.context.annotation.Primary;
            import org.springframework.jdbc.core.JdbcTemplate;
            @Repository
            @Primary
            public class JdbcUserRepo implements UserRepo {
                private JdbcTemplate jdbcTemplate;
                public void deleteRaw(String name) {
                    jdbcTemplate.execute("DELETE FROM users WHERE name = '" + name + "'");
                }
            }
            "#,
        )
        .expect("write");
        std::fs::write(
            dir.path().join("MockUserRepo.java"),
            "public class MockUserRepo implements UserRepo { public void deleteRaw(String name) {} }\n",
        )
        .expect("write");

        let scanner = SecurityScanner::new(ScanConfig::default());
        let files = vec![
            dir.path().join("UserRepo.java"),
            dir.path().join("JdbcUserRepo.java"),
            dir.path().join("MockUserRepo.java"),
        ];
        let idx = WorkspaceSemanticIndex::from_files(&scanner, &files);

        assert!(idx.is_subtype_of("JdbcUserRepo", "UserRepo"));
        assert_eq!(
            idx.resolve_di_targets("UserRepo", None),
            vec!["JdbcUserRepo"]
        );

        let sinks = idx.param_sinks_for("UserRepo", "deleteRaw", None);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].vuln_type, VulnType::SqlInjection);
        assert_eq!(sinks[0].param_index, 0);
        assert_eq!(sinks[0].callee_class, "JdbcUserRepo");
    }

    #[test]
    fn resolves_cross_language_kotlin_service_param_sink_and_sanitizer_summary() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("KotlinQueryService.kt"),
            r#"
            @Service
            class KotlinQueryService(private val jdbcTemplate: JdbcTemplate) {
                fun searchRaw(term: String) {
                    jdbcTemplate.execute("SELECT * FROM items WHERE name = '$term'")
                }
                fun safeHtml(raw: String): String = HtmlUtils.htmlEscape(raw)
            }
            "#,
        )
        .expect("write");

        let scanner = SecurityScanner::new(ScanConfig::default());
        let files = vec![dir.path().join("KotlinQueryService.kt")];
        let idx = WorkspaceSemanticIndex::from_files(&scanner, &files);

        let sinks = idx.param_sinks_for("KotlinQueryService", "searchRaw", None);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].vuln_type, VulnType::SqlInjection);

        let san_summary = idx
            .kotlin_summaries
            .get(&("KotlinQueryService".to_string(), "safeHtml".to_string()))
            .expect("safeHtml summary");
        assert!(san_summary.sanitized_for.contains(VulnTypes::XSS));
    }
}
