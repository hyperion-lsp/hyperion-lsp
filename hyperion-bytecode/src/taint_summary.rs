// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Abstract JVM bytecode taint summary and transitive sink extractor.
//!
//! Analyzes compiled `.class` files and `.jar` archives directly in Rust (without a JVM)
//! using a bounded monotone dataflow fixpoint over decoded `cafebabe` opcodes.
//!
//! For every concrete method in a class or JAR, this module computes:
//! - Parameter-to-return taint propagation masks (`param_to_return_mask`)
//! - Parameter-to-receiver (`this`) taint mutation masks (`param_to_receiver_mask`)
//! - Constant/clean-return classification (`is_pure_constant_return`)
//! - Direct and multi-hop transitive flows from method parameters or `this` into
//!   dangerous JVM sinks (SQL, OS commands, file paths, SSRF, XXE, JNDI/EL/ScriptEngine,
//!   deserialization, LDAP, open redirect, XSS).

use cafebabe::attributes::AttributeData;
use cafebabe::bytecode::{ByteCode, Opcode};
use cafebabe::descriptors::{FieldType, MethodDescriptor, ReturnDescriptor};
use cafebabe::{ClassFile, MethodAccessFlags, MethodInfo};
use hashbrown::{Equivalent, HashMap, HashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

/// Bit reserved in taint bitmasks for `this` (the receiver of an instance method).
pub const RECEIVER_TAINT_BIT: u64 = 1u64 << 62;

/// Mask covering all logical parameter bits (`0..=61`).
pub const PARAM_TAINT_MASK: u64 = (1u64 << 62) - 1;

/// Maximum number of classes analyzed per JAR by default to keep IDE indexing bounded.
pub const DEFAULT_MAX_CLASSES_PER_JAR: usize = 8_192;

/// Maximum fixpoint passes across methods in a single JAR/batch for transitive summary discovery.
const MAX_INTERPROCEDURAL_PASSES: usize = 3;

/// Security sink category detected inside JVM bytecode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BytecodeSinkKind {
    SqlInjection,
    CommandInjection,
    PathTraversal,
    Ssrf,
    Xxe,
    LdapInjection,
    Deserialization,
    CodeInjection,
    Xss,
    OpenRedirect,
    TemplateInjection,
    LogInjection,
}

/// Flow from one or more method parameters (or `this`) into a dangerous JVM sink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BytecodeSinkFlow {
    /// Category of vulnerability triggered at the sink.
    pub sink_kind: BytecodeSinkKind,
    /// 0-based logical parameter indices (excluding `this`) that flow into the sink.
    pub param_indices: Vec<usize>,
    /// True if `this` (or a field of `this`) flows into the sink.
    pub taints_from_receiver: bool,
    /// Target sink call chain description (e.g., `java/sql/Statement.executeQuery`).
    pub sink_target: String,
}

/// Taint propagation and sink summary extracted from a single JVM method's bytecode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BytecodeMethodSummary {
    /// JVM internal class name (e.g., `com/acme/QueryUtil`).
    pub class_internal_name: String,
    /// Dotted binary/source class name (e.g., `com.acme.QueryUtil`).
    pub class_fqn: String,
    /// Simple class name (e.g., `QueryUtil`).
    pub class_simple_name: String,
    /// Method name (e.g., `wrapQuery`, `<init>`).
    pub method_name: String,
    /// Raw JVM method descriptor (e.g., `(Ljava/lang/String;)Ljava/lang/String;`).
    pub descriptor: String,
    /// Whether the method is `static`.
    pub is_static: bool,
    /// Number of logical parameters (excluding `this`).
    pub param_count: usize,
    /// True if the method returns `void`.
    pub returns_void: bool,
    /// True if the method returns a primitive numeric/boolean/char type.
    pub returns_primitive_safe: bool,
    /// Bitmask of inputs flowing to the return value.
    /// Bits `0..=61` correspond to logical parameters; `RECEIVER_TAINT_BIT` corresponds to `this`.
    pub param_to_return_mask: u64,
    /// Bitmask of logical parameters (`0..=61`) stored into `this` fields or mutating `this`.
    pub param_to_receiver_mask: u64,
    /// True if the method returns a value that never depends on any parameter or `this`.
    pub is_pure_constant_return: bool,
    /// Dangerous sink flows discovered directly or transitively inside this method.
    pub sink_flows: Vec<BytecodeSinkFlow>,
}

impl BytecodeMethodSummary {
    /// Logical parameter indices (`0..param_count`) that flow into the return value.
    #[must_use]
    pub fn return_param_indices(&self) -> Vec<usize> {
        mask_to_param_indices(self.param_to_return_mask, self.param_count)
    }

    /// True if `this` flows into the return value.
    #[must_use]
    pub const fn propagates_receiver_to_return(&self) -> bool {
        (self.param_to_return_mask & RECEIVER_TAINT_BIT) != 0
    }

    /// Logical parameter indices (`0..param_count`) that taint `this`.
    #[must_use]
    pub fn receiver_tainting_param_indices(&self) -> Vec<usize> {
        mask_to_param_indices(self.param_to_receiver_mask, self.param_count)
    }
}

/// Aggregated result of analyzing a JAR or set of `.class` files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BytecodeTaintReport {
    /// Number of class files successfully parsed and analyzed.
    pub classes_analyzed: usize,
    /// Number of class files skipped (parse failure, module-info, or limit exceeded).
    pub classes_skipped: usize,
    /// Extracted method summaries.
    pub summaries: Vec<BytecodeMethodSummary>,
}

/// Key identifying a method in the intra-JAR summary table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MethodKey {
    owner: String,
    name: String,
    descriptor: String,
}

/// Borrowed [`MethodKey`]. The field order matches, so both hash alike.
#[derive(Hash)]
struct MethodKeyRef<'a> {
    owner: &'a str,
    name: &'a str,
    descriptor: &'a str,
}

impl Equivalent<MethodKey> for MethodKeyRef<'_> {
    fn equivalent(&self, key: &MethodKey) -> bool {
        self.owner == key.owner && self.name == key.name && self.descriptor == key.descriptor
    }
}

/// Owner and name of a method, whatever its descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MethodName {
    owner: String,
    name: String,
}

/// Borrowed [`MethodName`]. The field order matches, so both hash alike.
#[derive(Hash)]
struct MethodNameRef<'a> {
    owner: &'a str,
    name: &'a str,
}

impl Equivalent<MethodName> for MethodNameRef<'_> {
    fn equivalent(&self, key: &MethodName) -> bool {
        self.owner == key.owner && self.name == key.name
    }
}

/// Summaries of the methods analyzed so far in one batch.
#[derive(Default)]
struct SummaryTable {
    exact: HashMap<MethodKey, BytecodeMethodSummary>,
    /// Union over all overloads, for calls whose exact descriptor differs
    /// slightly (e.g. covariant bridges).
    by_name: HashMap<MethodName, BytecodeMethodSummary>,
}

impl SummaryTable {
    fn callee(&self, owner: &str, name: &str, descriptor: &str) -> Option<&BytecodeMethodSummary> {
        self.exact
            .get(&MethodKeyRef {
                owner,
                name,
                descriptor,
            })
            .or_else(|| self.by_name.get(&MethodNameRef { owner, name }))
    }

    fn insert(&mut self, key: MethodKey, summary: BytecodeMethodSummary) -> MethodName {
        let name = MethodName {
            owner: key.owner.clone(),
            name: key.name.clone(),
        };
        self.by_name
            .entry(name.clone())
            .and_modify(|existing| merge_summaries(existing, &summary))
            .or_insert_with(|| summary.clone());
        self.exact.insert(key, summary);
        name
    }
}

/// Abstract value on the JVM operand stack or in a local variable slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AbstractVal {
    /// Bitmask of taint origins (`0..=61` = params, bit 62 = `this`).
    mask: u64,
    /// True for JVM category-2 computational types (`long`, `double`).
    is_cat2: bool,
    /// Optional allocation/object identity to track `new T; dup; invokespecial <init>` and
    /// in-place mutations (`StringBuilder.append`, `List.add`, `Map.put`).
    obj_id: Option<u32>,
}

impl AbstractVal {
    const CLEAN: Self = Self {
        mask: 0,
        is_cat2: false,
        obj_id: None,
    };

    const CLEAN_CAT2: Self = Self {
        mask: 0,
        is_cat2: true,
        obj_id: None,
    };

    const fn with_mask(mask: u64, is_cat2: bool) -> Self {
        Self {
            mask,
            is_cat2,
            obj_id: None,
        }
    }

    fn join(&mut self, other: Self) -> bool {
        let new_mask = self.mask | other.mask;
        let new_obj = if self.obj_id == other.obj_id {
            self.obj_id
        } else {
            self.obj_id.or(other.obj_id)
        };
        let changed = new_mask != self.mask || new_obj != self.obj_id;
        self.mask = new_mask;
        self.obj_id = new_obj;
        changed
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AbstractState {
    locals: Vec<AbstractVal>,
    stack: Vec<AbstractVal>,
}

impl AbstractState {
    /// `*self = other.clone()`, reusing the buffers of `self`.
    fn copy_from(&mut self, other: &Self) {
        self.locals.clone_from(&other.locals);
        self.stack.clone_from(&other.stack);
    }

    fn join_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        if self.locals.len() < other.locals.len() {
            self.locals.resize(other.locals.len(), AbstractVal::CLEAN);
            changed = true;
        }
        for (dst, src) in self.locals.iter_mut().zip(other.locals.iter()) {
            if dst.join(*src) {
                changed = true;
            }
        }

        // Stack height should match at verified merge points; if bytecode is
        // unusual, join overlapping slots conservatively.
        if self.stack.len() < other.stack.len() {
            self.stack.resize(other.stack.len(), AbstractVal::CLEAN);
            changed = true;
        }
        for (dst, src) in self.stack.iter_mut().zip(other.stack.iter()) {
            if dst.join(*src) {
                changed = true;
            }
        }
        changed
    }

    fn propagate_obj_taint(&mut self, obj_id: u32, extra_mask: u64) {
        if extra_mask == 0 {
            return;
        }
        for v in &mut self.stack {
            if v.obj_id == Some(obj_id) {
                v.mask |= extra_mask;
            }
        }
        for v in &mut self.locals {
            if v.obj_id == Some(obj_id) {
                v.mask |= extra_mask;
            }
        }
    }
}

/// Analyze a single `.class` file's raw bytes and extract taint summaries for its methods.
pub fn analyze_class_bytes(bytes: &[u8]) -> Result<Vec<BytecodeMethodSummary>, String> {
    let report = analyze_class_batch(&[bytes]);
    if report.classes_analyzed == 0 {
        return Err("Failed to parse class file".to_string());
    }
    Ok(report.summaries)
}

/// Analyze a batch of `.class` byte buffers with multi-pass intra-batch fixpoint propagation.
///
/// Multi-pass analysis automatically discovers transitive helper chains across classes in
/// the same batch (e.g., `Service.findUser(u) -> QueryHelper.run(sql) -> Statement.executeQuery(sql)`).
#[must_use]
pub fn analyze_class_batch(class_buffers: &[&[u8]]) -> BytecodeTaintReport {
    let mut parsed_classes: Vec<ClassFile<'_>> = Vec::with_capacity(class_buffers.len());
    let mut skipped = 0usize;

    for bytes in class_buffers {
        match cafebabe::parse_class(bytes) {
            Ok(cf) => {
                let this_name: &str = &cf.this_class;
                if this_name == "module-info" || this_name.ends_with("/package-info") {
                    skipped += 1;
                    continue;
                }
                parsed_classes.push(cf);
            }
            Err(_) => {
                skipped += 1;
            }
        }
    }

    let summaries = analyze_parsed_classes(&parsed_classes);
    BytecodeTaintReport {
        classes_analyzed: parsed_classes.len(),
        classes_skipped: skipped,
        summaries,
    }
}

/// Analyze all `.class` entries in a `.jar` (or `.zip`) archive with default safety bounds.
pub fn analyze_jar(jar_path: &Path) -> std::io::Result<BytecodeTaintReport> {
    analyze_jar_with_limit(jar_path, DEFAULT_MAX_CLASSES_PER_JAR)
}

/// Analyze up to `max_classes` `.class` entries in a `.jar` archive.
pub fn analyze_jar_with_limit(
    jar_path: &Path,
    max_classes: usize,
) -> std::io::Result<BytecodeTaintReport> {
    let file = File::open(jar_path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut buffers: Vec<Vec<u8>> = Vec::new();
    let mut skipped = 0usize;

    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            skipped += 1;
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let Ok(name) = entry.name() else {
            skipped += 1;
            continue;
        };
        if !name.ends_with(".class")
            || name == "module-info.class"
            || name.ends_with("/module-info.class")
            || name.ends_with("/package-info.class")
            || name.starts_with("META-INF/")
        {
            continue;
        }
        if buffers.len() >= max_classes {
            skipped += 1;
            continue;
        }
        // Cap individual class file size at 8 MiB to guard against zip bombs.
        if entry.size() > 8 * 1024 * 1024 {
            skipped += 1;
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        if entry.read_to_end(&mut buf).is_ok() {
            buffers.push(buf);
        } else {
            skipped += 1;
        }
    }

    let slices: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
    let mut report = analyze_class_batch(&slices);
    report.classes_skipped += skipped;
    Ok(report)
}

/// Directed method invocation edge extracted from compiled JVM bytecode in a JAR.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JarCallEdge {
    /// Dotted class name of the caller (e.g., `com.acme.Wrapper`).
    pub caller_class_fqn: String,
    /// Simple class name of the caller (e.g., `Wrapper`).
    pub caller_class_simple: String,
    /// Caller method name (e.g., `parseYaml`, `<init>`).
    pub caller_method: String,
    /// Dotted class name of the callee (e.g., `org.yaml.snakeyaml.Yaml`).
    pub callee_class_fqn: String,
    /// Callee method name (e.g., `load`, `<init>`).
    pub callee_method: String,
}

/// Package inventory and direct bytecode call edges extracted from a JAR archive.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JarCallSummary {
    /// Distinct dotted packages defined by classes inside this JAR.
    pub defined_packages: Vec<String>,
    /// Distinct dotted class FQNs defined inside this JAR.
    pub defined_classes: Vec<String>,
    /// Deduplicated method-to-method invocation edges found in bytecode.
    pub call_edges: Vec<JarCallEdge>,
}

/// Extract defined packages, classes, and method call edges from a `.jar` archive.
pub fn extract_jar_call_summary(
    jar_path: &Path,
    max_classes: usize,
) -> std::io::Result<JarCallSummary> {
    let file = File::open(jar_path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut defined_packages = std::collections::BTreeSet::new();
    let mut defined_classes = Vec::new();
    let mut call_edges = Vec::new();
    let mut seen_edges = std::collections::HashSet::new();
    let mut analyzed = 0usize;

    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let Ok(name) = entry.name() else {
            continue;
        };
        if !name.ends_with(".class")
            || name == "module-info.class"
            || name.ends_with("/module-info.class")
            || name.ends_with("/package-info.class")
            || name.starts_with("META-INF/")
        {
            continue;
        }
        if analyzed >= max_classes || entry.size() > 8 * 1024 * 1024 {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        if entry.read_to_end(&mut buf).is_err() {
            continue;
        }
        let Ok(cf) = cafebabe::parse_class(&buf) else {
            continue;
        };
        analyzed += 1;

        let caller_internal = cf.this_class.to_string();
        let caller_fqn = caller_internal.replace('/', ".");
        let caller_simple = simple_class_name(&caller_internal);
        if let Some((pkg, _)) = caller_fqn.rsplit_once('.') {
            defined_packages.insert(pkg.to_string());
        }
        defined_classes.push(caller_fqn.clone());

        for method in &cf.methods {
            if method.access_flags.contains(MethodAccessFlags::SYNTHETIC) {
                continue;
            }
            let Some(code) = method.attributes.iter().find_map(|attr| {
                if let AttributeData::Code(code) = &attr.data {
                    Some(code)
                } else {
                    None
                }
            }) else {
                continue;
            };
            let Some(bytecode) = &code.bytecode else {
                continue;
            };
            let caller_method = method.name.to_string();
            for (_offset, opcode) in &bytecode.opcodes {
                let target = match opcode {
                    Opcode::Invokevirtual(m)
                    | Opcode::Invokestatic(m)
                    | Opcode::Invokespecial(m) => {
                        Some((m.class_name.as_ref(), m.name_and_type.name.as_ref()))
                    }
                    Opcode::Invokeinterface(m, _) => {
                        Some((m.class_name.as_ref(), m.name_and_type.name.as_ref()))
                    }
                    _ => None,
                };
                if let Some((callee_internal, callee_method)) = target {
                    // Skip ubiquitous JDK object/string noise to keep the call summary compact.
                    if callee_internal.starts_with("java/lang/")
                        || callee_internal.starts_with("java/util/")
                        || callee_internal.starts_with("kotlin/")
                    {
                        continue;
                    }
                    let callee_fqn = callee_internal.replace('/', ".");
                    let edge = JarCallEdge {
                        caller_class_fqn: caller_fqn.clone(),
                        caller_class_simple: caller_simple.clone(),
                        caller_method: caller_method.clone(),
                        callee_class_fqn: callee_fqn,
                        callee_method: callee_method.to_string(),
                    };
                    if seen_edges.insert(edge.clone()) {
                        call_edges.push(edge);
                    }
                }
            }
        }
    }

    Ok(JarCallSummary {
        defined_packages: defined_packages.into_iter().collect(),
        defined_classes,
        call_edges,
    })
}

fn analyze_parsed_classes(classes: &[ClassFile<'_>]) -> Vec<BytecodeMethodSummary> {
    let mut table = SummaryTable::default();
    // Methods whose summaries the previous pass changed. A summary depends on
    // the bytecode and on the summaries of the methods it calls, so a method
    // that calls none of these would only be summarized to the same result.
    let mut changed_callees: HashSet<MethodName> = HashSet::new();

    for pass in 0..MAX_INTERPROCEDURAL_PASSES {
        let mut next_updates: Vec<(MethodKey, BytecodeMethodSummary)> = Vec::new();

        for class in classes {
            let class_internal = class.this_class.to_string();
            let class_fqn = class_internal.replace('/', ".");
            let class_simple = simple_class_name(&class_internal);

            for method in &class.methods {
                // Skip synthetic compiler bridges & static initializers
                if method.access_flags.contains(MethodAccessFlags::SYNTHETIC)
                    || method.name.as_ref() == "<clinit>"
                {
                    continue;
                }

                let Some(code_data) = method.attributes.iter().find_map(|attr| {
                    if let AttributeData::Code(code) = &attr.data {
                        Some(code)
                    } else {
                        None
                    }
                }) else {
                    continue;
                };

                let Some(bytecode) = &code_data.bytecode else {
                    continue;
                };

                if pass > 0 && !calls_any(bytecode, &changed_callees) {
                    continue;
                }

                let descriptor_str = format_method_descriptor(&method.descriptor);
                let summary = analyze_method_bytecode(
                    &class_internal,
                    &class_fqn,
                    &class_simple,
                    method,
                    &descriptor_str,
                    code_data.max_locals as usize,
                    bytecode,
                    &table,
                );

                let key = MethodKey {
                    owner: class_internal.clone(),
                    name: method.name.to_string(),
                    descriptor: descriptor_str,
                };

                if table.exact.get(&key) != Some(&summary) {
                    next_updates.push((key, summary));
                }
            }
        }

        changed_callees = next_updates
            .into_iter()
            .map(|(key, summary)| table.insert(key, summary))
            .collect();
        if changed_callees.is_empty() {
            break;
        }
    }

    let mut out: Vec<BytecodeMethodSummary> = table.exact.into_values().collect();
    out.sort_by(|a, b| {
        a.class_internal_name
            .cmp(&b.class_internal_name)
            .then_with(|| a.method_name.cmp(&b.method_name))
            .then_with(|| a.descriptor.cmp(&b.descriptor))
    });
    out
}

/// Whether `bytecode` invokes a method with one of these owners and names.
fn calls_any(bytecode: &ByteCode<'_>, methods: &HashSet<MethodName>) -> bool {
    bytecode.opcodes.iter().any(|(_, opcode)| match opcode {
        Opcode::Invokestatic(member)
        | Opcode::Invokevirtual(member)
        | Opcode::Invokespecial(member)
        | Opcode::Invokeinterface(member, _) => methods.contains(&MethodNameRef {
            owner: &member.class_name,
            name: &member.name_and_type.name,
        }),
        _ => false,
    })
}

fn merge_summaries(dst: &mut BytecodeMethodSummary, src: &BytecodeMethodSummary) {
    dst.param_to_return_mask |= src.param_to_return_mask;
    dst.param_to_receiver_mask |= src.param_to_receiver_mask;
    dst.is_pure_constant_return &= src.is_pure_constant_return;
    for flow in &src.sink_flows {
        if !dst.sink_flows.contains(flow) {
            dst.sink_flows.push(flow.clone());
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn analyze_method_bytecode(
    class_internal: &str,
    class_fqn: &str,
    class_simple: &str,
    method: &MethodInfo<'_>,
    descriptor_str: &str,
    max_locals: usize,
    bytecode: &ByteCode<'_>,
    summaries: &SummaryTable,
) -> BytecodeMethodSummary {
    let is_static = method.access_flags.contains(MethodAccessFlags::STATIC);
    let param_count = method.descriptor.parameters.len();
    let returns_void = matches!(method.descriptor.return_type, ReturnDescriptor::Void);
    let returns_primitive_safe = matches!(
        method.descriptor.return_type,
        ReturnDescriptor::Return(ref fd)
            if fd.dimensions == 0
                && matches!(
                    fd.field_type,
                    FieldType::Boolean
                        | FieldType::Byte
                        | FieldType::Short
                        | FieldType::Integer
                        | FieldType::Long
                        | FieldType::Float
                        | FieldType::Double
                        | FieldType::Char
                )
    );

    if bytecode.opcodes.is_empty() {
        return BytecodeMethodSummary {
            class_internal_name: class_internal.to_string(),
            class_fqn: class_fqn.to_string(),
            class_simple_name: class_simple.to_string(),
            method_name: method.name.to_string(),
            descriptor: descriptor_str.to_string(),
            is_static,
            param_count,
            returns_void,
            returns_primitive_safe,
            param_to_return_mask: 0,
            param_to_receiver_mask: 0,
            is_pure_constant_return: !returns_void,
            sink_flows: Vec::new(),
        };
    }

    // Build initial local variable frame according to JVMS §2.6.1.
    let mut initial_locals = vec![AbstractVal::CLEAN; max_locals.max(param_count * 2 + 2)];
    let mut slot = 0usize;
    if !is_static {
        initial_locals[0] = AbstractVal {
            mask: RECEIVER_TAINT_BIT,
            is_cat2: false,
            obj_id: Some(0), // obj_id 0 is always `this`
        };
        slot = 1;
    }
    for (param_idx, param_desc) in method.descriptor.parameters.iter().enumerate() {
        let is_cat2 = param_desc.dimensions == 0
            && matches!(param_desc.field_type, FieldType::Long | FieldType::Double);
        let mask = if param_idx < 62 { 1u64 << param_idx } else { 0 };
        if slot >= initial_locals.len() {
            initial_locals.resize(slot + 2, AbstractVal::CLEAN);
        }
        initial_locals[slot] = AbstractVal::with_mask(mask, is_cat2);
        slot += if is_cat2 { 2 } else { 1 };
    }

    let op_count = bytecode.opcodes.len();
    let mut in_states: Vec<Option<AbstractState>> = vec![None; op_count];
    in_states[0] = Some(AbstractState {
        locals: initial_locals,
        stack: Vec::with_capacity(8),
    });

    let mut worklist: VecDeque<usize> = VecDeque::new();
    worklist.push_back(0);

    let mut return_mask = 0u64;
    let mut has_return = false;
    let mut receiver_mut_mask = 0u64;
    let mut this_fields: HashMap<String, u64> = HashMap::new();
    // Map (sink_kind, sink_target) -> accumulated taint mask reaching the sink
    let mut sink_masks: BTreeMap<(BytecodeSinkKind, String), u64> = BTreeMap::new();

    let mut next_obj_id = 1u32;
    let max_steps = (op_count * 16).clamp(256, 8_192);
    let mut steps = 0usize;

    // Reused by every step, which would otherwise allocate each of them anew.
    let mut state = AbstractState::default();
    let mut branch_targets: Vec<usize> = Vec::new();
    let mut call_args: Vec<AbstractVal> = Vec::new();

    while let Some(idx) = worklist.pop_front() {
        steps += 1;
        if steps > max_steps {
            break;
        }

        let Some(in_state) = &in_states[idx] else {
            continue;
        };
        state.copy_from(in_state);
        branch_targets.clear();

        let (pc, opcode) = &bytecode.opcodes[idx];
        let mut falls_through = true;

        match opcode {
            Opcode::Nop | Opcode::Breakpoint | Opcode::Impdep1 | Opcode::Impdep2 => {}

            // Category-1 constants
            Opcode::AconstNull
            | Opcode::IconstM1
            | Opcode::Iconst0
            | Opcode::Iconst1
            | Opcode::Iconst2
            | Opcode::Iconst3
            | Opcode::Iconst4
            | Opcode::Iconst5
            | Opcode::Fconst0
            | Opcode::Fconst1
            | Opcode::Fconst2
            | Opcode::Bipush(_)
            | Opcode::Sipush(_)
            | Opcode::Ldc(_)
            | Opcode::LdcW(_) => {
                state.stack.push(AbstractVal::CLEAN);
            }

            // Category-2 constants
            Opcode::Lconst0
            | Opcode::Lconst1
            | Opcode::Dconst0
            | Opcode::Dconst1
            | Opcode::Ldc2W(_) => {
                state.stack.push(AbstractVal::CLEAN_CAT2);
            }

            // Loads
            Opcode::Aload(i) | Opcode::Iload(i) | Opcode::Fload(i) => {
                let mut v = state
                    .locals
                    .get(*i as usize)
                    .copied()
                    .unwrap_or(AbstractVal::CLEAN);
                v.is_cat2 = false;
                state.stack.push(v);
            }
            Opcode::Lload(i) | Opcode::Dload(i) => {
                let mut v = state
                    .locals
                    .get(*i as usize)
                    .copied()
                    .unwrap_or(AbstractVal::CLEAN_CAT2);
                v.is_cat2 = true;
                state.stack.push(v);
            }

            // Stores
            Opcode::Astore(i) | Opcode::Istore(i) | Opcode::Fstore(i) => {
                let v = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                let slot_idx = *i as usize;
                if slot_idx >= state.locals.len() {
                    state.locals.resize(slot_idx + 1, AbstractVal::CLEAN);
                }
                state.locals[slot_idx] = v;
            }
            Opcode::Lstore(i) | Opcode::Dstore(i) => {
                let mut v = state.stack.pop().unwrap_or(AbstractVal::CLEAN_CAT2);
                v.is_cat2 = true;
                let slot_idx = *i as usize;
                if slot_idx >= state.locals.len() {
                    state.locals.resize(slot_idx + 1, AbstractVal::CLEAN);
                }
                state.locals[slot_idx] = v;
            }

            // Array loads: propagate array taint to loaded element
            Opcode::Aaload
            | Opcode::Baload
            | Opcode::Caload
            | Opcode::Saload
            | Opcode::Iaload
            | Opcode::Faload => {
                let _index = state.stack.pop();
                let arr = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                state.stack.push(AbstractVal::with_mask(arr.mask, false));
            }
            Opcode::Laload | Opcode::Daload => {
                let _index = state.stack.pop();
                let arr = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                state.stack.push(AbstractVal::with_mask(arr.mask, true));
            }

            // Array stores: taint array object (and `this` if array came from `this`)
            Opcode::Aastore
            | Opcode::Bastore
            | Opcode::Castore
            | Opcode::Sastore
            | Opcode::Iastore
            | Opcode::Lastore
            | Opcode::Fastore
            | Opcode::Dastore => {
                let val = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                let _index = state.stack.pop();
                let arr = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                if let Some(oid) = arr.obj_id {
                    state.propagate_obj_taint(oid, val.mask);
                }
                if (arr.mask & RECEIVER_TAINT_BIT) != 0 {
                    receiver_mut_mask |= val.mask & PARAM_TAINT_MASK;
                }
            }

            // Stack manipulation
            Opcode::Pop => {
                state.stack.pop();
            }
            Opcode::Pop2 => {
                if let Some(top) = state.stack.pop() {
                    if !top.is_cat2 {
                        state.stack.pop();
                    }
                }
            }
            Opcode::Dup => {
                if let Some(&top) = state.stack.last() {
                    state.stack.push(top);
                }
            }
            Opcode::DupX1 => {
                if let (Some(v1), Some(v2)) = (state.stack.pop(), state.stack.pop()) {
                    state.stack.push(v1);
                    state.stack.push(v2);
                    state.stack.push(v1);
                }
            }
            Opcode::DupX2 => {
                if let (Some(v1), Some(v2)) = (state.stack.pop(), state.stack.pop()) {
                    if v2.is_cat2 {
                        state.stack.push(v1);
                        state.stack.push(v2);
                        state.stack.push(v1);
                    } else if let Some(v3) = state.stack.pop() {
                        state.stack.push(v1);
                        state.stack.push(v3);
                        state.stack.push(v2);
                        state.stack.push(v1);
                    }
                }
            }
            Opcode::Dup2 => {
                if let Some(&v1) = state.stack.last() {
                    if v1.is_cat2 {
                        state.stack.push(v1);
                    } else if state.stack.len() >= 2 {
                        let v2 = state.stack[state.stack.len() - 2];
                        state.stack.push(v2);
                        state.stack.push(v1);
                    }
                }
            }
            Opcode::Dup2X1 => {
                if let Some(v1) = state.stack.pop() {
                    if v1.is_cat2 {
                        if let Some(v2) = state.stack.pop() {
                            state.stack.push(v1);
                            state.stack.push(v2);
                            state.stack.push(v1);
                        }
                    } else if let (Some(v2), Some(v3)) = (state.stack.pop(), state.stack.pop()) {
                        state.stack.push(v2);
                        state.stack.push(v1);
                        state.stack.push(v3);
                        state.stack.push(v2);
                        state.stack.push(v1);
                    }
                }
            }
            Opcode::Dup2X2 => {
                if let Some(v1) = state.stack.pop() {
                    if v1.is_cat2 {
                        if let Some(v2) = state.stack.pop() {
                            if v2.is_cat2 {
                                state.stack.push(v1);
                                state.stack.push(v2);
                                state.stack.push(v1);
                            } else if let Some(v3) = state.stack.pop() {
                                state.stack.push(v1);
                                state.stack.push(v3);
                                state.stack.push(v2);
                                state.stack.push(v1);
                            }
                        }
                    } else if let (Some(v2), Some(v3)) = (state.stack.pop(), state.stack.pop()) {
                        if v3.is_cat2 {
                            state.stack.push(v2);
                            state.stack.push(v1);
                            state.stack.push(v3);
                            state.stack.push(v2);
                            state.stack.push(v1);
                        } else if let Some(v4) = state.stack.pop() {
                            state.stack.push(v2);
                            state.stack.push(v1);
                            state.stack.push(v4);
                            state.stack.push(v3);
                            state.stack.push(v2);
                            state.stack.push(v1);
                        }
                    }
                }
            }
            Opcode::Swap => {
                let len = state.stack.len();
                if len >= 2 {
                    state.stack.swap(len - 1, len - 2);
                }
            }

            // Binary arithmetic / bitwise ops
            Opcode::Iadd
            | Opcode::Isub
            | Opcode::Imul
            | Opcode::Idiv
            | Opcode::Irem
            | Opcode::Ishl
            | Opcode::Ishr
            | Opcode::Iushr
            | Opcode::Iand
            | Opcode::Ior
            | Opcode::Ixor
            | Opcode::Fadd
            | Opcode::Fsub
            | Opcode::Fmul
            | Opcode::Fdiv
            | Opcode::Frem
            | Opcode::Lcmp
            | Opcode::Fcmpl
            | Opcode::Fcmpg
            | Opcode::Dcmpl
            | Opcode::Dcmpg => {
                let b = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                let a = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                state
                    .stack
                    .push(AbstractVal::with_mask(a.mask | b.mask, false));
            }
            Opcode::Ladd
            | Opcode::Lsub
            | Opcode::Lmul
            | Opcode::Ldiv
            | Opcode::Lrem
            | Opcode::Lshl
            | Opcode::Lshr
            | Opcode::Lushr
            | Opcode::Land
            | Opcode::Lor
            | Opcode::Lxor
            | Opcode::Dadd
            | Opcode::Dsub
            | Opcode::Dmul
            | Opcode::Ddiv
            | Opcode::Drem => {
                let b = state.stack.pop().unwrap_or(AbstractVal::CLEAN_CAT2);
                let a = state.stack.pop().unwrap_or(AbstractVal::CLEAN_CAT2);
                state
                    .stack
                    .push(AbstractVal::with_mask(a.mask | b.mask, true));
            }

            // Unary arithmetic & conversions
            Opcode::Ineg
            | Opcode::Fneg
            | Opcode::I2b
            | Opcode::I2c
            | Opcode::I2s
            | Opcode::I2f
            | Opcode::L2i
            | Opcode::L2f
            | Opcode::F2i
            | Opcode::D2i
            | Opcode::D2f => {
                let a = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                state.stack.push(AbstractVal::with_mask(a.mask, false));
            }
            Opcode::Lneg
            | Opcode::Dneg
            | Opcode::I2l
            | Opcode::I2d
            | Opcode::F2l
            | Opcode::F2d
            | Opcode::L2d
            | Opcode::D2l => {
                let a = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                state.stack.push(AbstractVal::with_mask(a.mask, true));
            }
            Opcode::Iinc(_, _) => {}
            Opcode::Checkcast(_) => {}
            Opcode::Instanceof(_) | Opcode::Arraylength => {
                state.stack.pop();
                state.stack.push(AbstractVal::CLEAN);
            }

            // Object and array allocations
            Opcode::New(_) => {
                let oid = next_obj_id;
                next_obj_id = next_obj_id.saturating_add(1);
                state.stack.push(AbstractVal {
                    mask: 0,
                    is_cat2: false,
                    obj_id: Some(oid),
                });
            }
            Opcode::Newarray(_) | Opcode::Anewarray(_) => {
                let _count = state.stack.pop();
                let oid = next_obj_id;
                next_obj_id = next_obj_id.saturating_add(1);
                state.stack.push(AbstractVal {
                    mask: 0,
                    is_cat2: false,
                    obj_id: Some(oid),
                });
            }
            Opcode::Multianewarray(_, dims) => {
                for _ in 0..*dims {
                    state.stack.pop();
                }
                let oid = next_obj_id;
                next_obj_id = next_obj_id.saturating_add(1);
                state.stack.push(AbstractVal {
                    mask: 0,
                    is_cat2: false,
                    obj_id: Some(oid),
                });
            }

            // Fields
            Opcode::Getstatic(_) => {
                state.stack.push(AbstractVal::CLEAN);
            }
            Opcode::Putstatic(_) => {
                state.stack.pop();
            }
            Opcode::Getfield(member) => {
                let obj = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                let is_cat2 = matches!(member.name_and_type.descriptor.as_ref(), "J" | "D");
                let mut mask = obj.mask;
                if (obj.mask & RECEIVER_TAINT_BIT) != 0 {
                    if let Some(&field_mask) = this_fields.get(member.name_and_type.name.as_ref()) {
                        mask |= field_mask;
                    }
                }
                state.stack.push(AbstractVal::with_mask(mask, is_cat2));
            }
            Opcode::Putfield(member) => {
                let val = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                let obj = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                if (obj.mask & RECEIVER_TAINT_BIT) != 0 {
                    let entry = this_fields
                        .entry_ref(member.name_and_type.name.as_ref())
                        .or_insert(0);
                    *entry |= val.mask;
                    receiver_mut_mask |= val.mask & PARAM_TAINT_MASK;
                }
                if let Some(oid) = obj.obj_id {
                    state.propagate_obj_taint(oid, val.mask);
                }
            }

            // Method invocations
            Opcode::Invokestatic(member) => {
                handle_invoke(
                    &mut state,
                    &member.class_name,
                    &member.name_and_type.name,
                    &member.name_and_type.descriptor,
                    true,
                    summaries,
                    &mut call_args,
                    &mut receiver_mut_mask,
                    &mut sink_masks,
                );
            }
            Opcode::Invokevirtual(member)
            | Opcode::Invokespecial(member)
            | Opcode::Invokeinterface(member, _) => {
                handle_invoke(
                    &mut state,
                    &member.class_name,
                    &member.name_and_type.name,
                    &member.name_and_type.descriptor,
                    false,
                    summaries,
                    &mut call_args,
                    &mut receiver_mut_mask,
                    &mut sink_masks,
                );
            }
            Opcode::Invokedynamic(indy) => {
                let sig = parse_raw_descriptor(&indy.name_and_type.descriptor);
                let mut combined = 0u64;
                for _ in 0..sig.param_count {
                    combined |= state.stack.pop().unwrap_or(AbstractVal::CLEAN).mask;
                }
                if !sig.returns_void {
                    state
                        .stack
                        .push(AbstractVal::with_mask(combined, sig.returns_cat2));
                }
            }

            // Monitors
            Opcode::Monitorenter | Opcode::Monitorexit => {
                state.stack.pop();
            }

            // Returns & throws
            Opcode::Areturn
            | Opcode::Ireturn
            | Opcode::Freturn
            | Opcode::Lreturn
            | Opcode::Dreturn => {
                let val = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
                return_mask |= val.mask;
                has_return = true;
                falls_through = false;
            }
            Opcode::Return => {
                falls_through = false;
            }
            Opcode::Athrow => {
                state.stack.pop();
                falls_through = false;
            }

            // Unconditional & conditional branches
            Opcode::Goto(offset) | Opcode::Jsr(offset) => {
                if let Some(target_idx) = resolve_jump(bytecode, *pc, *offset) {
                    branch_targets.push(target_idx);
                }
                falls_through = false;
            }
            Opcode::Ret(_) => {
                falls_through = false;
            }
            Opcode::Ifeq(offset)
            | Opcode::Ifne(offset)
            | Opcode::Iflt(offset)
            | Opcode::Ifge(offset)
            | Opcode::Ifgt(offset)
            | Opcode::Ifle(offset)
            | Opcode::Ifnull(offset)
            | Opcode::Ifnonnull(offset) => {
                state.stack.pop();
                if let Some(target_idx) = resolve_jump(bytecode, *pc, *offset) {
                    branch_targets.push(target_idx);
                }
            }
            Opcode::IfIcmpeq(offset)
            | Opcode::IfIcmpne(offset)
            | Opcode::IfIcmplt(offset)
            | Opcode::IfIcmpge(offset)
            | Opcode::IfIcmpgt(offset)
            | Opcode::IfIcmple(offset)
            | Opcode::IfAcmpeq(offset)
            | Opcode::IfAcmpne(offset) => {
                state.stack.pop();
                state.stack.pop();
                if let Some(target_idx) = resolve_jump(bytecode, *pc, *offset) {
                    branch_targets.push(target_idx);
                }
            }
            Opcode::Tableswitch(table) => {
                state.stack.pop();
                if let Some(t) = resolve_jump(bytecode, *pc, table.default) {
                    branch_targets.push(t);
                }
                for &j in &table.jumps {
                    if let Some(t) = resolve_jump(bytecode, *pc, j) {
                        branch_targets.push(t);
                    }
                }
                falls_through = false;
            }
            Opcode::Lookupswitch(table) => {
                state.stack.pop();
                if let Some(t) = resolve_jump(bytecode, *pc, table.default) {
                    branch_targets.push(t);
                }
                for &(_, j) in &table.match_offsets {
                    if let Some(t) = resolve_jump(bytecode, *pc, j) {
                        branch_targets.push(t);
                    }
                }
                falls_through = false;
            }
        }

        if falls_through && idx + 1 < op_count {
            branch_targets.push(idx + 1);
        }

        for &target in &branch_targets {
            let needs_enqueue = match &mut in_states[target] {
                Some(existing) => existing.join_from(&state),
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
            };
            if needs_enqueue {
                worklist.push_back(target);
            }
        }
    }

    let sink_flows: Vec<BytecodeSinkFlow> = sink_masks
        .into_iter()
        .filter_map(|((sink_kind, sink_target), mask)| {
            let param_indices = mask_to_param_indices(mask, param_count);
            let taints_from_receiver = (mask & RECEIVER_TAINT_BIT) != 0;
            if param_indices.is_empty() && !taints_from_receiver {
                return None;
            }
            Some(BytecodeSinkFlow {
                sink_kind,
                param_indices,
                taints_from_receiver,
                sink_target,
            })
        })
        .collect();

    let is_pure_constant_return = !returns_void && has_return && return_mask == 0;

    BytecodeMethodSummary {
        class_internal_name: class_internal.to_string(),
        class_fqn: class_fqn.to_string(),
        class_simple_name: class_simple.to_string(),
        method_name: method.name.to_string(),
        descriptor: descriptor_str.to_string(),
        is_static,
        param_count,
        returns_void,
        returns_primitive_safe,
        param_to_return_mask: return_mask,
        param_to_receiver_mask: receiver_mut_mask,
        is_pure_constant_return,
        sink_flows,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_invoke(
    state: &mut AbstractState,
    owner: &str,
    name: &str,
    descriptor: &str,
    is_static: bool,
    summaries: &SummaryTable,
    args: &mut Vec<AbstractVal>,
    receiver_mut_mask: &mut u64,
    sink_masks: &mut BTreeMap<(BytecodeSinkKind, String), u64>,
) {
    let sig = parse_raw_descriptor(descriptor);

    // Pop arguments in reverse order so args[0] is the first logical argument.
    args.clear();
    args.resize(sig.param_count, AbstractVal::CLEAN);
    for arg_slot in args.iter_mut().rev() {
        *arg_slot = state.stack.pop().unwrap_or(AbstractVal::CLEAN);
    }

    let receiver = if is_static {
        None
    } else {
        Some(state.stack.pop().unwrap_or(AbstractVal::CLEAN))
    };

    // 1. Check built-in dangerous JVM bytecode sinks.
    if let Some(builtin) = classify_builtin_sink(owner, name) {
        let mut danger_mask = 0u64;
        if builtin.receiver_is_dangerous {
            if let Some(recv) = receiver {
                danger_mask |= recv.mask;
            }
        }
        for &arg_idx in builtin.dangerous_args {
            if let Some(arg) = args.get(arg_idx) {
                danger_mask |= arg.mask;
            }
        }
        if danger_mask != 0 {
            let target = format!("{owner}.{name}");
            *sink_masks.entry((builtin.kind, target)).or_insert(0) |= danger_mask;
        }
    }

    // 2. Check intra-JAR / interprocedural bytecode summaries.
    if let Some(callee) = summaries.callee(owner, name, descriptor) {
        // Propagate transitive sinks from callee into caller.
        for flow in &callee.sink_flows {
            let mut danger_mask = 0u64;
            if flow.taints_from_receiver {
                if let Some(recv) = receiver {
                    danger_mask |= recv.mask;
                }
            }
            for &p_idx in &flow.param_indices {
                if let Some(arg) = args.get(p_idx) {
                    danger_mask |= arg.mask;
                }
            }
            if danger_mask != 0 {
                let target = format!("{owner}.{name} -> {}", flow.sink_target);
                *sink_masks.entry((flow.sink_kind, target)).or_insert(0) |= danger_mask;
            }
        }

        // Propagate receiver mutations (e.g. wrapper constructors / setters / builders).
        if callee.param_to_receiver_mask != 0 {
            let mut added_taint = 0u64;
            for (idx, arg) in args.iter().enumerate() {
                if idx < 62 && (callee.param_to_receiver_mask & (1u64 << idx)) != 0 {
                    added_taint |= arg.mask;
                }
            }
            if added_taint != 0 {
                if let Some(recv) = receiver {
                    if let Some(oid) = recv.obj_id {
                        state.propagate_obj_taint(oid, added_taint);
                    }
                    if (recv.mask & RECEIVER_TAINT_BIT) != 0 {
                        *receiver_mut_mask |= added_taint & PARAM_TAINT_MASK;
                    }
                }
            }
        }

        // Propagate exact return mask from callee summary.
        if !sig.returns_void {
            let mut out_mask = 0u64;
            if (callee.param_to_return_mask & RECEIVER_TAINT_BIT) != 0 {
                if let Some(recv) = receiver {
                    out_mask |= recv.mask;
                }
            }
            for (idx, arg) in args.iter().enumerate() {
                if idx < 62 && (callee.param_to_return_mask & (1u64 << idx)) != 0 {
                    out_mask |= arg.mask;
                }
            }
            state
                .stack
                .push(AbstractVal::with_mask(out_mask, sig.returns_cat2));
        }
        return;
    }

    // 3. Built-in JDK / library sanitizers (always return clean).
    if is_builtin_sanitizer(owner, name) {
        if !sig.returns_void {
            state
                .stack
                .push(AbstractVal::with_mask(0, sig.returns_cat2));
        }
        return;
    }

    // 4. Built-in constructors and fluent/collection mutators (`StringBuilder.append`, `List.add`, etc.).
    let all_args_mask = args.iter().fold(0u64, |acc, v| acc | v.mask);
    if name == "<init>" || is_receiver_mutating_jdk_method(owner, name) {
        if let Some(recv) = receiver {
            let mut new_mask = recv.mask | all_args_mask;
            if let Some(oid) = recv.obj_id {
                state.propagate_obj_taint(oid, all_args_mask);
            }
            if (recv.mask & RECEIVER_TAINT_BIT) != 0 {
                *receiver_mut_mask |= all_args_mask & PARAM_TAINT_MASK;
            }
            if !sig.returns_void {
                // Fluent builders (StringBuilder.append, StringBuffer.append, etc.) return `this`.
                let returns_same_builder = matches!(
                    owner,
                    "java/lang/StringBuilder"
                        | "java/lang/StringBuffer"
                        | "java/lang/ProcessBuilder"
                );
                if !returns_same_builder && sig.returns_primitive_safe {
                    new_mask = 0;
                }
                state.stack.push(AbstractVal {
                    mask: new_mask,
                    is_cat2: sig.returns_cat2,
                    obj_id: if returns_same_builder {
                        recv.obj_id
                    } else {
                        None
                    },
                });
            }
        }
        return;
    }

    // 5. Fallback heuristic for unknown external library calls.
    if !sig.returns_void {
        let out_mask = if sig.returns_primitive_safe {
            // Primitive boolean/int predicates like `length()`, `isEmpty()`, `equals()`, `hashCode()`
            // do not propagate string-injection taint.
            0
        } else {
            receiver.map_or(0, |r| r.mask) | all_args_mask
        };
        state
            .stack
            .push(AbstractVal::with_mask(out_mask, sig.returns_cat2));
    }
}

struct BuiltinSinkSpec {
    kind: BytecodeSinkKind,
    dangerous_args: &'static [usize],
    receiver_is_dangerous: bool,
}

fn classify_builtin_sink(owner: &str, name: &str) -> Option<BuiltinSinkSpec> {
    match (owner, name) {
        // SQL Injection
        (
            "java/sql/Statement" | "java/sql/PreparedStatement" | "java/sql/CallableStatement",
            "execute" | "executeQuery" | "executeUpdate" | "executeLargeUpdate" | "addBatch",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::SqlInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        ("java/sql/Connection", "prepareStatement" | "prepareCall") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::SqlInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        (
            "javax/persistence/EntityManager"
            | "jakarta/persistence/EntityManager"
            | "org/hibernate/Session"
            | "org/hibernate/query/QueryProducer",
            "createNativeQuery" | "createQuery" | "createSQLQuery",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::SqlInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        (
            "org/springframework/jdbc/core/JdbcTemplate"
            | "org/springframework/jdbc/core/JdbcOperations"
            | "org/springframework/jdbc/core/namedparam/NamedParameterJdbcTemplate",
            "execute" | "query" | "queryForObject" | "queryForList" | "queryForMap" | "update"
            | "batchUpdate",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::SqlInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // OS Command Injection
        ("java/lang/Runtime", "exec") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::CommandInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        ("java/lang/ProcessBuilder", "<init>" | "command") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::CommandInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        ("java/lang/ProcessBuilder", "start") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::CommandInjection,
            dangerous_args: &[],
            receiver_is_dangerous: true,
        }),

        // Path Traversal
        (
            "java/io/File"
            | "java/io/FileInputStream"
            | "java/io/FileOutputStream"
            | "java/io/FileReader"
            | "java/io/FileWriter"
            | "java/io/RandomAccessFile",
            "<init>",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::PathTraversal,
            dangerous_args: &[0, 1],
            receiver_is_dangerous: false,
        }),
        ("java/nio/file/Paths", "get") | ("java/nio/file/Path", "of" | "resolve") => {
            Some(BuiltinSinkSpec {
                kind: BytecodeSinkKind::PathTraversal,
                dangerous_args: &[0, 1],
                receiver_is_dangerous: false,
            })
        }
        (
            "java/nio/file/Files",
            "readAllBytes" | "readAllLines" | "readString" | "write" | "writeString"
            | "newInputStream" | "newOutputStream" | "newBufferedReader" | "newBufferedWriter"
            | "delete" | "deleteIfExists" | "copy" | "move",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::PathTraversal,
            dangerous_args: &[0, 1],
            receiver_is_dangerous: false,
        }),

        // SSRF
        ("java/net/URL", "<init>") | ("java/net/URI", "create" | "<init>") => {
            Some(BuiltinSinkSpec {
                kind: BytecodeSinkKind::Ssrf,
                dangerous_args: &[0],
                receiver_is_dangerous: false,
            })
        }
        ("java/net/URL", "openConnection" | "openStream") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Ssrf,
            dangerous_args: &[],
            receiver_is_dangerous: true,
        }),
        (
            "org/springframework/web/client/RestTemplate",
            "getForObject" | "getForEntity" | "postForObject" | "postForEntity" | "exchange"
            | "execute",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Ssrf,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),
        (
            "org/apache/http/client/methods/HttpGet"
            | "org/apache/http/client/methods/HttpPost"
            | "org/apache/http/client/methods/HttpPut"
            | "org/apache/http/client/methods/HttpDelete",
            "<init>",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Ssrf,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // Deserialization
        ("java/io/ObjectInputStream", "readObject" | "readUnshared") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Deserialization,
            dangerous_args: &[],
            receiver_is_dangerous: true,
        }),
        ("org/yaml/snakeyaml/Yaml", "load" | "loadAs" | "loadAll")
        | ("com/thoughtworks/xstream/XStream", "fromXML") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Deserialization,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // XXE
        ("javax/xml/parsers/DocumentBuilder" | "javax/xml/parsers/SAXParser", "parse")
        | ("javax/xml/stream/XMLInputFactory", "createXMLStreamReader" | "createXMLEventReader")
        | ("javax/xml/transform/Transformer", "transform") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::Xxe,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // LDAP Injection
        (
            "javax/naming/directory/DirContext" | "javax/naming/directory/InitialDirContext",
            "search",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::LdapInjection,
            dangerous_args: &[0, 1],
            receiver_is_dangerous: false,
        }),

        // Code / JNDI / Script / Expression Injection
        ("javax/script/ScriptEngine", "eval")
        | ("javax/naming/Context" | "javax/naming/InitialContext", "lookup")
        | (
            "org/springframework/expression/ExpressionParser"
            | "org/springframework/expression/spel/standard/SpelExpressionParser",
            "parseExpression",
        )
        | ("ognl/Ognl", "getValue" | "setValue")
        | ("java/lang/Class", "forName") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::CodeInjection,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // Open Redirect
        (
            "javax/servlet/http/HttpServletResponse" | "jakarta/servlet/http/HttpServletResponse",
            "sendRedirect",
        ) => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::OpenRedirect,
            dangerous_args: &[0],
            receiver_is_dangerous: false,
        }),

        // Template Injection
        ("freemarker/template/Template", "<init>")
        | ("org/apache/velocity/app/Velocity", "evaluate") => Some(BuiltinSinkSpec {
            kind: BytecodeSinkKind::TemplateInjection,
            dangerous_args: &[0, 1, 2],
            receiver_is_dangerous: false,
        }),

        _ => None,
    }
}

fn is_builtin_sanitizer(owner: &str, name: &str) -> bool {
    matches!(
        (owner, name),
        (
            "java/lang/Integer"
                | "java/lang/Long"
                | "java/lang/Short"
                | "java/lang/Byte"
                | "java/lang/Float"
                | "java/lang/Double"
                | "java/lang/Boolean",
            "parseInt"
                | "parseLong"
                | "parseShort"
                | "parseByte"
                | "parseFloat"
                | "parseDouble"
                | "parseBoolean"
                | "valueOf"
        ) | ("java/util/UUID", "fromString")
            | ("java/net/URLEncoder", "encode")
            | (
                "org/springframework/web/util/HtmlUtils",
                "htmlEscape" | "htmlEscapeDecimal"
            )
            | (
                "org/apache/commons/text/StringEscapeUtils"
                    | "org/apache/commons/lang3/StringEscapeUtils",
                "escapeHtml4" | "escapeXml11" | "escapeEcmaScript" | "escapeJava"
            )
            | (
                "org/owasp/encoder/Encode",
                "forHtml" | "forHtmlAttribute" | "forJavaScript"
            )
    )
}

fn is_receiver_mutating_jdk_method(owner: &str, name: &str) -> bool {
    matches!(
        (owner, name),
        (
            "java/lang/StringBuilder" | "java/lang/StringBuffer",
            "append" | "insert" | "replace"
        ) | (
            "java/util/List"
                | "java/util/ArrayList"
                | "java/util/LinkedList"
                | "java/util/Set"
                | "java/util/HashSet"
                | "java/util/Collection"
                | "java/util/Queue"
                | "java/util/Deque",
            "add" | "addAll" | "set" | "push" | "offer"
        ) | (
            "java/util/Map"
                | "java/util/HashMap"
                | "java/util/LinkedHashMap"
                | "java/util/TreeMap"
                | "java/util/concurrent/ConcurrentHashMap",
            "put" | "putAll" | "putIfAbsent"
        ) | ("java/lang/ProcessBuilder", "command")
    )
}

struct ParsedDescriptor {
    param_count: usize,
    returns_void: bool,
    returns_cat2: bool,
    returns_primitive_safe: bool,
}

fn parse_raw_descriptor(desc: &str) -> ParsedDescriptor {
    let bytes = desc.as_bytes();
    let mut i = 0usize;
    let mut param_count = 0usize;

    if bytes.first() == Some(&b'(') {
        i = 1;
        while i < bytes.len() && bytes[i] != b')' {
            while i < bytes.len() && bytes[i] == b'[' {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'L' {
                while i < bytes.len() && bytes[i] != b';' {
                    i += 1;
                }
                i += 1;
            } else {
                i += 1;
            }
            param_count += 1;
        }
        if i < bytes.len() && bytes[i] == b')' {
            i += 1;
        }
    }

    let ret = desc.get(i..).unwrap_or("V");
    let returns_void = ret == "V";
    let returns_cat2 = matches!(ret, "J" | "D");
    let returns_primitive_safe = matches!(ret, "Z" | "B" | "S" | "I" | "J" | "F" | "D" | "C");

    ParsedDescriptor {
        param_count,
        returns_void,
        returns_cat2,
        returns_primitive_safe,
    }
}

fn resolve_jump(bytecode: &ByteCode<'_>, pc: usize, offset: i32) -> Option<usize> {
    let target = pc as isize + offset as isize;
    if target < 0 {
        return None;
    }
    bytecode.get_opcode_index(target as usize)
}

fn mask_to_param_indices(mask: u64, param_count: usize) -> Vec<usize> {
    let limit = param_count.min(62);
    (0..limit).filter(|&i| (mask & (1u64 << i)) != 0).collect()
}

fn simple_class_name(internal: &str) -> String {
    let after_slash = internal.rsplit('/').next().unwrap_or(internal);
    after_slash
        .rsplit('$')
        .next()
        .unwrap_or(after_slash)
        .to_string()
}

fn format_method_descriptor(desc: &MethodDescriptor<'_>) -> String {
    let mut out = String::from("(");
    for p in &desc.parameters {
        format_field_descriptor(p, &mut out);
    }
    out.push(')');
    match &desc.return_type {
        ReturnDescriptor::Void => out.push('V'),
        ReturnDescriptor::Return(fd) => format_field_descriptor(fd, &mut out),
    }
    out
}

fn format_field_descriptor(fd: &cafebabe::descriptors::FieldDescriptor<'_>, out: &mut String) {
    for _ in 0..fd.dimensions {
        out.push('[');
    }
    match &fd.field_type {
        FieldType::Byte => out.push('B'),
        FieldType::Char => out.push('C'),
        FieldType::Double => out.push('D'),
        FieldType::Float => out.push('F'),
        FieldType::Integer => out.push('I'),
        FieldType::Long => out.push('J'),
        FieldType::Short => out.push('S'),
        FieldType::Boolean => out.push('Z'),
        FieldType::Object(name) => {
            out.push('L');
            out.push_str(name);
            out.push(';');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_producer::JavaBytecodeProducer;
    use crate::producer::{BytecodeProducer, CompilationContext};
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn compile_java_classes(source: &str, file_name: &str) -> Vec<(String, Vec<u8>)> {
        let producer = JavaBytecodeProducer::new();
        let ctx = CompilationContext::default();
        let _ = producer
            .compile(source, file_name, &ctx)
            .expect("compile java helper");
        producer
            .produce_all_classes()
            .expect("produce all compiled classes")
    }

    #[test]
    fn extracts_param_to_return_and_constant_return_summaries() {
        let java = r#"
            public class StringHelpers {
                public static String wrap(String prefix, String input) {
                    return prefix + input;
                }

                public static String pickSecond(String ignored, String chosen) {
                    return chosen;
                }

                public static String constantLabel(String input) {
                    return "STATIC_LABEL";
                }
            }
        "#;
        let classes = compile_java_classes(java, "StringHelpers.java");
        let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();
        let report = analyze_class_batch(&slices);
        assert_eq!(report.classes_analyzed, 1);

        let wrap = report
            .summaries
            .iter()
            .find(|s| s.method_name == "wrap")
            .expect("wrap summary");
        assert_eq!(wrap.return_param_indices(), vec![0, 1]);
        assert!(!wrap.is_pure_constant_return);

        let pick_second = report
            .summaries
            .iter()
            .find(|s| s.method_name == "pickSecond")
            .expect("pickSecond summary");
        assert_eq!(pick_second.return_param_indices(), vec![1]);
        assert!(!pick_second.is_pure_constant_return);

        let constant = report
            .summaries
            .iter()
            .find(|s| s.method_name == "constantLabel")
            .expect("constantLabel summary");
        assert!(constant.return_param_indices().is_empty());
        assert!(constant.is_pure_constant_return);
    }

    #[test]
    fn extracts_receiver_mutation_and_getter_propagation() {
        let java = r#"
            public class PayloadHolder {
                private String value;

                public void setValue(String v) {
                    this.value = v;
                }

                public String getValue() {
                    return this.value;
                }
            }
        "#;
        let classes = compile_java_classes(java, "PayloadHolder.java");
        let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();
        let report = analyze_class_batch(&slices);

        let setter = report
            .summaries
            .iter()
            .find(|s| s.method_name == "setValue")
            .expect("setValue summary");
        assert_eq!(setter.receiver_tainting_param_indices(), vec![0]);

        let getter = report
            .summaries
            .iter()
            .find(|s| s.method_name == "getValue")
            .expect("getValue summary");
        assert!(getter.propagates_receiver_to_return());
    }

    #[test]
    fn discovers_direct_and_transitive_jar_sinks() {
        let java = r#"
            import java.sql.Statement;

            public class LegacyDb {
                public static void runRaw(Statement stmt, String sql) throws Exception {
                    stmt.executeQuery(sql);
                }

                public static void findUserByName(Statement stmt, String userName) throws Exception {
                    String q = "SELECT * FROM users WHERE name = '" + userName + "'";
                    runRaw(stmt, q);
                }
            }
        "#;
        let classes = compile_java_classes(java, "LegacyDb.java");
        assert!(!classes.is_empty());

        // Pack into a real JAR archive on disk and analyze via `analyze_jar`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let jar_path = tmp.path().join("legacy-db.jar");
        {
            let file = File::create(&jar_path).expect("create jar");
            let mut zip = zip::ZipWriter::new(file);
            for (name, bytes) in &classes {
                zip.start_file(format!("{name}.class"), SimpleFileOptions::default())
                    .expect("start zip entry");
                zip.write_all(bytes).expect("write class bytes");
            }
            zip.finish().expect("finish jar");
        }

        let report = analyze_jar(&jar_path).expect("analyze_jar");
        assert_eq!(report.classes_analyzed, classes.len());

        let run_raw = report
            .summaries
            .iter()
            .find(|s| s.method_name == "runRaw")
            .expect("runRaw summary");
        assert!(
            run_raw.sink_flows.iter().any(|f| {
                f.sink_kind == BytecodeSinkKind::SqlInjection && f.param_indices == vec![1]
            }),
            "expected direct SQL sink on param 1, got: {:?}",
            run_raw.sink_flows
        );

        let find_user = report
            .summaries
            .iter()
            .find(|s| s.method_name == "findUserByName")
            .expect("findUserByName summary");
        assert!(
            find_user.sink_flows.iter().any(|f| {
                f.sink_kind == BytecodeSinkKind::SqlInjection && f.param_indices == vec![1]
            }),
            "expected transitive SQL sink on param 1, got: {:?}",
            find_user.sink_flows
        );
    }

    #[test]
    fn detects_runtime_exec_file_and_sanitizer_in_bytecode() {
        let java = r#"
            import java.io.File;
            import java.lang.Runtime;

            public class DangerousUtils {
                public static void runCmd(Runtime rt, String cmd) throws Exception {
                    rt.exec(cmd);
                }

                public static File openFile(String path) {
                    return new File(path);
                }

                public static int safeParse(String raw) {
                    return Integer.parseInt(raw);
                }
            }
        "#;
        let classes = compile_java_classes(java, "DangerousUtils.java");
        let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();
        let report = analyze_class_batch(&slices);

        let run_cmd = report
            .summaries
            .iter()
            .find(|s| s.method_name == "runCmd")
            .expect("runCmd summary");
        assert!(
            run_cmd.sink_flows.iter().any(|f| {
                f.sink_kind == BytecodeSinkKind::CommandInjection && f.param_indices == vec![1]
            }),
            "expected CommandInjection sink on param 1, got: {:?}",
            run_cmd.sink_flows
        );

        let open_file = report
            .summaries
            .iter()
            .find(|s| s.method_name == "openFile")
            .expect("openFile summary");
        assert!(
            open_file.sink_flows.iter().any(|f| {
                f.sink_kind == BytecodeSinkKind::PathTraversal && f.param_indices == vec![0]
            }),
            "expected PathTraversal sink on param 0, got: {:?}",
            open_file.sink_flows
        );
        assert_eq!(open_file.return_param_indices(), vec![0]);

        let safe_parse = report
            .summaries
            .iter()
            .find(|s| s.method_name == "safeParse")
            .expect("safeParse summary");
        assert!(safe_parse.return_param_indices().is_empty());
        assert!(safe_parse.is_pure_constant_return);
    }
}
