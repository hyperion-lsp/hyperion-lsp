// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Taint tracker for analyzing tainted data flow through expressions

use crate::method_summaries::{
    MethodSummary, MethodSummaryRegistry, SummaryLookup, SummaryScope, TaintBehavior,
};
use crate::sanitizers::SanitizerRegistry;
use crate::sources::SourceRegistry;
use crate::taint::const_eval::{eval_const_expr, ConstVal};
use crate::taint::{TaintState, TrustLevel, VulnTypes};
use crate::type_resolver::TypeAwareAnalyzer;
use hyperion_parser::syntax::{AstNode, FieldAccessExpr, MethodCallExpr, SyntaxKind, SyntaxNode};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Snapshot of intraprocedural taint & constant state for branch-sensitive analysis.
#[derive(Clone)]
pub struct TaintSnapshot {
    tainted_vars: HashMap<String, TaintState>,
    tainted_arrays: HashMap<String, Vec<Option<TaintState>>>,
    precise_arrays: HashSet<String>,
    tainted_collections: HashMap<String, TaintState>,
    list_elements: HashMap<String, Vec<Option<TaintState>>>,
    map_entries: HashMap<String, HashMap<String, Option<TaintState>>>,
    const_vars: HashMap<String, ConstVal>,
}

/// Tracks taint state through variable assignments and expressions
pub struct TaintTracker<'a> {
    /// Map of variable names to their taint state
    tainted_vars: HashMap<String, TaintState>,

    /// Set of parameter names that are tainted (from annotations)
    tainted_params: HashSet<String>,

    /// Set of PreparedStatement variable names (these are safe for SQL)
    prepared_statements: HashSet<String>,

    /// Map of array names to their element taint states
    /// Vec index represents array index (None = untainted, Some = tainted)
    /// If we don't know the specific index, we treat the entire array as tainted
    tainted_arrays: HashMap<String, Vec<Option<TaintState>>>,

    /// Arrays whose element taint is tracked precisely by index (e.g., from array
    /// initializers or constant-index element assignments).
    precise_arrays: HashSet<String>,

    /// Map of collection names (List, Set, Map) to their coarse taint state
    /// Used when precise element/key tracking is not available or has been degraded.
    tainted_collections: HashMap<String, TaintState>,

    /// Element-level taint tracking for `List` variables (`ArrayList`, `LinkedList`, etc.)
    list_elements: HashMap<String, Vec<Option<TaintState>>>,

    /// Key-level taint tracking for `Map` and `Properties` variables
    map_entries: HashMap<String, HashMap<String, Option<TaintState>>>,

    /// Known constant values of local variables for dead-branch pruning and constant indexing
    const_vars: HashMap<String, ConstVal>,

    /// Map of lambda variable names to their captured taint state
    /// Tracks when lambdas capture tainted variables from outer scope
    /// Key: lambda variable name (generated or explicit)
    /// Value: taint state of captured variables
    tainted_lambdas: HashMap<String, TaintState>,

    /// Map of field names to their taint state
    /// Tracks class fields across method boundaries (intra-class only)
    tainted_fields: HashMap<String, TaintState>,

    /// Map of variable names to inferred type names (best-effort)
    var_types: HashMap<String, String>,

    /// Map of variable names to first generic type argument (e.g., `Optional<String>` -> `"String"`)
    var_type_args: HashMap<String, String>,

    /// Map of variable/parameter names to Spring `@Qualifier` / `@Named` values
    var_qualifiers: HashMap<String, String>,

    /// Map of class field names to declared type names (persists across methods in the same class)
    field_types: HashMap<String, String>,

    /// Map of class field names to first generic type argument (persists across methods)
    field_type_args: HashMap<String, String>,

    /// Map of class field names to Spring `@Qualifier` / `@Named` values (persists across methods)
    field_qualifiers: HashMap<String, String>,

    /// Type-aware analyzer for reducing false positives
    type_analyzer: TypeAwareAnalyzer,

    /// Registry of taint sources
    source_registry: &'a SourceRegistry,

    /// Registry of method summaries for common library methods (plus bytecode-derived JAR summaries)
    method_summaries: Cow<'a, MethodSummaryRegistry>,

    /// Per-file / inner-class / workspace method summaries computed from source ASTs
    local_summaries: SummaryScope,

    /// Simple name of the currently analyzed class (for resolving unqualified/this calls)
    current_class_name: Option<String>,

    /// Registry of known sanitizers
    sanitizer_registry: SanitizerRegistry,

    /// Unified workspace semantic index (type hierarchy, Spring DI, polymorphic summaries, return types)
    semantic_index: Option<std::sync::Arc<crate::semantic_index::WorkspaceSemanticIndex>>,
}

impl<'a> TaintTracker<'a> {
    /// Create a new taint tracker with default built-in method summaries
    #[must_use]
    pub fn new(
        source_registry: &'a SourceRegistry,
        type_analyzer: TypeAwareAnalyzer,
        sanitizer_registry: SanitizerRegistry,
    ) -> Self {
        Self {
            tainted_vars: HashMap::new(),
            tainted_params: HashSet::new(),
            prepared_statements: HashSet::new(),
            tainted_arrays: HashMap::new(),
            precise_arrays: HashSet::new(),
            tainted_collections: HashMap::new(),
            list_elements: HashMap::new(),
            map_entries: HashMap::new(),
            const_vars: HashMap::new(),
            tainted_lambdas: HashMap::new(),
            tainted_fields: HashMap::new(),
            var_types: HashMap::new(),
            var_type_args: HashMap::new(),
            var_qualifiers: HashMap::new(),
            field_types: HashMap::new(),
            field_type_args: HashMap::new(),
            field_qualifiers: HashMap::new(),
            type_analyzer,
            source_registry,
            method_summaries: Cow::Owned(MethodSummaryRegistry::new()),
            local_summaries: SummaryScope::default(),
            current_class_name: None,
            sanitizer_registry,
            semantic_index: None,
        }
    }

    /// Create a new taint tracker borrowing a shared method summary registry
    /// (including bytecode-derived JAR library summaries).
    #[must_use]
    pub fn with_summaries(
        source_registry: &'a SourceRegistry,
        type_analyzer: TypeAwareAnalyzer,
        sanitizer_registry: SanitizerRegistry,
        method_summaries: &'a MethodSummaryRegistry,
    ) -> Self {
        Self {
            tainted_vars: HashMap::new(),
            tainted_params: HashSet::new(),
            prepared_statements: HashSet::new(),
            tainted_arrays: HashMap::new(),
            precise_arrays: HashSet::new(),
            tainted_collections: HashMap::new(),
            list_elements: HashMap::new(),
            map_entries: HashMap::new(),
            const_vars: HashMap::new(),
            tainted_lambdas: HashMap::new(),
            tainted_fields: HashMap::new(),
            var_types: HashMap::new(),
            var_type_args: HashMap::new(),
            var_qualifiers: HashMap::new(),
            field_types: HashMap::new(),
            field_type_args: HashMap::new(),
            field_qualifiers: HashMap::new(),
            type_analyzer,
            source_registry,
            method_summaries: Cow::Borrowed(method_summaries),
            local_summaries: SummaryScope::default(),
            current_class_name: None,
            sanitizer_registry,
            semantic_index: None,
        }
    }

    /// Attach a workspace semantic index for hierarchy, DI, return-type, and polymorphic resolution.
    pub fn set_semantic_index(
        &mut self,
        index: std::sync::Arc<crate::semantic_index::WorkspaceSemanticIndex>,
    ) {
        self.semantic_index = Some(index);
    }

    /// Borrow the attached workspace semantic index, if any.
    #[must_use]
    pub fn semantic_index(&self) -> Option<&crate::semantic_index::WorkspaceSemanticIndex> {
        self.semantic_index.as_deref()
    }

    /// Set the simple name of the class currently being analyzed.
    pub fn set_current_class(&mut self, class_name: Option<String>) {
        self.current_class_name = class_name;
    }

    /// Simple name of the class currently being analyzed, if known.
    #[must_use]
    pub fn current_class(&self) -> Option<&str> {
        self.current_class_name.as_deref()
    }

    /// Register a local (per-file inner-class or workspace) method summary.
    pub fn add_local_summary(&mut self, class_name: String, summary: MethodSummary) {
        self.local_summaries.insert(class_name, summary);
    }

    /// All source-level summaries this tracker sees (used when seeding sub-analyzers).
    #[must_use]
    pub const fn local_summaries(&self) -> &SummaryScope {
        &self.local_summaries
    }

    /// Replace the source-level summaries this tracker sees.
    pub fn set_local_summaries(&mut self, summaries: SummaryScope) {
        self.local_summaries = summaries;
    }

    /// Check if a variable is tainted
    #[must_use]
    pub fn is_tainted(&self, var: &str) -> Option<&TaintState> {
        self.tainted_vars.get(var)
    }

    /// Mark a variable as tainted with the given state
    pub fn mark_tainted(&mut self, var: String, state: TaintState) {
        self.const_vars.remove(&var);
        self.tainted_vars.insert(var, state);
    }

    /// Replace a variable binding's taint and return its previous state.
    pub(crate) fn replace_taint(
        &mut self,
        var: &str,
        state: Option<TaintState>,
    ) -> Option<TaintState> {
        self.const_vars.remove(var);
        match state {
            Some(state) => self.tainted_vars.insert(var.to_string(), state),
            None => self.tainted_vars.remove(var),
        }
    }

    /// Check if a variable is a PreparedStatement
    #[must_use]
    pub fn is_prepared_statement(&self, var: &str) -> bool {
        self.prepared_statements.contains(var)
    }

    /// Mark a variable as a PreparedStatement
    pub fn mark_prepared_statement(&mut self, var: String) {
        self.prepared_statements.insert(var);
    }

    /// Check if a field is tainted
    #[must_use]
    pub fn is_field_tainted(&self, field: &str) -> Option<&TaintState> {
        self.tainted_fields.get(field)
    }

    /// Mark a field as tainted with the given state
    pub fn mark_field_tainted(&mut self, field: &str, state: TaintState) {
        self.tainted_fields.insert(field.to_string(), state);
    }

    /// Reset taint tracking state (called when entering a new method)
    /// Note: Fields and local summaries are NOT reset - they persist across methods
    pub fn reset(&mut self) {
        self.tainted_vars.clear();
        self.tainted_params.clear();
        self.prepared_statements.clear();
        self.tainted_arrays.clear();
        self.precise_arrays.clear();
        self.tainted_collections.clear();
        self.list_elements.clear();
        self.map_entries.clear();
        self.const_vars.clear();
        self.tainted_lambdas.clear();
        self.var_types.clear();
        self.var_type_args.clear();
        self.var_qualifiers.clear();
        // Intentionally NOT clearing tainted_fields, field_types, field_qualifiers, or local_summaries
    }

    /// Capture a snapshot of intraprocedural taint & constant state before branching.
    #[must_use]
    pub fn snapshot(&self) -> TaintSnapshot {
        TaintSnapshot {
            tainted_vars: self.tainted_vars.clone(),
            tainted_arrays: self.tainted_arrays.clone(),
            precise_arrays: self.precise_arrays.clone(),
            tainted_collections: self.tainted_collections.clone(),
            list_elements: self.list_elements.clone(),
            map_entries: self.map_entries.clone(),
            const_vars: self.const_vars.clone(),
        }
    }

    /// Restore intraprocedural taint & constant state from a snapshot.
    pub fn restore(&mut self, snap: TaintSnapshot) {
        self.tainted_vars = snap.tainted_vars;
        self.tainted_arrays = snap.tainted_arrays;
        self.precise_arrays = snap.precise_arrays;
        self.tainted_collections = snap.tainted_collections;
        self.list_elements = snap.list_elements;
        self.map_entries = snap.map_entries;
        self.const_vars = snap.const_vars;
    }

    /// Conservatively join another branch's snapshot into the current state.
    /// - Variable/array/collection taint: union (tainted in either branch => tainted).
    /// - Constant bindings: intersection (kept only if both branches agree on exact value).
    pub fn join_branch(&mut self, other: TaintSnapshot) {
        // Union tainted_vars
        for (k, v) in other.tainted_vars {
            self.tainted_vars.entry(k).or_insert(v);
        }

        // Union coarse tainted_collections
        for (k, v) in other.tainted_collections {
            self.tainted_collections.entry(k).or_insert(v);
        }

        // Merge arrays: if both branches have identical precise arrays, keep precise;
        // otherwise union tainted elements and drop precision for differing arrays.
        for (k, other_elems) in other.tainted_arrays {
            match self.tainted_arrays.get_mut(&k) {
                Some(self_elems) => {
                    let max_len = self_elems.len().max(other_elems.len());
                    self_elems.resize(max_len, None);
                    for (slot, o) in self_elems.iter_mut().zip(other_elems.into_iter()) {
                        if slot.is_none() && o.is_some() {
                            *slot = o;
                        }
                    }
                    if !other.precise_arrays.contains(&k) {
                        self.precise_arrays.remove(&k);
                    }
                }
                None => {
                    self.tainted_arrays.insert(k.clone(), other_elems);
                    self.precise_arrays.remove(&k);
                }
            }
        }

        // Merge precise lists conservatively: if both branches agree keep, else promote any taint to coarse
        let list_keys: HashSet<String> = self
            .list_elements
            .keys()
            .chain(other.list_elements.keys())
            .cloned()
            .collect();
        for k in list_keys {
            let a = self.list_elements.get(&k);
            let b = other.list_elements.get(&k);
            let same_shape = match (a, b) {
                (Some(va), Some(vb)) => {
                    va.len() == vb.len()
                        && va
                            .iter()
                            .zip(vb.iter())
                            .all(|(x, y)| x.is_some() == y.is_some())
                }
                _ => false,
            };
            if !same_shape {
                let any_taint = a
                    .and_then(|v| v.iter().find_map(|e| e.clone()))
                    .or_else(|| b.and_then(|v| v.iter().find_map(|e| e.clone())));
                self.list_elements.remove(&k);
                if let Some(t) = any_taint {
                    self.tainted_collections.entry(k).or_insert(t);
                }
            }
        }

        // Merge precise maps conservatively: merge keys, unioning taint per key
        for (k, other_map) in other.map_entries {
            if self.tainted_collections.contains_key(&k) {
                self.map_entries.remove(&k);
                if let Some(t) = other_map.into_values().find_map(|v| v) {
                    self.tainted_collections.entry(k).or_insert(t);
                }
            } else {
                let entry = self.map_entries.entry(k).or_default();
                for (mk, mv) in other_map {
                    if let Some(taint) = mv {
                        entry.entry(mk).or_insert(Some(taint));
                    } else {
                        entry.entry(mk).or_insert(None);
                    }
                }
            }
        }

        // Intersection of const_vars (only keep if both branches agree on exact value)
        self.const_vars.retain(|k, v| {
            other.const_vars.get(k) == Some(v) && !self.tainted_vars.contains_key(k)
        });
    }

    /// Record a statically known constant value for a local variable.
    pub fn set_const_var(&mut self, var: String, val: ConstVal) {
        self.const_vars.insert(var, val);
    }

    /// Forget any known constant value for a local variable.
    pub fn clear_const_var(&mut self, var: &str) {
        self.const_vars.remove(var);
    }

    /// Evaluate an expression AST node using currently known local constant bindings.
    #[must_use]
    pub fn eval_const(&self, node: &SyntaxNode) -> Option<ConstVal> {
        eval_const_expr(node, &self.const_vars)
    }

    /// Initialize field taint state from pre-collected class-level analysis
    /// This is called before scanning a class to set up cross-method field taint tracking
    pub fn initialize_field_taint(&mut self, field_taint: HashMap<String, TaintState>) {
        self.tainted_fields = field_taint;
    }

    /// Get a clone of the current field taint state
    /// Used to collect field taint from first-pass analysis
    #[must_use]
    pub fn get_field_taint(&self) -> HashMap<String, TaintState> {
        self.tainted_fields.clone()
    }

    /// Get all tainted variable names (for debugging)
    #[must_use]
    pub fn get_tainted_var_names(&self) -> Vec<String> {
        self.tainted_vars.keys().cloned().collect()
    }

    /// Clear all field taint state and class-field metadata
    /// Called between class analyses
    pub fn clear_field_taint(&mut self) {
        self.tainted_fields.clear();
        self.field_types.clear();
        self.field_type_args.clear();
        self.field_qualifiers.clear();
    }

    /// Clear taint on a local variable or parameter after a clean overwrite (`x = "safe"`).
    pub fn mark_clean(&mut self, var: &str) {
        self.tainted_vars.remove(var);
        self.tainted_params.remove(var);
        self.tainted_arrays.remove(var);
        self.precise_arrays.remove(var);
        self.tainted_collections.remove(var);
        self.list_elements.remove(var);
        self.map_entries.remove(var);
    }

    pub fn set_var_type(&mut self, var: String, type_name: String) {
        self.var_types.insert(var, type_name);
    }

    pub fn set_var_type_arg(&mut self, var: String, type_arg: String) {
        self.var_type_args.insert(var, type_arg);
    }

    pub fn set_var_qualifier(&mut self, var: String, qualifier: String) {
        self.var_qualifiers.insert(var, qualifier);
    }

    pub fn set_field_type(&mut self, field: String, type_name: String) {
        self.field_types.insert(field, type_name);
    }

    pub fn set_field_type_arg(&mut self, field: String, type_arg: String) {
        self.field_type_args.insert(field, type_arg);
    }

    pub fn set_field_qualifier(&mut self, field: String, qualifier: String) {
        self.field_qualifiers.insert(field, qualifier);
    }

    #[must_use]
    pub fn get_var_type(&self, var: &str) -> Option<&str> {
        self.var_types
            .get(var)
            .or_else(|| self.field_types.get(var))
            .map(std::string::String::as_str)
    }

    #[must_use]
    pub fn get_var_type_arg(&self, var: &str) -> Option<&str> {
        self.var_type_args
            .get(var)
            .or_else(|| self.field_type_args.get(var))
            .map(std::string::String::as_str)
    }

    #[must_use]
    pub fn get_var_qualifier(&self, var: &str) -> Option<&str> {
        self.var_qualifiers
            .get(var)
            .or_else(|| self.field_qualifiers.get(var))
            .map(std::string::String::as_str)
    }

    /// Infer the static return type (raw simple type + optional first generic type argument)
    /// of a Java expression using local/field declarations, built-in JDK fluent rules
    /// (`Optional`, `Stream`, `Collection`, `StringBuilder`), and the workspace semantic index.
    #[must_use]
    pub fn infer_expr_return_type(
        &self,
        node: &SyntaxNode,
    ) -> Option<crate::semantic_index::ReturnTypeInfo> {
        use crate::scanner::utilities::{first_class_type_arg, simple_class_type_name};
        use crate::semantic_index::ReturnTypeInfo;

        match node.kind() {
            SyntaxKind::NAME_EXPR => {
                let name = Self::get_receiver_name(node)?;
                if let Some(ty) = self.get_var_type(&name) {
                    return Some(ReturnTypeInfo {
                        raw_type: ty.to_string(),
                        type_arg: self.get_var_type_arg(&name).map(ToString::to_string),
                    });
                }
                if name.chars().next().is_some_and(char::is_uppercase) {
                    return Some(ReturnTypeInfo {
                        raw_type: name,
                        type_arg: None,
                    });
                }
                None
            }
            SyntaxKind::FIELD_ACCESS_EXPR => {
                let field_name = node
                    .children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .filter(|t| t.kind() == SyntaxKind::IDENT)
                    .last()
                    .map(|t| t.text().to_string())?;
                self.get_var_type(&field_name).map(|ty| ReturnTypeInfo {
                    raw_type: ty.to_string(),
                    type_arg: self.get_var_type_arg(&field_name).map(ToString::to_string),
                })
            }
            SyntaxKind::THIS_EXPR => self.current_class_name.as_ref().map(|cls| ReturnTypeInfo {
                raw_type: cls.clone(),
                type_arg: None,
            }),
            SyntaxKind::NEW_EXPR => {
                let ct = node
                    .children()
                    .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)?;
                Some(ReturnTypeInfo {
                    raw_type: simple_class_type_name(&ct)?,
                    type_arg: first_class_type_arg(&ct),
                })
            }
            SyntaxKind::CAST_EXPR => {
                let ct = node
                    .children()
                    .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)?;
                Some(ReturnTypeInfo {
                    raw_type: simple_class_type_name(&ct)?,
                    type_arg: first_class_type_arg(&ct),
                })
            }
            SyntaxKind::PAREN_EXPR => node
                .children()
                .find(|c| is_expr_kind(c.kind()))
                .and_then(|inner| self.infer_expr_return_type(&inner)),
            SyntaxKind::METHOD_CALL_EXPR => {
                let call = MethodCallExpr::cast(node.clone())?;
                let has_dot = node
                    .children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .any(|t| t.kind() == SyntaxKind::DOT);
                let (method_name, recv_info) = if has_dot {
                    let m = call.name().map(|t| t.text().to_string())?;
                    let r = call
                        .receiver()
                        .and_then(|r| self.infer_expr_return_type(r.syntax()));
                    (m, r)
                } else {
                    let m = call.name().map(|t| t.text().to_string()).or_else(|| {
                        call.receiver()
                            .and_then(|r| Self::get_receiver_name(r.syntax()))
                    })?;
                    let r = self.current_class_name.as_ref().map(|cls| ReturnTypeInfo {
                        raw_type: cls.clone(),
                        type_arg: None,
                    });
                    (m, r)
                };
                let recv = recv_info?;
                if let Some(sem) = self.semantic_index.as_deref() {
                    if let Some(ret) = sem.resolve_method_return_type(
                        &recv.raw_type,
                        recv.type_arg.as_deref(),
                        &method_name,
                    ) {
                        return Some(ret);
                    }
                } else {
                    let empty = crate::semantic_index::WorkspaceSemanticIndex::default();
                    if let Some(ret) = empty.resolve_method_return_type(
                        &recv.raw_type,
                        recv.type_arg.as_deref(),
                        &method_name,
                    ) {
                        return Some(ret);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// The method summary for a call. Checks per-file / workspace source summaries first
    /// (including polymorphic Spring DI & supertype resolution via `WorkspaceSemanticIndex`),
    /// then built-in + bytecode-derived JAR summaries.
    fn summary_for_call(
        &self,
        receiver_name: Option<&str>,
        receiver_node: Option<&SyntaxNode>,
        method_name: &str,
    ) -> Option<Cow<'_, MethodSummary>> {
        let declared_type = receiver_name
            .and_then(|receiver| self.get_var_type(receiver))
            .map(ToString::to_string)
            .or_else(|| {
                receiver_node
                    .and_then(|n| self.infer_expr_return_type(n))
                    .map(|info| info.raw_type)
            });
        let class_key: Option<&str> = match receiver_name {
            None | Some("this") => self.current_class_name.as_deref(),
            _ => declared_type.as_deref().or(receiver_name),
        };
        let qualifier = receiver_name.and_then(|r| self.get_var_qualifier(r));

        if let Some(cls) = class_key {
            if let Some(local) = self.local_summaries.summary(cls, method_name) {
                return Some(Cow::Borrowed(local));
            }
            if let Some(sem) = self.semantic_index.as_deref() {
                if let Some(poly) = sem.lookup_polymorphic_summary(
                    cls,
                    method_name,
                    qualifier,
                    &self.local_summaries,
                ) {
                    return Some(Cow::Owned(poly));
                }
            }
        }
        if let Some(builtin) = self.method_summaries.get_summary(class_key, method_name) {
            return Some(Cow::Borrowed(builtin));
        }
        if let (Some(cls), Some(sem)) = (class_key, self.semantic_index.as_deref()) {
            for sup in sem.supertypes_of(cls) {
                if let Some(builtin) = self
                    .method_summaries
                    .get_summary(Some(sup.as_str()), method_name)
                {
                    return Some(Cow::Borrowed(builtin));
                }
            }
        }
        None
    }

    /// Mark a specific array element as tainted or clean, enabling index-precise lookup
    /// unless the array was previously marked whole-array tainted.
    pub fn set_array_element_taint(
        &mut self,
        array: &str,
        index: usize,
        state: Option<TaintState>,
    ) {
        if self.tainted_arrays.contains_key(array) && !self.precise_arrays.contains(array) {
            if let Some(t) = state {
                self.mark_array_element_tainted(array, index, t);
            }
            return;
        }
        self.precise_arrays.insert(array.to_string());
        let elements = self.tainted_arrays.entry(array.to_string()).or_default();
        if index >= elements.len() {
            elements.resize(index + 1, None);
        }
        elements[index] = state;
    }

    /// Initialize an array with precise per-element taint states from an array initializer `{ e0, e1, ... }`.
    pub fn init_precise_array(&mut self, array: &str, elements: Vec<Option<TaintState>>) {
        self.precise_arrays.insert(array.to_string());
        self.tainted_arrays.insert(array.to_string(), elements);
    }

    /// Mark a specific array element as tainted
    pub fn mark_array_element_tainted(&mut self, array: &str, index: usize, state: TaintState) {
        let elements = self.tainted_arrays.entry(array.to_string()).or_default();

        // Extend the vector if needed
        if index >= elements.len() {
            elements.resize(index + 1, None);
        }

        elements[index] = Some(state);
    }

    /// Check if a specific array element is tainted
    #[must_use]
    pub fn is_array_element_tainted(&self, array: &str, index: usize) -> Option<&TaintState> {
        self.tainted_arrays
            .get(array)
            .and_then(|elements| elements.get(index))
            .and_then(|opt| opt.as_ref())
    }

    /// Check if any element in an array is tainted
    /// Returns true if we don't know the specific index being accessed (conservative)
    #[must_use]
    pub fn is_any_array_element_tainted(&self, array: &str) -> bool {
        self.tainted_arrays
            .get(array)
            .is_some_and(|elements| elements.iter().any(std::option::Option::is_some))
    }

    /// Mark the entire array as tainted (all elements)
    /// This is used when we don't know which specific elements are tainted
    pub fn mark_whole_array_tainted(&mut self, array: &str, state: TaintState) {
        self.precise_arrays.remove(array);
        self.tainted_arrays
            .insert(array.to_string(), vec![Some(state)]);
    }

    /// Get taint state for array access, returning taint if any element is tainted
    /// This implements conservative handling of unknown indices
    #[must_use]
    pub fn get_array_taint(&self, array: &str) -> Option<TaintState> {
        self.tainted_arrays.get(array).and_then(|elements| {
            // Return the first tainted element we find
            elements.iter().find_map(|opt| opt.as_ref()).cloned()
        })
    }

    // ========================================================================
    // Collection Taint Tracking (List, Set, Map, Properties)
    // ========================================================================

    /// Mark a collection as coarsely tainted
    /// This is called when precise element/key tracking is not available
    pub fn mark_collection_tainted(&mut self, collection: &str, state: TaintState) {
        self.list_elements.remove(collection);
        self.map_entries.remove(collection);
        self.tainted_collections
            .insert(collection.to_string(), state);
    }

    /// Initialize an empty precisely-tracked list (e.g., `new ArrayList<>()`).
    pub fn init_precise_list(&mut self, name: &str) {
        self.tainted_collections.remove(name);
        self.tainted_vars.remove(name);
        self.list_elements.insert(name.to_string(), Vec::new());
    }

    /// Initialize an empty precisely-tracked map/properties (e.g., `new HashMap<>()`, `new Properties()`).
    pub fn init_precise_map(&mut self, name: &str) {
        self.tainted_collections.remove(name);
        self.tainted_vars.remove(name);
        self.map_entries.insert(name.to_string(), HashMap::new());
    }

    /// Append an element (tainted or clean) to a list.
    pub fn list_add(&mut self, name: &str, taint: Option<TaintState>) {
        if self.tainted_collections.contains_key(name) {
            if let Some(t) = taint {
                self.tainted_collections
                    .entry(name.to_string())
                    .or_insert(t);
            }
            return;
        }
        self.list_elements
            .entry(name.to_string())
            .or_default()
            .push(taint);
    }

    /// Insert an element at an index in a list, degrading to coarse taint if index is unknown/out of bounds.
    pub fn list_add_at(&mut self, name: &str, index: Option<usize>, taint: Option<TaintState>) {
        if !self.tainted_collections.contains_key(name) {
            if let Some(idx) = index {
                let elems = self.list_elements.entry(name.to_string()).or_default();
                if idx <= elems.len() {
                    elems.insert(idx, taint);
                    return;
                }
            }
        }
        let existing = self
            .list_elements
            .remove(name)
            .and_then(|v| v.into_iter().flatten().next());
        if let Some(t) = taint.or(existing) {
            self.tainted_collections.insert(name.to_string(), t);
        }
    }

    /// Overwrite an element at an index in a list (`list.set(idx, elem)`).
    pub fn list_set(&mut self, name: &str, index: Option<usize>, taint: Option<TaintState>) {
        if !self.tainted_collections.contains_key(name) {
            if let Some(idx) = index {
                let elems = self.list_elements.entry(name.to_string()).or_default();
                if idx < elems.len() {
                    elems[idx] = taint;
                    return;
                }
            }
        }
        let existing = self
            .list_elements
            .remove(name)
            .and_then(|v| v.into_iter().flatten().next());
        if let Some(t) = taint.or(existing) {
            self.tainted_collections.insert(name.to_string(), t);
        }
    }

    /// Remove an element at an index from a list (`list.remove(idx)`).
    pub fn list_remove_at(&mut self, name: &str, index: Option<usize>) {
        if self.tainted_collections.contains_key(name) {
            return;
        }
        if let Some(idx) = index {
            if let Some(elems) = self.list_elements.get_mut(name) {
                if idx < elems.len() {
                    elems.remove(idx);
                    return;
                }
            }
        }
        // Unknown index removed: degrade to coarse if any element was tainted
        if let Some(t) = self
            .list_elements
            .remove(name)
            .and_then(|v| v.into_iter().flatten().next())
        {
            self.tainted_collections.insert(name.to_string(), t);
        }
    }

    /// Put a key/value entry into a `Map` or `Properties`.
    pub fn map_put(&mut self, name: &str, key: Option<String>, taint: Option<TaintState>) {
        if !self.tainted_collections.contains_key(name) {
            if let Some(k) = key {
                self.map_entries
                    .entry(name.to_string())
                    .or_default()
                    .insert(k, taint);
                return;
            }
        }
        // Dynamic key: degrade to coarse taint
        let existing = self
            .map_entries
            .remove(name)
            .and_then(|m| m.into_values().flatten().next());
        if let Some(t) = taint.or(existing) {
            self.tainted_collections.insert(name.to_string(), t);
        }
    }

    /// Remove a key from a `Map` or `Properties`.
    pub fn map_remove(&mut self, name: &str, key: Option<&str>) {
        if let Some(k) = key {
            if let Some(entries) = self.map_entries.get_mut(name) {
                entries.remove(k);
            }
        }
    }

    /// Clear all elements/entries from a collection (`clear()`).
    pub fn collection_clear(&mut self, name: &str) {
        self.tainted_collections.remove(name);
        self.tainted_vars.remove(name);
        if let Some(elems) = self.list_elements.get_mut(name) {
            elems.clear();
        }
        if let Some(entries) = self.map_entries.get_mut(name) {
            entries.clear();
        }
    }

    /// Look up precise element taint for a `List.get(index)` call.
    /// Returns `Some(inner)` when the list is precisely tracked (`inner` is `None` if that index is clean),
    /// or `None` if the variable is not tracked as a precise list.
    #[must_use]
    pub fn get_precise_list_element(
        &self,
        name: &str,
        index: Option<usize>,
    ) -> Option<Option<TaintState>> {
        let elems = self.list_elements.get(name)?;
        if let Some(idx) = index {
            Some(elems.get(idx).cloned().flatten())
        } else {
            Some(elems.iter().find_map(|e| e.clone()))
        }
    }

    /// Look up precise entry taint for a `Map.get(key)` or `Properties.getProperty(key)` call.
    /// Returns `Some(inner)` when the map is precisely tracked (`inner` is `None` if that key is clean/absent),
    /// or `None` if the variable is not tracked as a precise map.
    #[must_use]
    pub fn get_precise_map_entry(
        &self,
        name: &str,
        key: Option<&str>,
    ) -> Option<Option<TaintState>> {
        let entries = self.map_entries.get(name)?;
        if let Some(k) = key {
            Some(entries.get(k).cloned().flatten())
        } else {
            Some(entries.values().find_map(|e| e.clone()))
        }
    }

    /// Check if a collection is tainted (coarsely or via any precise element/entry)
    #[must_use]
    pub fn is_collection_tainted(&self, collection: &str) -> Option<&TaintState> {
        if let Some(t) = self.tainted_collections.get(collection) {
            return Some(t);
        }
        if let Some(elems) = self.list_elements.get(collection) {
            if let Some(t) = elems.iter().find_map(|e| e.as_ref()) {
                return Some(t);
            }
        }
        if let Some(entries) = self.map_entries.get(collection) {
            if let Some(t) = entries.values().find_map(|e| e.as_ref()) {
                return Some(t);
            }
        }
        None
    }

    /// Get taint state for whole-collection access (e.g., passing a `List` to `ProcessBuilder`)
    #[must_use]
    pub fn get_collection_taint(&self, collection: &str) -> Option<TaintState> {
        self.is_collection_tainted(collection).cloned()
    }

    // ========================================================================
    // Lambda Taint Tracking (Phase 4.2)
    // ========================================================================

    /// Mark a lambda as tainted (captures a tainted variable)
    /// This is called when a lambda captures a variable from outer scope that is tainted
    pub fn mark_lambda_tainted(&mut self, lambda_id: String, state: TaintState) {
        self.tainted_lambdas.insert(lambda_id, state);
    }

    /// Check if a lambda is tainted
    #[must_use]
    pub fn is_lambda_tainted(&self, lambda_id: &str) -> Option<&TaintState> {
        self.tainted_lambdas.get(lambda_id)
    }

    /// Get taint state for lambda access
    #[must_use]
    pub fn get_lambda_taint(&self, lambda_id: &str) -> Option<TaintState> {
        self.tainted_lambdas.get(lambda_id).cloned()
    }

    /// Check if an expression is tainted, returning the taint state if so
    pub fn expr_taint(
        &self,
        node: &SyntaxNode,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> Option<TaintState> {
        self.expr_taint_memoized(&mut HashMap::new(), node, node_location, get_code_snippet)
    }

    /// The tracker cannot change during one `expr_taint` call, so each node's
    /// taint is computed once. Without this, a method chain is 2^n: every call
    /// evaluates its receiver more than once, and the receiver is the rest of
    /// the chain.
    fn expr_taint_memoized(
        &self,
        memo: &mut HashMap<SyntaxNode, Option<TaintState>>,
        node: &SyntaxNode,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> Option<TaintState> {
        if let Some(taint) = memo.get(node) {
            return taint.clone();
        }
        let taint = self.expr_taint_uncached(memo, node, node_location, get_code_snippet);
        memo.insert(node.clone(), taint.clone());
        taint
    }

    fn expr_taint_uncached(
        &self,
        memo: &mut HashMap<SyntaxNode, Option<TaintState>>,
        node: &SyntaxNode,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> Option<TaintState> {
        match node.kind() {
            SyntaxKind::NAME_EXPR => {
                // Check if it's a tainted variable or field
                for child in node.children_with_tokens() {
                    if let Some(token) = child.as_token() {
                        // Accept IDENT or keywords that can be used as identifiers
                        let is_identifier_like =
                            token.kind() == SyntaxKind::IDENT || token.kind() == SyntaxKind::TO_KW;

                        if is_identifier_like {
                            let name = token.text().to_string();

                            // First check if it's a variable
                            if let Some(taint) = self.tainted_vars.get(&name) {
                                return Some(taint.clone());
                            }

                            // Check if it's a tainted array or collection passed as a whole
                            // (e.g., Runtime.exec(args, argsEnv), new ProcessBuilder(argList),
                            // PrintWriter.format(fmt, objArray))
                            if let Some(taint) = self.get_array_taint(&name) {
                                return Some(taint);
                            }
                            if let Some(taint) = self.get_collection_taint(&name) {
                                return Some(taint);
                            }

                            // If not a variable, check if it's a field
                            // This handles the case of "field" without "this."
                            if let Some(taint) = self.is_field_tainted(&name) {
                                let location = node_location(node);
                                let code = get_code_snippet(node);
                                return Some(taint.propagate(
                                    location,
                                    format!("Field access: {name}"),
                                    code,
                                ));
                            }
                        }
                    }
                }
                None
            }
            SyntaxKind::METHOD_CALL_EXPR => {
                // First check if this is a numeric conversion - those are safe
                if MethodCallExpr::cast(node.clone()).is_some()
                    && self.type_analyzer.is_sql_safe_type(node)
                {
                    return None;
                }

                // Continue with existing taint checking
                // Check if method call is a taint source
                #[cfg(test)]
                {
                    eprintln!("METHOD_CALL_EXPR structure:");
                    eprintln!("  Text: {:?}", node.text());
                    for child in node.children_with_tokens() {
                        match child {
                            rowan::NodeOrToken::Node(n) => eprintln!("  Node: {:?}", n.kind()),
                            rowan::NodeOrToken::Token(t) => {
                                eprintln!("  Token: {:?} = {:?}", t.kind(), t.text());
                            }
                        }
                    }
                }
                if let Some(call) = MethodCallExpr::cast(node.clone()) {
                    let has_dot = node
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                        .any(|t| t.kind() == SyntaxKind::DOT);

                    let (mut method_name, mut receiver_name) = if has_dot {
                        (
                            call.name().map(|t| t.text().to_string()),
                            call.receiver()
                                .and_then(|r| Self::get_receiver_name(r.syntax())),
                        )
                    } else {
                        // Unqualified call `foo(args)`: AST is `METHOD_CALL_EXPR { NAME_EXPR("foo"), ARG_LIST }`
                        let name = call.name().map(|t| t.text().to_string()).or_else(|| {
                            call.receiver()
                                .and_then(|r| Self::get_receiver_name(r.syntax()))
                        });
                        (name, None)
                    };

                    // Some typed-AST shapes omit a static receiver or name from the
                    // wrapper accessors. Recover them from the nested call node's own
                    // receiver/DOT/name children; no parent-sibling walk is needed.
                    if has_dot && (method_name.is_none() || receiver_name.is_none()) {
                        let (static_method, static_receiver) =
                            Self::extract_static_call_parts(node);
                        if method_name.is_none() {
                            method_name = static_method;
                        }
                        if receiver_name.is_none() {
                            receiver_name = static_receiver;
                        }
                    }

                    #[cfg(test)]
                    eprintln!(
                        "expr_taint(METHOD_CALL): receiver={:?}, method={:?}",
                        receiver_name, method_name
                    );

                    // Check if this is toString() on a tainted StringBuilder/StringBuffer
                    if let Some(ref name) = method_name {
                        if name == "toString" {
                            if let Some(ref recv) = receiver_name {
                                if let Some(taint) = self.tainted_vars.get(recv) {
                                    let location = node_location(node);
                                    let code = get_code_snippet(node);
                                    return Some(taint.propagate(
                                        location,
                                        format!("toString() on tainted StringBuilder '{recv}'"),
                                        code,
                                    ));
                                }
                            }
                        }
                    }

                    if let Some(ref name) = method_name {
                        // Standard read-only JVM runtime properties (os.name, user.dir, java.io.tmpdir, etc.)
                        // are environment constants, not attacker-controlled taint sources.
                        if name == "getProperty"
                            && receiver_name.as_deref() == Some("System")
                            && call
                                .args()
                                .and_then(|al| {
                                    al.syntax().children().find(|c| is_expr_kind(c.kind()))
                                })
                                .and_then(|arg0| self.eval_const(&arg0))
                                .is_some_and(|v| {
                                    matches!(
                                        v.to_java_string().as_str(),
                                        "os.name"
                                            | "os.arch"
                                            | "os.version"
                                            | "user.dir"
                                            | "user.home"
                                            | "user.name"
                                            | "java.home"
                                            | "java.version"
                                            | "java.io.tmpdir"
                                            | "java.vendor"
                                            | "java.vm.name"
                                            | "java.specification.version"
                                            | "java.runtime.version"
                                            | "java.class.version"
                                            | "file.separator"
                                            | "path.separator"
                                            | "line.separator"
                                    )
                                })
                        {
                            return None;
                        }

                        // First try with receiver name (e.g., "request", "req")
                        let mut is_src = self
                            .source_registry
                            .is_source(receiver_name.as_deref(), name);

                        // If not found by name, try with receiver's declared type, inferred fluent
                        // return type, and transitive supertypes (e.g., AuditedRequest extends
                        // HttpServletRequestWrapper -> HttpServletRequest).
                        if is_src.is_none() {
                            let inferred_type: Option<String> = receiver_name
                                .as_deref()
                                .and_then(|r| self.get_var_type(r))
                                .map(ToString::to_string)
                                .or_else(|| {
                                    call.receiver()
                                        .and_then(|r| self.infer_expr_return_type(r.syntax()))
                                        .map(|info| info.raw_type)
                                });
                            if let Some(ref recv_type) = inferred_type {
                                is_src = self
                                    .source_registry
                                    .is_source(Some(recv_type.as_str()), name);
                                if is_src.is_none() {
                                    if let Some(sem) = self.semantic_index.as_deref() {
                                        for sup in sem.supertypes_of(recv_type) {
                                            if let Some(found) = self
                                                .source_registry
                                                .is_source(Some(sup.as_str()), name)
                                            {
                                                is_src = Some(found);
                                                break;
                                            }
                                        }
                                    }
                                }
                                #[cfg(test)]
                                if is_src.is_some() {
                                    eprintln!(
                                        "  is_source found via type/hierarchy: {:?} -> {}",
                                        receiver_name, recv_type
                                    );
                                }
                            }
                        }

                        #[cfg(test)]
                        eprintln!("  is_source result: {:?}", is_src);
                        if let Some(source_kind) = is_src {
                            // Create taint state for this source with appropriate trust level
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            let source_desc = receiver_name
                                .map_or_else(|| name.clone(), |recv| format!("{recv}.{name}"));
                            let trust_level = source_kind.trust_level();
                            return Some(TaintState::tainted_with_kind(
                                source_desc,
                                location,
                                code,
                                VulnTypes::all_vulns(),
                                trust_level,
                                source_kind,
                            ));
                        }
                    }

                    // Precise element/key lookup for tracked Lists, Maps, and Properties
                    if let (Some(ref name), Some(ref recv)) = (&method_name, &receiver_name) {
                        if matches!(name.as_str(), "get" | "getProperty" | "getOrDefault") {
                            let call_args: Vec<SyntaxNode> = call
                                .args()
                                .map(|al| {
                                    al.syntax()
                                        .children()
                                        .filter(|c| is_expr_kind(c.kind()))
                                        .collect()
                                })
                                .unwrap_or_default();
                            if name == "get" && call_args.len() == 1 {
                                let idx = self
                                    .eval_const(&call_args[0])
                                    .and_then(|v| v.as_int())
                                    .and_then(|i| usize::try_from(i).ok());
                                if let Some(elem_taint) = self.get_precise_list_element(recv, idx) {
                                    return elem_taint.map(|t| {
                                        let location = node_location(node);
                                        let code = get_code_snippet(node);
                                        t.propagate(
                                            location,
                                            format!("Precise list access: {recv}.get(...)"),
                                            code,
                                        )
                                    });
                                }
                                let key =
                                    self.eval_const(&call_args[0]).map(|v| v.to_java_string());
                                if let Some(entry_taint) =
                                    self.get_precise_map_entry(recv, key.as_deref())
                                {
                                    return entry_taint.map(|t| {
                                        let location = node_location(node);
                                        let code = get_code_snippet(node);
                                        t.propagate(
                                            location,
                                            format!("Precise map access: {recv}.get(...)"),
                                            code,
                                        )
                                    });
                                }
                            } else if matches!(name.as_str(), "getProperty" | "getOrDefault")
                                && !call_args.is_empty()
                            {
                                let key =
                                    self.eval_const(&call_args[0]).map(|v| v.to_java_string());
                                if let Some(entries) = self.map_entries.get(recv) {
                                    if let Some(ref k) = key {
                                        if let Some(entry) = entries.get(k) {
                                            return entry.clone().map(|t| {
                                                let location = node_location(node);
                                                let code = get_code_snippet(node);
                                                t.propagate(
                                                    location,
                                                    format!("Precise property access: {recv}.{name}({k})"),
                                                    code,
                                                )
                                            });
                                        }
                                        // Key absent: check default value argument if provided
                                        if let Some(default_arg) = call_args.get(1) {
                                            return self.expr_taint_memoized(
                                                memo,
                                                default_arg,
                                                node_location,
                                                get_code_snippet,
                                            );
                                        }
                                        return None;
                                    }
                                    // Dynamic key: conservative over entries + default arg
                                    if let Some(t) = entries.values().find_map(|e| e.clone()) {
                                        let location = node_location(node);
                                        let code = get_code_snippet(node);
                                        return Some(t.propagate(
                                            location,
                                            format!("Dynamic property access on {recv}"),
                                            code,
                                        ));
                                    }
                                    if let Some(default_arg) = call_args.get(1) {
                                        return self.expr_taint_memoized(
                                            memo,
                                            default_arg,
                                            node_location,
                                            get_code_snippet,
                                        );
                                    }
                                    return None;
                                }
                            }
                        }
                    }

                    // Check method summaries for known library methods
                    if let Some(ref name) = method_name {
                        let recv_syntax = call.receiver().map(|r| r.syntax().clone());
                        if let Some(summary) = self.summary_for_call(
                            receiver_name.as_deref(),
                            recv_syntax.as_ref(),
                            name,
                        ) {
                            let apply_summary = |mut taint: TaintState,
                                                 location: crate::finding::Location,
                                                 desc: String,
                                                 code: String|
                             -> Option<TaintState> {
                                if !summary.sanitized_for.is_empty() {
                                    taint = taint.sanitize(summary.sanitized_for);
                                    if !taint.is_tainted() {
                                        return None;
                                    }
                                }
                                if summary.derived_trust {
                                    taint = taint.with_trust_level(TrustLevel::Derived);
                                }
                                Some(taint.propagate(location, desc, code))
                            };

                            #[cfg(test)]
                            eprintln!(
                                "  Found method summary for {}.{}",
                                receiver_name.as_deref().unwrap_or("?"),
                                name
                            );

                            match &summary.taint_behavior {
                                TaintBehavior::AlwaysClean => {
                                    // Method sanitizes input (e.g., Integer.parseInt)
                                    #[cfg(test)]
                                    eprintln!("  -> AlwaysClean, returning None");
                                    return None;
                                }
                                TaintBehavior::AlwaysTainted => {
                                    // Method always returns tainted data (e.g., ObjectInputStream.readObject)
                                    // This is used for deserialization methods that return attacker-controlled objects
                                    // Deserialization sources are SemiTrusted since the data typically comes from
                                    // internal systems (though the actual risk depends on context)
                                    let location = node_location(node);
                                    let code = get_code_snippet(node);
                                    let source_desc = receiver_name.as_ref().map_or_else(
                                        || name.clone(),
                                        |recv| format!("{recv}.{name}"),
                                    );
                                    #[cfg(test)]
                                    eprintln!("  -> AlwaysTainted, creating taint from deserialization source: {}", source_desc);
                                    let mut taint = TaintState::tainted_with_kind(
                                        source_desc,
                                        location,
                                        code,
                                        VulnTypes::all_vulns(),
                                        TrustLevel::SemiTrusted, // Deserialization typically from internal sources
                                        crate::sources::SourceKind::Deserialization,
                                    );
                                    if !summary.sanitized_for.is_empty() {
                                        taint = taint.sanitize(summary.sanitized_for);
                                        if !taint.is_tainted() {
                                            return None;
                                        }
                                    }
                                    if summary.derived_trust {
                                        taint = taint.with_trust_level(TrustLevel::Derived);
                                    }
                                    return Some(taint);
                                }
                                TaintBehavior::PropagatesReceiver => {
                                    // Method returns tainted if receiver is tainted (e.g., String.toLowerCase)
                                    if let Some(receiver) = call.receiver() {
                                        if let Some(taint) = self.expr_taint_memoized(
                                            memo,
                                            receiver.syntax(),
                                            node_location,
                                            get_code_snippet,
                                        ) {
                                            let location = node_location(node);
                                            let code = get_code_snippet(node);
                                            #[cfg(test)]
                                            eprintln!(
                                                "  -> PropagatesReceiver, receiver is tainted"
                                            );
                                            return apply_summary(
                                                taint,
                                                location,
                                                format!(
                                                    "Method {}.{} propagates taint from receiver",
                                                    receiver_name.as_deref().unwrap_or("?"),
                                                    name
                                                ),
                                                code,
                                            );
                                        }
                                    }
                                    if summary.exact {
                                        return None;
                                    }
                                }
                                TaintBehavior::PropagatesArg { arg_index } => {
                                    // Method returns tainted if specific argument is tainted
                                    if let Some(args) = call.args() {
                                        let args_vec: Vec<_> = args.args().collect();
                                        if let Some(arg) = args_vec.get(*arg_index) {
                                            if let Some(taint) = self.expr_taint_memoized(
                                                memo,
                                                arg.syntax(),
                                                node_location,
                                                get_code_snippet,
                                            ) {
                                                let location = node_location(node);
                                                let code = get_code_snippet(node);
                                                #[cfg(test)]
                                                eprintln!(
                                                    "  -> PropagatesArg[{}], arg is tainted",
                                                    arg_index
                                                );
                                                return apply_summary(
                                                    taint,
                                                    location,
                                                    format!("Method {}.{} propagates taint from argument {}", receiver_name.as_deref().unwrap_or("?"), name, arg_index),
                                                    code,
                                                );
                                            }
                                        }
                                    }
                                    if summary.exact {
                                        return None;
                                    }
                                }
                                TaintBehavior::CombinesArgs { arg_indices } => {
                                    // Method returns tainted if any specified argument is tainted
                                    if let Some(args) = call.args() {
                                        let args_vec: Vec<_> = args.args().collect();
                                        for &idx in arg_indices {
                                            if let Some(arg) = args_vec.get(idx) {
                                                if let Some(taint) = self.expr_taint_memoized(
                                                    memo,
                                                    arg.syntax(),
                                                    node_location,
                                                    get_code_snippet,
                                                ) {
                                                    let location = node_location(node);
                                                    let code = get_code_snippet(node);
                                                    #[cfg(test)]
                                                    eprintln!(
                                                        "  -> CombinesArgs, arg[{}] is tainted",
                                                        idx
                                                    );
                                                    return apply_summary(
                                                        taint,
                                                        location,
                                                        format!("Method {}.{} propagates taint from arguments", receiver_name.as_deref().unwrap_or("?"), name),
                                                        code,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    if summary.exact {
                                        return None;
                                    }
                                }
                                TaintBehavior::PropagatesAll => {
                                    // Method returns tainted if receiver OR any argument is tainted
                                    // Check receiver first
                                    if let Some(receiver) = call.receiver() {
                                        if let Some(taint) = self.expr_taint_memoized(
                                            memo,
                                            receiver.syntax(),
                                            node_location,
                                            get_code_snippet,
                                        ) {
                                            let location = node_location(node);
                                            let code = get_code_snippet(node);
                                            #[cfg(test)]
                                            eprintln!("  -> PropagatesAll, receiver is tainted");
                                            return apply_summary(
                                                taint,
                                                location,
                                                format!(
                                                    "Method {}.{} propagates taint",
                                                    receiver_name.as_deref().unwrap_or("?"),
                                                    name
                                                ),
                                                code,
                                            );
                                        }
                                    }
                                    // Check arguments
                                    if let Some(args) = call.args() {
                                        for arg in args.args() {
                                            if let Some(taint) = self.expr_taint_memoized(
                                                memo,
                                                arg.syntax(),
                                                node_location,
                                                get_code_snippet,
                                            ) {
                                                let location = node_location(node);
                                                let code = get_code_snippet(node);
                                                #[cfg(test)]
                                                eprintln!(
                                                    "  -> PropagatesAll, argument is tainted"
                                                );
                                                return apply_summary(
                                                    taint,
                                                    location,
                                                    format!("Method {}.{} propagates taint from argument", receiver_name.as_deref().unwrap_or("?"), name),
                                                    code,
                                                );
                                            }
                                        }
                                    }
                                    if summary.exact {
                                        return None;
                                    }
                                }
                                TaintBehavior::TaintsReceiver { .. }
                                | TaintBehavior::TaintsReceiverFromValue { .. } => {
                                    // These behaviors mark the RECEIVER as tainted (handled in scanner.rs),
                                    // but don't propagate taint to the return value.
                                    // Collection mutation methods like add(), put() don't return tainted data,
                                    // they just mark the collection as tainted for later get() calls.
                                    #[cfg(test)]
                                    eprintln!("  -> TaintsReceiver behavior - return value not tainted (handled in scanner)");
                                    // Don't return here - fall through to check if receiver is already tainted
                                }
                            }
                        }
                    }

                    // Check if this method is a known sanitizer (e.g., Pattern.quote),
                    // consulting declared type and transitive supertypes as well.
                    if let Some(ref name) = method_name {
                        let recv_syntax = call.receiver().map(|r| r.syntax().clone());
                        if let Some(sanitizes) = self.lookup_sanitizer_with_hierarchy(
                            receiver_name.as_deref(),
                            recv_syntax.as_ref(),
                            name,
                        ) {
                            let mut input_taint: Option<TaintState> = None;

                            if let Some(receiver) = call.receiver() {
                                if let Some(taint) = self.expr_taint_memoized(
                                    memo,
                                    receiver.syntax(),
                                    node_location,
                                    get_code_snippet,
                                ) {
                                    input_taint = Some(taint);
                                }
                            }

                            if input_taint.is_none() {
                                if let Some(args) = call.args() {
                                    for arg in args.args() {
                                        if let Some(taint) = self.expr_taint_memoized(
                                            memo,
                                            arg.syntax(),
                                            node_location,
                                            get_code_snippet,
                                        ) {
                                            input_taint = Some(taint);
                                            break;
                                        }
                                    }
                                }
                            }

                            if let Some(taint) = input_taint {
                                let location = node_location(node);
                                let code = get_code_snippet(node);
                                let sanitized = taint.sanitize(sanitizes);

                                if sanitized.is_clean() {
                                    return None;
                                }

                                let desc = format!(
                                    "Sanitized via {}.{}",
                                    receiver_name.as_deref().unwrap_or("?"),
                                    name
                                );
                                return Some(sanitized.propagate(location, desc, code));
                            }
                        }
                    }

                    // Fluent Optional / Stream / Collection pipeline propagation with
                    // method-reference and lambda sanitizer awareness (e.g.,
                    // `Optional.of(raw).map(HtmlUtils::htmlEscape).orElse("")` or
                    // `items.stream().map(s -> HtmlUtils.htmlEscape(s)).collect(...)`).
                    if let Some(ref name) = method_name {
                        match self.eval_fluent_pipeline_taint(
                            memo,
                            node,
                            &call,
                            receiver_name.as_deref(),
                            name,
                            node_location,
                            get_code_snippet,
                        ) {
                            FluentTaintResult::Tainted(taint) => return Some(taint),
                            FluentTaintResult::Clean => return None,
                            FluentTaintResult::NotFluent => {}
                        }
                    }

                    // Check if receiver is tainted - if so, method call propagates taint
                    if let Some(receiver) = call.receiver() {
                        if let Some(taint) = self.expr_taint_memoized(
                            memo,
                            receiver.syntax(),
                            node_location,
                            get_code_snippet,
                        ) {
                            // Method called on tainted object propagates taint
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            return Some(taint.propagate(
                                location,
                                "Method call on tainted value".to_string(),
                                code,
                            ));
                        }
                    }

                    // Check if any argument is tainted - if so, method call propagates taint
                    // This handles cases like: String result = someMethod(taintedArg)
                    // EXCEPT for numeric parsing methods which sanitize the input
                    // (converting to a number prevents SQL injection, command injection, etc.)
                    #[cfg(test)]
                    eprintln!(
                        "Checking numeric sanitizer: method={:?}, receiver={:?}",
                        method_name, receiver_name
                    );
                    let is_numeric_sanitizer = method_name.as_ref().is_some_and(|m| {
                        let is_parse_method = matches!(
                            m.as_str(),
                            "parseInt"
                                | "parseLong"
                                | "parseShort"
                                | "parseByte"
                                | "parseFloat"
                                | "parseDouble"
                                | "valueOf"
                        );
                        let is_numeric_class = receiver_name.as_ref().is_some_and(|r| {
                            matches!(
                                r.as_str(),
                                "Integer"
                                    | "Long"
                                    | "Short"
                                    | "Byte"
                                    | "Float"
                                    | "Double"
                                    | "BigInteger"
                                    | "BigDecimal"
                            )
                        });
                        is_parse_method && is_numeric_class
                    });

                    if !is_numeric_sanitizer {
                        if let Some(args) = call.args() {
                            for arg in args.args() {
                                if let Some(taint) = self.expr_taint_memoized(
                                    memo,
                                    arg.syntax(),
                                    node_location,
                                    get_code_snippet,
                                ) {
                                    let location = node_location(node);
                                    let code = get_code_snippet(node);

                                    // Phase 9: Conservative method return tainting
                                    // For methods without explicit summaries that take tainted arguments,
                                    // use TrustLevel::Derived to indicate lower confidence.
                                    // This catches cases like custom getter methods that pass tainted data through.
                                    let method_name_str = method_name.as_deref().unwrap_or("");
                                    let recv_syntax = call.receiver().map(|r| r.syntax().clone());
                                    let has_summary = self
                                        .summary_for_call(
                                            receiver_name.as_deref(),
                                            recv_syntax.as_ref(),
                                            method_name_str,
                                        )
                                        .is_some();

                                    if has_summary {
                                        // Method has explicit summary - propagate with original trust level
                                        return Some(taint.propagate(
                                            location,
                                            "Method call with tainted argument".to_string(),
                                            code,
                                        ));
                                    } else if is_likely_data_returning_method(method_name_str) {
                                        // Conservative: method likely returns derived data
                                        // Use Derived trust level for lower confidence
                                        #[cfg(test)]
                                        eprintln!(
                                            "  -> Conservative taint: {} likely returns data derived from tainted arg",
                                            method_name_str
                                        );
                                        return Some(TaintState::tainted_with_trust(
                                            format!(
                                                "Conservative: {method_name_str} may return tainted data"
                                            ),
                                            location,
                                            code,
                                            VulnTypes::all_vulns(),
                                            TrustLevel::Derived,
                                        ));
                                    }
                                    // Method doesn't match data-returning heuristics
                                    // Still propagate but with Derived trust level for safety
                                    return Some(TaintState::tainted_with_trust(
                                        format!(
                                            "Method {method_name_str} called with tainted argument"
                                        ),
                                        location,
                                        code,
                                        VulnTypes::all_vulns(),
                                        TrustLevel::Derived,
                                    ));
                                }
                            }
                        }
                    }
                }

                // Also check if receiver is tainted (for children in general structure)
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        if let Some(taint) =
                            self.expr_taint_memoized(memo, &child, node_location, get_code_snippet)
                        {
                            return Some(taint);
                        }
                    }
                }
                None
            }
            SyntaxKind::BINARY_EXPR => {
                // String concatenation propagates taint
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        if let Some(taint) =
                            self.expr_taint_memoized(memo, &child, node_location, get_code_snippet)
                        {
                            return Some(taint);
                        }
                    }
                }
                None
            }
            SyntaxKind::PAREN_EXPR => {
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        return self.expr_taint_memoized(
                            memo,
                            &child,
                            node_location,
                            get_code_snippet,
                        );
                    }
                }
                None
            }
            SyntaxKind::TERNARY_EXPR => {
                let children: Vec<_> = node.children().filter(|c| is_expr_kind(c.kind())).collect();
                if children.len() >= 3 {
                    if let Some(cond) = self.eval_const(&children[0]).and_then(|v| v.as_bool()) {
                        let live = if cond { &children[1] } else { &children[2] };
                        return self.expr_taint_memoized(
                            memo,
                            live,
                            node_location,
                            get_code_snippet,
                        );
                    }
                }
                // Unknown condition: either branch being tainted makes result tainted
                for child in children.iter().skip(1) {
                    if let Some(taint) =
                        self.expr_taint_memoized(memo, child, node_location, get_code_snippet)
                    {
                        return Some(taint);
                    }
                }
                None
            }
            SyntaxKind::NEW_EXPR => {
                // Handle array initialization: new Type[] { ... }
                // or constructor calls: new ClassName(...)

                // Check for array initialization expression
                if let Some(array_init) = node
                    .children()
                    .find(|c| c.kind() == SyntaxKind::ARRAY_INIT_EXPR)
                {
                    // Check if any element in array initialization is tainted
                    for child in array_init.children() {
                        if is_expr_kind(child.kind()) {
                            if let Some(taint) = self.expr_taint_memoized(
                                memo,
                                &child,
                                node_location,
                                get_code_snippet,
                            ) {
                                let location = node_location(node);
                                let code = get_code_snippet(node);
                                return Some(taint.propagate(
                                    location,
                                    "Array initialized with tainted data".to_string(),
                                    code,
                                ));
                            }
                        }
                    }
                }

                // Check for regular constructor calls with arguments
                if let Some(arg_list) = node.children().find(|c| c.kind() == SyntaxKind::ARG_LIST) {
                    for arg in arg_list.children() {
                        if is_expr_kind(arg.kind()) {
                            if let Some(taint) = self.expr_taint_memoized(
                                memo,
                                &arg,
                                node_location,
                                get_code_snippet,
                            ) {
                                // Propagate taint through constructor
                                let location = node_location(node);
                                let code = get_code_snippet(node);
                                return Some(taint.propagate(
                                    location,
                                    "Tainted data passed to constructor".to_string(),
                                    code,
                                ));
                            }
                        }
                    }
                }
                None
            }
            SyntaxKind::ARRAY_ACCESS_EXPR => {
                // Array access: array[index]
                //
                // The parser wraps the receiver expression and the index expression in a single
                // ARRAY_ACCESS_EXPR node, so the receiver is typically the first expression child.
                let mut expr_children = node.children().filter(|c| is_expr_kind(c.kind()));
                let receiver_expr = expr_children.next()?;
                let index_expr = expr_children.next();

                // Fast-path for simple `name[index]` patterns: check the tracked array state.
                if receiver_expr.kind() == SyntaxKind::NAME_EXPR {
                    if let Some(array_name) = Self::get_receiver_name(&receiver_expr) {
                        if self.precise_arrays.contains(&array_name) {
                            if let Some(idx) = index_expr
                                .as_ref()
                                .and_then(|e| self.eval_const(e))
                                .and_then(|v| v.as_int())
                                .and_then(|i| usize::try_from(i).ok())
                            {
                                return self.is_array_element_tainted(&array_name, idx).map(|t| {
                                    let location = node_location(node);
                                    let code = get_code_snippet(node);
                                    t.propagate(
                                        location,
                                        format!("Precise array access on '{array_name}[{idx}]'"),
                                        code,
                                    )
                                });
                            }
                        }
                        if let Some(taint) = self
                            .get_array_taint(&array_name)
                            .or_else(|| self.is_tainted(&array_name).cloned())
                        {
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            return Some(taint.propagate(
                                location,
                                format!("Array access on tainted array '{array_name}'"),
                                code,
                            ));
                        }
                    }
                }

                // Fallback: if the receiver expression itself is tainted (e.g. field access or
                // method returning an array), propagate taint through the access.
                if let Some(taint) =
                    self.expr_taint_memoized(memo, &receiver_expr, node_location, get_code_snippet)
                {
                    let location = node_location(node);
                    let code = get_code_snippet(node);
                    return Some(taint.propagate(
                        location,
                        "Array access on tainted receiver expression".to_string(),
                        code,
                    ));
                }

                None
            }
            SyntaxKind::ARRAY_INIT_EXPR => {
                // Array initialization: { expr1, expr2, ... }
                // Check if any initializer expression is tainted
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        if let Some(taint) =
                            self.expr_taint_memoized(memo, &child, node_location, get_code_snippet)
                        {
                            // Return taint if any element is tainted
                            return Some(taint);
                        }
                    }
                }
                None
            }
            SyntaxKind::FIELD_ACCESS_EXPR => {
                // Field access: this.field or object.field
                // With nested trees, FIELD_ACCESS_EXPR contains:
                //   THIS_EXPR/NAME_EXPR (receiver), DOT, IDENT("fieldName")
                // The field name is the last IDENT token child.

                let field_name_str = node
                    .children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .filter(|t| t.kind() == SyntaxKind::IDENT)
                    .last()
                    .map(|t| t.text().to_string());

                if let Some(ref field_name_str) = field_name_str {
                    tracing::debug!(field = %field_name_str, "Checking field access taint");

                    if let Some(taint) = self.is_field_tainted(field_name_str) {
                        tracing::debug!(field = %field_name_str, "Field is tainted");

                        let location = node_location(node);
                        let code = get_code_snippet(node);
                        return Some(taint.propagate(
                            location,
                            format!("Field access: {field_name_str}"),
                            code,
                        ));
                    }
                    tracing::debug!(field = %field_name_str, "Field is NOT tainted");

                    // Also check if receiver is a tainted variable (e.g., obj.field where obj is tainted)
                    if let Some(receiver) = node.children().next() {
                        if let Some(taint) = self.expr_taint_memoized(
                            memo,
                            &receiver,
                            node_location,
                            get_code_snippet,
                        ) {
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            return Some(taint.propagate(
                                location,
                                format!("Field access on tainted receiver: .{field_name_str}"),
                                code,
                            ));
                        }
                    }
                }
                None
            }
            SyntaxKind::CAST_EXPR => {
                // Cast expression: (Type) expression
                // Taint propagates through the cast - the type changes but the data doesn't
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        if let Some(taint) =
                            self.expr_taint_memoized(memo, &child, node_location, get_code_snippet)
                        {
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            return Some(taint.propagate(
                                location,
                                "Cast expression preserves taint".to_string(),
                                code,
                            ));
                        }
                    }
                }
                None
            }
            SyntaxKind::LAMBDA_EXPR => {
                // Lambda expression: x -> expr or (x, y) -> expr
                // Phase 4.2: Track taint through lambda captures
                //
                // A lambda is tainted if:
                // 1. It captures a tainted variable from outer scope
                // 2. The lambda body produces tainted output
                //
                // For lambda as a value (e.g., Function<String, String> f = s -> tainted + s):
                // We check if the lambda body references any tainted variables

                #[cfg(test)]
                eprintln!("LAMBDA_EXPR detected at: {}", node.text());

                let parameters: HashSet<String> =
                    crate::scanner::utilities::lambda_parameter_names(node)
                        .into_iter()
                        .collect();

                // Scan lambda body for tainted variable references. Parameters
                // shadow same-named variables in the enclosing method and are
                // not captures.
                for desc in node.descendants() {
                    if desc.kind() == SyntaxKind::NAME_EXPR {
                        // Check if this name refers to a tainted variable
                        for token in desc.children_with_tokens() {
                            if let Some(t) = token.as_token() {
                                if t.kind() == SyntaxKind::IDENT {
                                    let var_name = t.text().to_string();

                                    if parameters.contains(&var_name) {
                                        continue;
                                    }

                                    // Check if the captured variable is tainted
                                    if let Some(taint) = self.tainted_vars.get(&var_name) {
                                        let location = node_location(node);
                                        let code = get_code_snippet(node);

                                        #[cfg(test)]
                                        eprintln!(
                                            "  Lambda captures tainted variable: {}",
                                            var_name
                                        );

                                        return Some(taint.propagate(
                                            location,
                                            format!(
                                                "Lambda captures tainted variable '{var_name}'"
                                            ),
                                            code,
                                        ));
                                    }

                                    // Check if the captured field is tainted
                                    if let Some(taint) = self.tainted_fields.get(&var_name) {
                                        let location = node_location(node);
                                        let code = get_code_snippet(node);

                                        #[cfg(test)]
                                        eprintln!("  Lambda captures tainted field: {}", var_name);

                                        return Some(taint.propagate(
                                            location,
                                            format!("Lambda captures tainted field '{var_name}'"),
                                            code,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }

                None
            }
            SyntaxKind::METHOD_REF_EXPR => {
                // Method reference: Object::method
                // Phase 4.2: Method references can propagate taint from the receiver
                //
                // For example: taintedObj::toString would be tainted
                // Check if the receiver (before ::) is tainted

                #[cfg(test)]
                eprintln!("METHOD_REF_EXPR detected at: {}", node.text());

                // Look for NAME_EXPR siblings that represent the receiver
                if let Some(parent) = node.parent() {
                    for sibling in parent.children() {
                        if sibling.kind() == SyntaxKind::NAME_EXPR {
                            if let Some(receiver_name) = Self::get_receiver_name(&sibling) {
                                #[cfg(test)]
                                eprintln!("  Method reference receiver: {}", receiver_name);

                                // Check if receiver is tainted
                                if let Some(taint) = self.tainted_vars.get(&receiver_name) {
                                    let location = node_location(node);
                                    let code = get_code_snippet(node);

                                    return Some(taint.propagate(
                                        location,
                                        format!(
                                            "Method reference on tainted receiver '{receiver_name}'"
                                        ),
                                        code,
                                    ));
                                }
                            }
                        }
                    }
                }

                None
            }
            _ => None,
        }
    }

    /// Get receiver name from a node (handles NAME_EXPR, FIELD_ACCESS_EXPR, METHOD_CALL_EXPR)
    fn get_receiver_name(node: &SyntaxNode) -> Option<String> {
        match node.kind() {
            SyntaxKind::NAME_EXPR => {
                for child in node.children_with_tokens() {
                    if let Some(token) = child.as_token() {
                        if token.kind().is_identifier() {
                            return Some(token.text().to_string());
                        }
                    }
                }
                None
            }
            SyntaxKind::FIELD_ACCESS_EXPR => {
                FieldAccessExpr::cast(node.clone()).and_then(|access| {
                    access
                        .name()
                        .map(|name_token| name_token.text().to_string())
                })
            }
            SyntaxKind::METHOD_CALL_EXPR => {
                // For chained calls like foo.bar().baz(), get "bar"
                MethodCallExpr::cast(node.clone())
                    .and_then(|call| call.name().map(|name_token| name_token.text().to_string()))
            }
            SyntaxKind::NEW_EXPR => node
                .children()
                .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)
                .and_then(|ct| crate::scanner::utilities::simple_class_type_name(&ct)),
            SyntaxKind::PAREN_EXPR => node
                .children()
                .find(|c| is_expr_kind(c.kind()))
                .and_then(|inner| Self::get_receiver_name(&inner)),
            _ => None,
        }
    }

    /// Extract method name and receiver from a METHOD_CALL_EXPR node.
    /// With nested trees, METHOD_CALL_EXPR contains receiver, DOT, IDENT, ARG_LIST as children.
    fn extract_static_call_parts(node: &SyntaxNode) -> (Option<String>, Option<String>) {
        // With nested trees, `node` IS the METHOD_CALL_EXPR containing everything
        if node.kind() == SyntaxKind::METHOD_CALL_EXPR {
            let mut receiver_name: Option<String> = None;
            let mut method_name: Option<String> = None;
            let mut found_dot = false;

            for elem in node.children_with_tokens() {
                match elem {
                    rowan::NodeOrToken::Node(ref n) => {
                        if !found_dot && n.kind() == SyntaxKind::NAME_EXPR {
                            receiver_name = n
                                .children_with_tokens()
                                .filter_map(rowan::NodeOrToken::into_token)
                                .find(|t| t.kind().is_identifier())
                                .map(|t| t.text().to_string());
                        }
                    }
                    rowan::NodeOrToken::Token(ref t) => {
                        if t.kind() == SyntaxKind::DOT {
                            found_dot = true;
                        } else if found_dot && t.kind().is_identifier() {
                            method_name = Some(t.text().to_string());
                        }
                    }
                }
            }

            if found_dot {
                return (method_name, receiver_name);
            }
        }

        (None, None)
    }

    /// Check for method call patterns like `receiver.method(args)` in direct `METHOD_CALL_EXPR` children.
    /// Delegates to `expr_taint` so method summaries, sanitizers, and precise collections apply uniformly.
    pub fn check_method_call_pattern_taint_in_children(
        &self,
        node: &SyntaxNode,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> Option<TaintState> {
        for child in node.children() {
            if child.kind() != SyntaxKind::METHOD_CALL_EXPR {
                continue;
            }
            if let Some(taint) = self.expr_taint(&child, node_location, get_code_snippet) {
                return Some(taint);
            }
        }

        None
    }

    /// Check if node contains a numeric type conversion pattern
    /// Detects: Integer.parseInt(...), Long.parseLong(...), etc.
    pub fn is_numeric_type_conversion_in_siblings(node: &SyntaxNode) -> bool {
        // With nested trees, look for METHOD_CALL_EXPR descendants
        for child in node.children() {
            if child.kind() != SyntaxKind::METHOD_CALL_EXPR {
                continue;
            }

            let (method_name, class_name) = Self::extract_static_call_parts(&child);

            if let (Some(class), Some(method)) = (class_name, method_name) {
                let is_numeric_class = matches!(
                    class.as_str(),
                    "Integer"
                        | "Long"
                        | "Short"
                        | "Byte"
                        | "Float"
                        | "Double"
                        | "BigInteger"
                        | "BigDecimal"
                );
                let is_parse_method = matches!(
                    method.as_str(),
                    "parseInt"
                        | "parseLong"
                        | "parseShort"
                        | "parseByte"
                        | "parseFloat"
                        | "parseDouble"
                        | "valueOf"
                        | "decode"
                        | "parseUnsignedInt"
                        | "parseUnsignedLong"
                );

                if is_numeric_class && is_parse_method {
                    #[cfg(test)]
                    eprintln!(
                        "Detected numeric conversion in siblings: {}.{}",
                        class, method
                    );
                    return true;
                }
            }
        }

        false
    }

    /// Look up sanitizer coverage by receiver name, declared type, inferred fluent return type,
    /// and transitive supertypes in the workspace semantic index.
    fn lookup_sanitizer_with_hierarchy(
        &self,
        receiver_name: Option<&str>,
        receiver_node: Option<&SyntaxNode>,
        method_name: &str,
    ) -> Option<VulnTypes> {
        if let Some(v) = self
            .sanitizer_registry
            .is_sanitizer(receiver_name, method_name)
        {
            return Some(v);
        }
        let recv_type = receiver_name
            .and_then(|r| self.get_var_type(r))
            .map(ToString::to_string)
            .or_else(|| {
                receiver_node
                    .and_then(|n| self.infer_expr_return_type(n))
                    .map(|info| info.raw_type)
            });
        if let Some(ref ty) = recv_type {
            if let Some(v) = self
                .sanitizer_registry
                .is_sanitizer(Some(ty.as_str()), method_name)
            {
                return Some(v);
            }
            if let Some(sem) = self.semantic_index.as_deref() {
                for sup in sem.supertypes_of(ty) {
                    if let Some(v) = self
                        .sanitizer_registry
                        .is_sanitizer(Some(sup.as_str()), method_name)
                    {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    /// Evaluate taint through Java fluent `Optional` / `Stream` / collection factory pipelines.
    ///
    /// Returns [`FluentTaintResult::Tainted`] / [`FluentTaintResult::Clean`] when the call was
    /// recognized and handled definitively (preserving exact trust levels and applying sanitizer
    /// method-refs/lambdas inside `.map(...)` / `.flatMap(...)`), or
    /// [`FluentTaintResult::NotFluent`] to fall through to generic call handling.
    #[allow(clippy::too_many_arguments)]
    fn eval_fluent_pipeline_taint(
        &self,
        memo: &mut HashMap<SyntaxNode, Option<TaintState>>,
        node: &SyntaxNode,
        call: &MethodCallExpr,
        receiver_name: Option<&str>,
        method_name: &str,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> FluentTaintResult {
        // Static factories that wrap tainted values with original trust level preserved.
        if matches!((receiver_name, method_name), (Some("Optional"), "empty")) {
            return FluentTaintResult::Clean;
        }
        if matches!(
            (receiver_name, method_name),
            (Some("Optional" | "Stream"), "of" | "ofNullable")
                | (Some("Arrays"), "stream" | "asList")
                | (
                    Some("List" | "Set" | "Collections"),
                    "of" | "singletonList" | "singleton"
                )
        ) {
            if let Some(args) = call.args() {
                for arg in args.args() {
                    if let Some(taint) = self.expr_taint_memoized(
                        memo,
                        arg.syntax(),
                        node_location,
                        get_code_snippet,
                    ) {
                        let location = node_location(node);
                        let code = get_code_snippet(node);
                        return FluentTaintResult::Tainted(taint.propagate(
                            location,
                            format!(
                                "Wrapped in {}.{}()",
                                receiver_name.unwrap_or("?"),
                                method_name
                            ),
                            code,
                        ));
                    }
                }
            }
            return FluentTaintResult::Clean;
        }

        // Instance pipeline stages: only trigger when receiver is Optional/Stream/Collection
        // or the method name is unambiguously a fluent Optional/Stream stage.
        let Some(receiver) = call.receiver() else {
            return FluentTaintResult::NotFluent;
        };
        let recv_type = receiver_name
            .and_then(|r| self.get_var_type(r))
            .map(ToString::to_string)
            .or_else(|| {
                self.infer_expr_return_type(receiver.syntax())
                    .map(|i| i.raw_type)
            });
        let is_fluent_recv = recv_type.as_deref().is_some_and(|t| {
            matches!(
                t,
                "Optional"
                    | "Stream"
                    | "List"
                    | "ArrayList"
                    | "LinkedList"
                    | "Set"
                    | "HashSet"
                    | "Collection"
            )
        });

        match method_name {
            "stream" | "parallelStream" | "findFirst" | "findAny" | "toList" | "orElseThrow"
            | "collect" | "distinct" | "sorted" | "limit" | "skip" | "peek" | "filter"
                if is_fluent_recv
                    || matches!(
                        method_name,
                        "stream"
                            | "parallelStream"
                            | "findFirst"
                            | "findAny"
                            | "orElseThrow"
                            | "collect"
                    ) =>
            {
                let recv_taint = self.expr_taint_memoized(
                    memo,
                    receiver.syntax(),
                    node_location,
                    get_code_snippet,
                );
                let location = node_location(node);
                let code = get_code_snippet(node);
                match recv_taint {
                    Some(t) => FluentTaintResult::Tainted(t.propagate(
                        location,
                        format!("Fluent pipeline .{method_name}()"),
                        code,
                    )),
                    None => FluentTaintResult::Clean,
                }
            }
            "orElse" | "orElseGet" => {
                if let Some(recv_taint) = self.expr_taint_memoized(
                    memo,
                    receiver.syntax(),
                    node_location,
                    get_code_snippet,
                ) {
                    let location = node_location(node);
                    let code = get_code_snippet(node);
                    return FluentTaintResult::Tainted(recv_taint.propagate(
                        location,
                        format!("Optional .{method_name}() preserves value taint"),
                        code,
                    ));
                }
                if let Some(args) = call.args() {
                    for arg in args.args() {
                        if let Some(arg_taint) = self.expr_taint_memoized(
                            memo,
                            arg.syntax(),
                            node_location,
                            get_code_snippet,
                        ) {
                            let location = node_location(node);
                            let code = get_code_snippet(node);
                            return FluentTaintResult::Tainted(arg_taint.propagate(
                                location,
                                format!("Optional .{method_name}() fallback taint"),
                                code,
                            ));
                        }
                    }
                }
                FluentTaintResult::Clean
            }
            "map" | "flatMap" => {
                let first_arg = call.args().and_then(|a| a.args().next());
                let is_mapper_arg = first_arg.as_ref().is_some_and(|a| {
                    matches!(
                        a.syntax().kind(),
                        SyntaxKind::METHOD_REF_EXPR | SyntaxKind::LAMBDA_EXPR
                    )
                });
                if !is_fluent_recv && !is_mapper_arg {
                    return FluentTaintResult::NotFluent;
                }

                let recv_taint = self.expr_taint_memoized(
                    memo,
                    receiver.syntax(),
                    node_location,
                    get_code_snippet,
                );
                if let Some(taint) = recv_taint {
                    if let Some(ref mapper) = first_arg {
                        return match self.apply_mapper_to_taint(
                            taint,
                            mapper.syntax(),
                            node,
                            node_location,
                            get_code_snippet,
                        ) {
                            Some(t) => FluentTaintResult::Tainted(t),
                            None => FluentTaintResult::Clean,
                        };
                    }
                    let location = node_location(node);
                    let code = get_code_snippet(node);
                    return FluentTaintResult::Tainted(taint.propagate(
                        location,
                        format!("Fluent .{method_name}() propagates taint"),
                        code,
                    ));
                }

                // Receiver is clean; check if mapper lambda/method-ref captures tainted state.
                if let Some(ref mapper) = first_arg {
                    if let Some(captured) = self.expr_taint_memoized(
                        memo,
                        mapper.syntax(),
                        node_location,
                        get_code_snippet,
                    ) {
                        return FluentTaintResult::Tainted(captured);
                    }
                }
                FluentTaintResult::Clean
            }
            _ => FluentTaintResult::NotFluent,
        }
    }

    /// Transform an incoming stream/Optional element `taint` through a `.map(mapper)` /
    /// `.flatMap(mapper)` argument (`METHOD_REF_EXPR` or `LAMBDA_EXPR`).
    fn apply_mapper_to_taint(
        &self,
        taint: TaintState,
        mapper: &SyntaxNode,
        call_node: &SyntaxNode,
        node_location: &impl Fn(&SyntaxNode) -> crate::finding::Location,
        get_code_snippet: &impl Fn(&SyntaxNode) -> String,
    ) -> Option<TaintState> {
        let location = node_location(call_node);
        let code = get_code_snippet(call_node);

        match mapper.kind() {
            SyntaxKind::METHOD_REF_EXPR => {
                if let Some((ref_recv, ref_method)) = parse_method_ref_parts(mapper) {
                    if is_numeric_parse_pair(&ref_recv, &ref_method) {
                        return None;
                    }
                    if let Some(sanitizes) = self.lookup_sanitizer_with_hierarchy(
                        Some(ref_recv.as_str()),
                        None,
                        &ref_method,
                    ) {
                        let sanitized = taint.sanitize(sanitizes);
                        if sanitized.is_clean() {
                            return None;
                        }
                        return Some(sanitized.propagate(
                            location,
                            format!("Sanitized via method reference {ref_recv}::{ref_method}"),
                            code,
                        ));
                    }
                    if let Some(summary) =
                        self.summary_for_call(Some(ref_recv.as_str()), None, &ref_method)
                    {
                        if matches!(summary.taint_behavior, TaintBehavior::AlwaysClean) {
                            return None;
                        }
                        if !summary.sanitized_for.is_empty() {
                            let sanitized = taint.sanitize(summary.sanitized_for);
                            if sanitized.is_clean() {
                                return None;
                            }
                            return Some(sanitized.propagate(
                                location,
                                format!(
                                    "Sanitized via summarized method reference {ref_recv}::{ref_method}"
                                ),
                                code,
                            ));
                        }
                    }
                }
                Some(taint.propagate(
                    location,
                    "Fluent .map() via method reference".to_string(),
                    code,
                ))
            }
            SyntaxKind::LAMBDA_EXPR => {
                // Find the expression returned by the lambda (expression body or single return stmt).
                let lambda_params: HashSet<String> =
                    crate::scanner::utilities::lambda_parameter_names(mapper)
                        .into_iter()
                        .collect();
                let body_expr = extract_lambda_return_expr(mapper);
                if let Some(ref expr) = body_expr {
                    // Constant literal body not referencing lambda params -> clean!
                    if expr.kind() == SyntaxKind::LITERAL_EXPR {
                        return None;
                    }
                    if expr.kind() == SyntaxKind::METHOD_CALL_EXPR {
                        if let Some(inner_call) = MethodCallExpr::cast(expr.clone()) {
                            let inner_method = inner_call.name().map(|t| t.text().to_string());
                            let inner_recv = inner_call
                                .receiver()
                                .and_then(|r| Self::get_receiver_name(r.syntax()));
                            if let Some(ref m) = inner_method {
                                if let Some(ref r) = inner_recv {
                                    if is_numeric_parse_pair(r, m) {
                                        return None;
                                    }
                                }
                                let recv_syntax = inner_call.receiver().map(|r| r.syntax().clone());
                                if let Some(sanitizes) = self.lookup_sanitizer_with_hierarchy(
                                    inner_recv.as_deref(),
                                    recv_syntax.as_ref(),
                                    m,
                                ) {
                                    let sanitized = taint.sanitize(sanitizes);
                                    if sanitized.is_clean() {
                                        return None;
                                    }
                                    return Some(sanitized.propagate(
                                        location,
                                        format!(
                                            "Sanitized in lambda via {}.{}",
                                            inner_recv.as_deref().unwrap_or("?"),
                                            m
                                        ),
                                        code,
                                    ));
                                }
                                if let Some(summary) = self.summary_for_call(
                                    inner_recv.as_deref(),
                                    recv_syntax.as_ref(),
                                    m,
                                ) {
                                    if matches!(summary.taint_behavior, TaintBehavior::AlwaysClean)
                                    {
                                        return None;
                                    }
                                    if !summary.sanitized_for.is_empty() {
                                        let sanitized = taint.sanitize(summary.sanitized_for);
                                        if sanitized.is_clean() {
                                            return None;
                                        }
                                        return Some(sanitized.propagate(
                                            location,
                                            format!(
                                                "Sanitized in lambda via {}.{}",
                                                inner_recv.as_deref().unwrap_or("?"),
                                                m
                                            ),
                                            code,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    // If the returned expression does not reference any lambda parameter and is
                    // not itself tainted, the lambda drops the incoming element taint.
                    if !lambda_params.is_empty() {
                        let mentions_param = expr.descendants_with_tokens().any(|elem| {
                            elem.as_token().is_some_and(|t| {
                                t.kind() == SyntaxKind::IDENT && lambda_params.contains(t.text())
                            })
                        });
                        if !mentions_param {
                            return None;
                        }
                    }
                }
                Some(taint.propagate(location, "Fluent .map() via lambda".to_string(), code))
            }
            _ => {
                Some(taint.propagate(location, "Fluent .map() propagates taint".to_string(), code))
            }
        }
    }
}

enum FluentTaintResult {
    NotFluent,
    Clean,
    Tainted(TaintState),
}

fn parse_method_ref_parts(node: &SyntaxNode) -> Option<(String, String)> {
    let text = node.text().to_string();
    let (lhs, rhs) = text.rsplit_once("::")?;
    let recv = lhs.trim().rsplit('.').next()?.trim();
    let method = rhs.trim();
    if recv.is_empty() || method.is_empty() {
        return None;
    }
    Some((recv.to_string(), method.to_string()))
}

fn is_numeric_parse_pair(recv: &str, method: &str) -> bool {
    matches!(
        recv,
        "Integer" | "Long" | "Short" | "Byte" | "Float" | "Double" | "BigInteger" | "BigDecimal"
    ) && matches!(
        method,
        "parseInt"
            | "parseLong"
            | "parseShort"
            | "parseByte"
            | "parseFloat"
            | "parseDouble"
            | "valueOf"
            | "decode"
            | "parseUnsignedInt"
            | "parseUnsignedLong"
    )
}

fn extract_lambda_return_expr(lambda: &SyntaxNode) -> Option<SyntaxNode> {
    let mut after_arrow = false;
    for elem in lambda.children_with_tokens() {
        if let Some(tok) = elem.as_token() {
            if tok.kind() == SyntaxKind::ARROW {
                after_arrow = true;
            }
        } else if after_arrow {
            if let Some(n) = elem.as_node() {
                if is_expr_kind(n.kind()) {
                    return Some(n.clone());
                }
                if n.kind() == SyntaxKind::BLOCK_STMT {
                    let returns: Vec<SyntaxNode> = n
                        .descendants()
                        .filter(|d| d.kind() == SyntaxKind::RETURN_STMT)
                        .collect();
                    if returns.len() == 1 {
                        return returns[0].children().find(|c| is_expr_kind(c.kind()));
                    }
                }
            }
        }
    }
    None
}

/// Check if a SyntaxKind is an expression kind
const fn is_expr_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::BINARY_EXPR
            | SyntaxKind::UNARY_EXPR
            | SyntaxKind::TERNARY_EXPR
            | SyntaxKind::ASSIGNMENT_EXPR
            | SyntaxKind::METHOD_CALL_EXPR
            | SyntaxKind::FIELD_ACCESS_EXPR
            | SyntaxKind::ARRAY_ACCESS_EXPR
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::ARRAY_INIT_EXPR
            | SyntaxKind::CAST_EXPR
            | SyntaxKind::INSTANCEOF_EXPR
            | SyntaxKind::PATTERN_INSTANCEOF_EXPR
            | SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::METHOD_REF_EXPR
            | SyntaxKind::CONSTRUCTOR_REF_EXPR
            | SyntaxKind::PAREN_EXPR
            | SyntaxKind::THIS_EXPR
            | SyntaxKind::SUPER_EXPR
            | SyntaxKind::CLASS_LITERAL_EXPR
            | SyntaxKind::LITERAL_EXPR
            | SyntaxKind::NAME_EXPR
            | SyntaxKind::SWITCH_EXPR
    )
}

/// Check if a method name suggests it returns data derived from its arguments.
///
/// Methods with these prefixes are likely to return data that includes or is derived
/// from their input arguments:
/// - `get*`, `find*`, `load*`, `fetch*`, `read*` - data retrieval methods
/// - `parse*`, `process*`, `transform*`, `convert*` - data transformation methods
/// - `build*`, `create*`, `make*`, `generate*` - factory methods that may embed input
///
/// This is a conservative heuristic - it may produce false positives, but that's acceptable
/// for security scanning where missing a vulnerability is worse than a false alarm.
fn is_likely_data_returning_method(method_name: &str) -> bool {
    // Check for common data-returning method prefixes
    let prefixes = [
        "get",
        "find",
        "load",
        "fetch",
        "read",
        "parse",
        "process",
        "transform",
        "convert",
        "build",
        "create",
        "make",
        "generate",
        "extract",
        "resolve",
        "lookup",
        "retrieve",
        "compute",
        "calculate",
        "derive",
        "format",
    ];

    let method_lower = method_name.to_lowercase();
    prefixes
        .iter()
        .any(|prefix| method_lower.starts_with(prefix))
}

#[cfg(test)]
mod method_summary_lookup_tests {
    use super::*;
    use crate::finding::Location;
    use hyperion_parser::{Lexer, Parser, SyntaxNode as RawSyntaxNode};

    fn location() -> Location {
        Location {
            file: std::path::PathBuf::from("A.java"),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
        }
    }

    /// The first method call in `class A { void m() { Object x = <call>; } }`
    fn call_node(call: &str) -> SyntaxNode {
        let source = format!("class A {{ void m() {{ Object x = {call}; }} }}");
        let tokens = Lexer::new(&source).collect();
        let (green, _errors) = Parser::parse(tokens);
        RawSyntaxNode::new_root(green)
            .descendants()
            .find(|node| node.kind() == SyntaxKind::METHOD_CALL_EXPR)
            .expect("a method call")
    }

    #[test]
    fn instance_call_matches_its_summary_by_the_receivers_declared_type() {
        let mut frameworks = crate::frameworks::FrameworkRegistry::with_builtin();
        let sanitizer_registry = frameworks.sanitizer_registry().clone();
        let mut tracker = TaintTracker::new(
            frameworks.source_registry(),
            TypeAwareAnalyzer::new(),
            sanitizer_registry,
        );
        // "n" is declared as Integer, so its summary is the Integer one. Integer.parseInt is
        // AlwaysClean and returns clean data whatever it is given.
        tracker.set_var_type("n".to_string(), "Integer".to_string());
        tracker.mark_tainted(
            "term".to_string(),
            TaintState::tainted(
                "request.getParameter".to_string(),
                location(),
                String::new(),
                VulnTypes::all_vulns(),
            ),
        );

        let node = call_node("n.parseInt(term)");
        let taint = tracker.expr_taint(&node, &|_| location(), &|_| String::new());
        assert!(
            taint.is_none(),
            "the summary is keyed by the declared type, so the sanitizer applies"
        );
    }

    #[test]
    fn static_call_still_matches_its_summary_by_the_class_name() {
        let mut frameworks = crate::frameworks::FrameworkRegistry::with_builtin();
        let sanitizer_registry = frameworks.sanitizer_registry().clone();
        let mut tracker = TaintTracker::new(
            frameworks.source_registry(),
            TypeAwareAnalyzer::new(),
            sanitizer_registry,
        );
        tracker.mark_tainted(
            "term".to_string(),
            TaintState::tainted(
                "request.getParameter".to_string(),
                location(),
                String::new(),
                VulnTypes::all_vulns(),
            ),
        );

        // Integer.parseInt is AlwaysClean. A static call's receiver is the class itself.
        let node = call_node("Integer.parseInt(term)");
        let taint = tracker.expr_taint(&node, &|_| location(), &|_| String::new());
        assert!(taint.is_none());
    }
}
