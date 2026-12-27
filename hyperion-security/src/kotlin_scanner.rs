// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Native Kotlin SAST scanner built on `hyperion-kotlin`'s lossless CST.
//!
//! Performs taint analysis and security pattern checks specifically tailored to Kotlin:
//! - Kotlin string templates (`"$user"`, `"""${req.getParameter("id")}"""`) with recursive
//!   expression parsing for `${...}` interpolations
//! - Spring Boot Kotlin (`@RequestParam`, `@PathVariable`, `@RequestBody`, `@RequestHeader`,
//!   `@CookieValue`), JAX-RS, Micronaut, Servlet, and Ktor (`call.parameters[...]`,
//!   `call.request.queryParameters[...]`, `call.receive*()`, `call.respondText(...)`,
//!   `call.respondRedirect(...)`)
//! - Kotlin idioms: `val`/`var` bindings, Elvis (`?:`), safe calls (`?.`), `!!`, `as`,
//!   scope functions (`.let`, `.also`, `.run`, `.apply`), intra-file helper calls, and
//!   Kotlin numeric/escaping sanitizers (`.toInt()`, `.toLong()`, `UUID.fromString`, etc.)
//! - Reuses `SecurityScanner`'s `MethodSummaryRegistry` and `SinkRegistry`, so compiled
//!   bytecode JAR summaries and transitive sinks work seamlessly from Kotlin call sites
//! - Kotlin pattern checks for weak hashes, weak ciphers, insecure `Random`, hardcoded
//!   secrets, insecure TLS, and insecure cookies.

use crate::finding::{Finding, Location, Severity, VulnType};
use crate::method_summaries::TaintBehavior;
use crate::scanner::utilities::SecurityScanner;
use crate::sources::SourceKind;
use crate::taint::{TaintState, TrustLevel, VulnTypes};
use hyperion_kotlin::{SyntaxKind, SyntaxNode, SyntaxToken};
use rowan::NodeOrToken;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Scan a Kotlin source file and return finalized security findings.
#[must_use]
pub fn scan_kotlin_source(scanner: &SecurityScanner, source: &str, path: &Path) -> Vec<Finding> {
    let parse_tree = hyperion_kotlin::parse(source);
    let root = SyntaxNode::new_root(parse_tree.green_node);

    let mut analyzer = KotlinAnalyzer::new(scanner, source, path.to_path_buf());
    analyzer.analyze_file(&root);

    let mut findings = analyzer.findings;
    scanner.finalize_findings(&mut findings, path, source);
    findings
}

struct KotlinAnalyzer<'a> {
    scanner: &'a SecurityScanner,
    lines: crate::anchor::LineTable<'a>,
    file: PathBuf,
    findings: Vec<Finding>,
    /// Intra-file function parameter map: `fn_name -> Vec<param_name>`.
    local_functions: HashMap<String, Vec<String>>,
    /// Intra-file tainted call edges: `(fn_name, param_index) -> TaintState`.
    propagated_param_taint: HashMap<(String, usize), TaintState>,
    /// Whether the enclosing class is a `@RestController` (suppresses JSON-body XSS).
    in_rest_controller: bool,
    /// Class/file-level property taint (for `private var cached = ...` across methods).
    property_taint: HashMap<String, TaintState>,
    /// Class/file-level property declared types (including primary constructor parameters).
    property_types: HashMap<String, String>,
    /// Class/file-level Spring `@Qualifier("...")` bindings for DI disambiguation.
    property_qualifiers: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum KtConstVal {
    Int(i64),
    Bool(bool),
    Str(String),
}

#[derive(Clone, Default)]
struct LocalEnv {
    tainted: HashMap<String, TaintState>,
    var_types: HashMap<String, String>,
    var_qualifiers: HashMap<String, String>,
    prepared_statements: HashSet<String>,
    const_vars: HashMap<String, KtConstVal>,
    list_elements: HashMap<String, Vec<Option<TaintState>>>,
    map_entries: HashMap<String, HashMap<String, Option<TaintState>>>,
}

impl LocalEnv {
    /// Merge another branch's environment into `self` (flow-sensitive join).
    fn join(&mut self, other: Self) {
        for (k, v) in other.tainted {
            self.tainted.entry(k).or_insert(v);
        }
        for (k, v) in other.var_types {
            self.var_types.entry(k).or_insert(v);
        }
        for (k, v) in other.var_qualifiers {
            self.var_qualifiers.entry(k).or_insert(v);
        }
        self.prepared_statements.extend(other.prepared_statements);
        // Constants survive a join only when both branches agree on the exact value.
        self.const_vars
            .retain(|k, v| other.const_vars.get(k) == Some(v));

        for (k, other_elems) in other.list_elements {
            match self.list_elements.get_mut(&k) {
                Some(self_elems) => {
                    let max_len = self_elems.len().max(other_elems.len());
                    self_elems.resize(max_len, None);
                    for (i, other_slot) in other_elems.into_iter().enumerate() {
                        if self_elems[i].is_none() && other_slot.is_some() {
                            self_elems[i] = other_slot;
                        }
                    }
                }
                None => {
                    self.list_elements.insert(k, other_elems);
                }
            }
        }

        for (k, other_map) in other.map_entries {
            match self.map_entries.get_mut(&k) {
                Some(self_map) => {
                    for (mk, mv) in other_map {
                        match self_map.get(&mk) {
                            Some(Some(_)) => {}
                            _ => {
                                self_map.insert(mk, mv);
                            }
                        }
                    }
                }
                None => {
                    self.map_entries.insert(k, other_map);
                }
            }
        }
    }
}

impl<'a> KotlinAnalyzer<'a> {
    fn new(scanner: &'a SecurityScanner, source: &'a str, file: PathBuf) -> Self {
        Self {
            scanner,
            lines: crate::anchor::LineTable::new(source),
            file,
            findings: Vec::new(),
            local_functions: HashMap::new(),
            propagated_param_taint: HashMap::new(),
            in_rest_controller: false,
            property_taint: HashMap::new(),
            property_types: HashMap::new(),
            property_qualifiers: HashMap::new(),
        }
    }

    fn analyze_file(&mut self, root: &SyntaxNode) {
        // Collect all functions declared in this file for intra-file interprocedural taint.
        let mut functions = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::FUNCTION_DECL, &mut functions);

        for func in &functions {
            if let Some(name) = function_name(func) {
                let params: Vec<String> = function_parameters(func)
                    .into_iter()
                    .map(|p| p.name)
                    .collect();
                self.local_functions.insert(name, params);
            }
        }

        // Collect primary constructor parameters (Spring DI constructor injection in Kotlin classes).
        let mut classes = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::CLASS_DECL, &mut classes);
        for cls in &classes {
            for param in function_parameters(cls) {
                if let Some(ty) = param.type_name {
                    self.property_types.insert(param.name.clone(), ty);
                }
                if let Some(qual) = extract_kotlin_qualifier(&param.node) {
                    self.property_qualifiers.insert(param.name, qual);
                }
            }
        }

        // Collect class/top-level property types, qualifiers, and run pattern checks on declarations.
        let mut properties = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::PROPERTY_DECL, &mut properties);
        for prop in &properties {
            if let Some((name, type_opt)) = property_name_and_type(prop) {
                if let Some(ty) = type_opt {
                    self.property_types.insert(name.clone(), ty);
                }
                if let Some(qual) = extract_kotlin_qualifier(prop) {
                    self.property_qualifiers.insert(name, qual);
                }
            }
            self.check_property_patterns(prop);
        }

        // Pass 1: Scan functions to collect tainted calls to intra-file helpers & class properties.
        let mut pass1_edges: HashMap<(String, usize), TaintState> = HashMap::new();
        for func in &functions {
            let mut env = self.initial_env_for_function(func);
            self.collect_taint_in_node(func, &mut env, &mut pass1_edges);
        }
        self.propagated_param_taint = pass1_edges;

        // Pass 2: Full vulnerability analysis across every class/object/top-level function.
        self.visit_top_level_and_types(root);

        // Pattern checks (crypto, TLS, cookies, hardcoded secrets) across the entire file.
        self.run_pattern_checks(root);
    }

    fn visit_top_level_and_types(&mut self, node: &SyntaxNode) {
        for child in node.children() {
            match child.kind() {
                SyntaxKind::CLASS_DECL | SyntaxKind::OBJECT_DECL => {
                    let prev_rest = self.in_rest_controller;
                    self.in_rest_controller = has_kotlin_annotation(&child, "RestController");
                    if let Some(body) = child
                        .children()
                        .find(|c| c.kind() == SyntaxKind::CLASS_BODY)
                    {
                        self.visit_top_level_and_types(&body);
                    } else {
                        self.visit_top_level_and_types(&child);
                    }
                    self.in_rest_controller = prev_rest;
                }
                SyntaxKind::COMPANION_OBJECT | SyntaxKind::CLASS_BODY => {
                    self.visit_top_level_and_types(&child);
                }
                SyntaxKind::FUNCTION_DECL => {
                    self.analyze_function(&child);
                }
                SyntaxKind::INIT_BLOCK | SyntaxKind::CONSTRUCTOR_DECL => {
                    let mut env = self.base_env();
                    self.analyze_statements(&child, &mut env);
                }
                _ => {}
            }
        }
    }

    fn base_env(&self) -> LocalEnv {
        LocalEnv {
            tainted: self.property_taint.clone(),
            var_types: self.property_types.clone(),
            var_qualifiers: self.property_qualifiers.clone(),
            prepared_statements: HashSet::new(),
            const_vars: HashMap::new(),
            list_elements: HashMap::new(),
            map_entries: HashMap::new(),
        }
    }

    fn initial_env_for_function(&self, func: &SyntaxNode) -> LocalEnv {
        let mut env = self.base_env();
        let fn_name = function_name(func);

        for (idx, param) in function_parameters(func).into_iter().enumerate() {
            if let Some(ty) = param.type_name.clone() {
                env.var_types.insert(param.name.clone(), ty);
            }
            if let Some(qual) = extract_kotlin_qualifier(&param.node) {
                env.var_qualifiers.insert(param.name.clone(), qual);
            }

            if is_tainted_kotlin_param(&param) {
                let loc = self.node_location(&param.node);
                let code = param.node.text().to_string();
                let taint = TaintState::tainted_with_kind(
                    format!("parameter {}", param.name),
                    loc,
                    code,
                    VulnTypes::all_vulns(),
                    TrustLevel::Untrusted,
                    SourceKind::HttpRequest,
                );
                env.tainted.insert(param.name.clone(), taint);
            } else if let Some(ref name) = fn_name {
                if let Some(propagated) = self.propagated_param_taint.get(&(name.clone(), idx)) {
                    env.tainted.insert(param.name.clone(), propagated.clone());
                }
            }
        }

        env
    }

    fn collect_taint_in_node(
        &mut self,
        node: &SyntaxNode,
        env: &mut LocalEnv,
        edges: &mut HashMap<(String, usize), TaintState>,
    ) {
        for child in node.children() {
            match child.kind() {
                SyntaxKind::PROPERTY_DECL => {
                    self.process_property_decl(&child, env, Some(edges), false);
                }
                SyntaxKind::BINARY_EXPR => {
                    if self.is_assignment_expr(&child) {
                        self.process_assignment(&child, env, Some(edges), false);
                    } else {
                        self.collect_taint_in_node(&child, env, edges);
                    }
                }
                SyntaxKind::CALL_EXPR => {
                    self.record_intrafile_call_edges(&child, env, edges);
                    self.apply_receiver_mutations(&child, env);
                    // Also descend into trailing lambdas (e.g. Ktor `get("/x") { ... }`)
                    for sub in child.children() {
                        if sub.kind() == SyntaxKind::LAMBDA_EXPR {
                            let mut lambda_env = env.clone();
                            self.seed_scope_lambda_env(&child, &sub, &mut lambda_env);
                            self.collect_taint_in_node(&sub, &mut lambda_env, edges);
                        }
                    }
                }
                SyntaxKind::BLOCK
                | SyntaxKind::EXPR_STMT
                | SyntaxKind::IF_EXPR
                | SyntaxKind::WHEN_EXPR
                | SyntaxKind::WHEN_ENTRY
                | SyntaxKind::FOR_EXPR
                | SyntaxKind::WHILE_EXPR
                | SyntaxKind::DO_WHILE_EXPR
                | SyntaxKind::TRY_EXPR
                | SyntaxKind::CATCH_CLAUSE
                | SyntaxKind::FINALLY_CLAUSE
                | SyntaxKind::RETURN_EXPR
                | SyntaxKind::LAMBDA_EXPR => {
                    self.collect_taint_in_node(&child, env, edges);
                }
                _ => {}
            }
        }
    }

    fn analyze_function(&mut self, func: &SyntaxNode) {
        let mut env = self.initial_env_for_function(func);

        // Expression-body function: `fun foo(id: String) = stmt.executeQuery("...$id")`
        let has_block_body = func.children().any(|c| c.kind() == SyntaxKind::BLOCK);
        if has_block_body {
            for child in func.children() {
                if child.kind() == SyntaxKind::BLOCK {
                    self.analyze_statements(&child, &mut env);
                }
            }
        } else {
            // Find expression after `=`
            let mut saw_eq = false;
            for element in func.children_with_tokens() {
                match element {
                    NodeOrToken::Token(t) if t.kind() == SyntaxKind::EQ => saw_eq = true,
                    NodeOrToken::Node(n) if saw_eq => {
                        self.check_expr_sinks(&n, &mut env);
                    }
                    _ => {}
                }
            }
        }
    }

    fn analyze_statements(&mut self, node: &SyntaxNode, env: &mut LocalEnv) {
        for child in node.children() {
            match child.kind() {
                SyntaxKind::PROPERTY_DECL => {
                    self.process_property_decl(&child, env, None, true);
                }
                SyntaxKind::BINARY_EXPR if self.is_assignment_expr(&child) => {
                    self.process_assignment(&child, env, None, true);
                }
                SyntaxKind::EXPR_STMT | SyntaxKind::RETURN_EXPR | SyntaxKind::THROW_EXPR => {
                    for sub in child.children() {
                        match sub.kind() {
                            SyntaxKind::IF_EXPR => self.analyze_if_expr(&sub, env),
                            SyntaxKind::WHEN_EXPR => self.analyze_when_expr(&sub, env),
                            SyntaxKind::BINARY_EXPR if self.is_assignment_expr(&sub) => {
                                self.process_assignment(&sub, env, None, true);
                            }
                            _ => self.check_expr_sinks(&sub, env),
                        }
                    }
                }
                SyntaxKind::CALL_EXPR => {
                    self.check_expr_sinks(&child, env);
                }
                SyntaxKind::IF_EXPR => {
                    self.analyze_if_expr(&child, env);
                }
                SyntaxKind::WHEN_EXPR => {
                    self.analyze_when_expr(&child, env);
                }
                SyntaxKind::BLOCK
                | SyntaxKind::WHEN_ENTRY
                | SyntaxKind::FOR_EXPR
                | SyntaxKind::WHILE_EXPR
                | SyntaxKind::DO_WHILE_EXPR
                | SyntaxKind::TRY_EXPR
                | SyntaxKind::CATCH_CLAUSE
                | SyntaxKind::FINALLY_CLAUSE => {
                    self.analyze_statements(&child, env);
                }
                _ => {
                    self.check_expr_sinks(&child, env);
                }
            }
        }
    }

    fn analyze_branch_body(&mut self, branch: &SyntaxNode, env: &mut LocalEnv) {
        match branch.kind() {
            SyntaxKind::BLOCK => self.analyze_statements(branch, env),
            SyntaxKind::IF_EXPR => self.analyze_if_expr(branch, env),
            SyntaxKind::WHEN_EXPR => self.analyze_when_expr(branch, env),
            SyntaxKind::PROPERTY_DECL => self.process_property_decl(branch, env, None, true),
            SyntaxKind::BINARY_EXPR if self.is_assignment_expr(branch) => {
                self.process_assignment(branch, env, None, true);
            }
            SyntaxKind::EXPR_STMT | SyntaxKind::RETURN_EXPR | SyntaxKind::THROW_EXPR => {
                self.analyze_statements(branch, env);
            }
            _ => self.check_expr_sinks(branch, env),
        }
    }

    fn analyze_if_expr(&mut self, if_node: &SyntaxNode, env: &mut LocalEnv) {
        let (cond_opt, then_opt, else_opt) = split_if_expr(if_node);

        if let Some(CallArg::Node(ref cond_node)) = cond_opt {
            self.check_expr_sinks(cond_node, env);
        }

        let const_cond = cond_opt
            .as_ref()
            .and_then(|c| self.eval_arg_const(c, env))
            .and_then(|v| match v {
                KtConstVal::Bool(b) => Some(b),
                _ => None,
            });

        match const_cond {
            Some(true) => {
                if let Some(CallArg::Node(then_node)) = then_opt {
                    self.analyze_branch_body(&then_node, env);
                }
            }
            Some(false) => {
                if let Some(CallArg::Node(else_node)) = else_opt {
                    self.analyze_branch_body(&else_node, env);
                }
            }
            None => {
                let mut then_env = env.clone();
                if let Some(CallArg::Node(then_node)) = then_opt {
                    self.analyze_branch_body(&then_node, &mut then_env);
                }
                let mut else_env = env.clone();
                if let Some(CallArg::Node(else_node)) = else_opt {
                    self.analyze_branch_body(&else_node, &mut else_env);
                }
                then_env.join(else_env);
                *env = then_env;
            }
        }
    }

    fn analyze_when_expr(&mut self, when_node: &SyntaxNode, env: &mut LocalEnv) {
        let (subject_opt, entries) = split_when_expr(when_node);
        if let Some(CallArg::Node(ref subj_node)) = subject_opt {
            self.check_expr_sinks(subj_node, env);
        }

        let subject_const = subject_opt
            .as_ref()
            .and_then(|s| self.eval_arg_const(s, env));

        if let Some(ref subj_val) = subject_const {
            // Constant subject: execute ONLY the first matching entry (or `else`).
            for entry in &entries {
                if entry.is_else
                    || entry
                        .conditions
                        .iter()
                        .any(|c| self.eval_arg_const(c, env).as_ref() == Some(subj_val))
                {
                    if let Some(CallArg::Node(ref body)) = entry.body {
                        self.analyze_branch_body(body, env);
                    }
                    return;
                }
            }
            return;
        }

        if subject_opt.is_none() {
            // Subjectless `when { cond -> body; ... }`: prune provably-false arms and
            // stop at the first provably-true / `else` arm.
            let mut reachable_envs: Vec<LocalEnv> = Vec::new();
            let mut definite_hit = false;
            for entry in &entries {
                if entry.is_else {
                    if reachable_envs.is_empty() {
                        if let Some(CallArg::Node(ref body)) = entry.body {
                            self.analyze_branch_body(body, env);
                        }
                        return;
                    }
                    let mut branch_env = env.clone();
                    if let Some(CallArg::Node(ref body)) = entry.body {
                        self.analyze_branch_body(body, &mut branch_env);
                    }
                    reachable_envs.push(branch_env);
                    definite_hit = true;
                    break;
                }

                let mut any_true = false;
                let mut all_false = !entry.conditions.is_empty();
                for cond in &entry.conditions {
                    match self.eval_arg_const(cond, env) {
                        Some(KtConstVal::Bool(true)) => {
                            any_true = true;
                            all_false = false;
                        }
                        Some(KtConstVal::Bool(false)) => {}
                        _ => {
                            all_false = false;
                        }
                    }
                }
                if all_false {
                    continue;
                }
                if any_true && reachable_envs.is_empty() {
                    if let Some(CallArg::Node(ref body)) = entry.body {
                        self.analyze_branch_body(body, env);
                    }
                    return;
                }
                let mut branch_env = env.clone();
                if let Some(CallArg::Node(ref body)) = entry.body {
                    self.analyze_branch_body(body, &mut branch_env);
                }
                reachable_envs.push(branch_env);
                if any_true {
                    definite_hit = true;
                    break;
                }
            }
            if !reachable_envs.is_empty() {
                let mut iter = reachable_envs.into_iter();
                let mut merged = iter.next().unwrap_or_else(|| env.clone());
                for other in iter {
                    merged.join(other);
                }
                if !definite_hit {
                    merged.join(env.clone());
                }
                *env = merged;
            }
            return;
        }

        // Dynamic subject: join all entries (plus fallthrough if no `else` branch).
        let has_else = entries.iter().any(|e| e.is_else);
        let mut branch_envs = Vec::new();
        for entry in &entries {
            let mut branch_env = env.clone();
            if let Some(CallArg::Node(ref body)) = entry.body {
                self.analyze_branch_body(body, &mut branch_env);
            }
            branch_envs.push(branch_env);
        }
        if !branch_envs.is_empty() {
            let mut iter = branch_envs.into_iter();
            let mut merged = iter.next().unwrap_or_else(|| env.clone());
            for other in iter {
                merged.join(other);
            }
            if !has_else {
                merged.join(env.clone());
            }
            *env = merged;
        }
    }

    fn process_property_decl(
        &mut self,
        prop: &SyntaxNode,
        env: &mut LocalEnv,
        edges: Option<&mut HashMap<(String, usize), TaintState>>,
        report_sinks: bool,
    ) {
        let Some((var_name, declared_type)) = property_name_and_type(prop) else {
            return;
        };
        if let Some(ty) = declared_type {
            env.var_types.insert(var_name.clone(), ty);
        }
        if let Some(qual) = extract_kotlin_qualifier(prop) {
            env.var_qualifiers.insert(var_name.clone(), qual);
        }

        let Some(init_arg) = property_initializer_arg(prop) else {
            return;
        };

        if let CallArg::Node(ref init_expr) = init_arg {
            // Infer type from constructor/call initializer when not explicitly annotated.
            if !env.var_types.contains_key(&var_name) {
                if let Some(inferred) = self.infer_expr_type_with_semantic(init_expr, env) {
                    if inferred == "PreparedStatement" {
                        env.prepared_statements.insert(var_name.clone());
                    }
                    env.var_types.insert(var_name.clone(), inferred);
                }
            }

            if let Some(edges) = edges {
                if init_expr.kind() == SyntaxKind::CALL_EXPR {
                    self.record_intrafile_call_edges(init_expr, env, edges);
                }
            }
            if report_sinks {
                self.check_expr_sinks(init_expr, env);
            }

            // Initialize element- or key-precise Kotlin collections (`listOf`, `mutableListOf`,
            // `arrayListOf`, `arrayOf`, `mapOf`, `mutableMapOf`, `hashMapOf`).
            if self.init_collection_from_call(&var_name, init_expr, env) {
                env.const_vars.remove(&var_name);
                return;
            }
        }

        env.list_elements.remove(&var_name);
        env.map_entries.remove(&var_name);

        if let Some(taint) = self.eval_arg_taint(&init_arg, env) {
            let loc = self.node_location(prop);
            let propagated = taint.propagate(
                loc,
                format!("Assigned to `{var_name}`"),
                prop.text().to_string(),
            );
            env.tainted.insert(var_name.clone(), propagated.clone());
            env.const_vars.remove(&var_name);
            if self.property_types.contains_key(&var_name) {
                self.property_taint.insert(var_name, propagated);
            }
        } else {
            env.tainted.remove(&var_name);
            if let Some(const_val) = self.eval_arg_const(&init_arg, env) {
                env.const_vars.insert(var_name, const_val);
            } else {
                env.const_vars.remove(&var_name);
            }
        }
    }

    fn init_collection_from_call(
        &self,
        var_name: &str,
        expr: &SyntaxNode,
        env: &mut LocalEnv,
    ) -> bool {
        if expr.kind() != SyntaxKind::CALL_EXPR {
            return false;
        }
        let parsed = parse_kotlin_call(expr);
        if parsed.receiver.is_some() {
            return false;
        }
        match parsed.method_name.as_str() {
            "listOf" | "mutableListOf" | "arrayListOf" | "arrayOf" | "emptyList" => {
                let mut elems = Vec::with_capacity(parsed.args.len());
                let mut any_taint: Option<TaintState> = None;
                for arg in &parsed.args {
                    let t = self.eval_arg_taint(arg, env);
                    if any_taint.is_none() {
                        any_taint.clone_from(&t);
                    }
                    elems.push(t);
                }
                env.list_elements.insert(var_name.to_string(), elems);
                env.map_entries.remove(var_name);
                if let Some(t) = any_taint {
                    env.tainted.insert(var_name.to_string(), t);
                } else {
                    env.tainted.remove(var_name);
                }
                true
            }
            "mapOf" | "mutableMapOf" | "hashMapOf" | "linkedMapOf" | "emptyMap" => {
                let mut entries = HashMap::new();
                let mut any_taint: Option<TaintState> = None;
                for arg in &parsed.args {
                    if let Some((key, val_taint)) = self.extract_map_pair_arg(arg, env) {
                        if any_taint.is_none() {
                            any_taint.clone_from(&val_taint);
                        }
                        entries.insert(key, val_taint);
                    } else if let Some(t) = self.eval_arg_taint(arg, env) {
                        if any_taint.is_none() {
                            any_taint = Some(t);
                        }
                    }
                }
                env.map_entries.insert(var_name.to_string(), entries);
                env.list_elements.remove(var_name);
                if let Some(t) = any_taint {
                    env.tainted.insert(var_name.to_string(), t);
                } else {
                    env.tainted.remove(var_name);
                }
                true
            }
            _ => false,
        }
    }

    fn extract_map_pair_arg(
        &self,
        arg: &CallArg,
        env: &LocalEnv,
    ) -> Option<(String, Option<TaintState>)> {
        let CallArg::Node(node) = arg else {
            return None;
        };
        // `Pair("key", value)`
        if node.kind() == SyntaxKind::CALL_EXPR {
            let parsed = parse_kotlin_call(node);
            if parsed.receiver.is_none() && parsed.method_name == "Pair" && parsed.args.len() == 2 {
                if let Some(KtConstVal::Str(key)) = self.eval_arg_const(&parsed.args[0], env) {
                    let val_taint = self.eval_arg_taint(&parsed.args[1], env);
                    return Some((key, val_taint));
                }
            }
        }
        // Infix `"key" to value` (parsed as BINARY_EXPR or similar with IDENT("to"))
        if let Some((lhs_arg, rhs_arg)) = split_infix_to(node) {
            if let Some(KtConstVal::Str(key)) = self.eval_arg_const(&lhs_arg, env) {
                let val_taint = self.eval_arg_taint(&rhs_arg, env);
                return Some((key, val_taint));
            }
        }
        None
    }

    fn is_assignment_expr(&self, node: &SyntaxNode) -> bool {
        node.children_with_tokens().any(|el| {
            matches!(
                el,
                NodeOrToken::Token(t)
                    if matches!(t.kind(), SyntaxKind::EQ | SyntaxKind::PLUSEQ)
            )
        })
    }

    fn process_assignment(
        &mut self,
        node: &SyntaxNode,
        env: &mut LocalEnv,
        edges: Option<&mut HashMap<(String, usize), TaintState>>,
        report_sinks: bool,
    ) {
        let (lhs_node, lhs_text, is_plus_eq, rhs_arg) = split_assignment_full(node);
        let Some(rhs) = rhs_arg else {
            return;
        };
        if let CallArg::Node(ref rhs_node) = rhs {
            if let Some(edges) = edges {
                if rhs_node.kind() == SyntaxKind::CALL_EXPR {
                    self.record_intrafile_call_edges(rhs_node, env, edges);
                }
            }
            if report_sinks {
                self.check_expr_sinks(rhs_node, env);
            }
        }

        // Indexed collection assignment: `list[0] = value` or `map["key"] = value`.
        if let Some(ref lhs) = lhs_node {
            if lhs.kind() == SyntaxKind::ARRAY_ACCESS_EXPR {
                if let Some((base_var, idx_arg)) = split_array_access(lhs) {
                    let rhs_taint = self.eval_arg_taint(&rhs, env);
                    if let Some(const_idx) = self.eval_arg_const(&idx_arg, env) {
                        match const_idx {
                            KtConstVal::Int(i) if i >= 0 => {
                                let idx = usize::try_from(i).unwrap_or(0);
                                let elems = env.list_elements.entry(base_var.clone()).or_default();
                                if elems.len() <= idx {
                                    elems.resize(idx + 1, None);
                                }
                                elems[idx].clone_from(&rhs_taint);
                                Self::recompute_list_whole_taint(&base_var, env);
                                return;
                            }
                            KtConstVal::Str(key) => {
                                let map = env.map_entries.entry(base_var.clone()).or_default();
                                map.insert(key, rhs_taint);
                                Self::recompute_map_whole_taint(&base_var, env);
                                return;
                            }
                            _ => {}
                        }
                    }
                    if let Some(t) = rhs_taint {
                        env.tainted.insert(base_var, t);
                    }
                    return;
                }
            }
        }

        let target_var = lhs_text
            .trim()
            .strip_prefix("this.")
            .unwrap_or(lhs_text.trim())
            .to_string();
        if target_var.is_empty() {
            return;
        }

        if let CallArg::Node(ref rhs_node) = rhs {
            if !is_plus_eq && self.init_collection_from_call(&target_var, rhs_node, env) {
                env.const_vars.remove(&target_var);
                return;
            }
        }

        if let Some(taint) = self.eval_arg_taint(&rhs, env) {
            let loc = self.node_location(node);
            let propagated = taint.propagate(
                loc,
                format!("Assigned to `{target_var}`"),
                node.text().to_string(),
            );
            env.tainted.insert(target_var.clone(), propagated.clone());
            env.const_vars.remove(&target_var);
            if self.property_types.contains_key(&target_var) || lhs_text.trim().starts_with("this.")
            {
                self.property_taint.insert(target_var, propagated);
            }
        } else if !is_plus_eq {
            env.tainted.remove(&target_var);
            env.list_elements.remove(&target_var);
            env.map_entries.remove(&target_var);
            if let Some(const_val) = self.eval_arg_const(&rhs, env) {
                env.const_vars.insert(target_var, const_val);
            } else {
                env.const_vars.remove(&target_var);
            }
        } else {
            env.const_vars.remove(&target_var);
        }
    }

    fn recompute_list_whole_taint(var_name: &str, env: &mut LocalEnv) {
        if let Some(elems) = env.list_elements.get(var_name) {
            if let Some(first_taint) = elems.iter().flatten().next().cloned() {
                env.tainted.insert(var_name.to_string(), first_taint);
            } else {
                env.tainted.remove(var_name);
            }
        }
    }

    fn recompute_map_whole_taint(var_name: &str, env: &mut LocalEnv) {
        if let Some(entries) = env.map_entries.get(var_name) {
            if let Some(first_taint) = entries.values().flatten().next().cloned() {
                env.tainted.insert(var_name.to_string(), first_taint);
            } else {
                env.tainted.remove(var_name);
            }
        }
    }

    fn record_intrafile_call_edges(
        &self,
        call: &SyntaxNode,
        env: &LocalEnv,
        edges: &mut HashMap<(String, usize), TaintState>,
    ) {
        let parsed = parse_kotlin_call(call);
        if parsed.receiver.is_some() && !matches!(parsed.receiver_text.as_deref(), Some("this")) {
            return;
        }
        if !self.local_functions.contains_key(&parsed.method_name) {
            return;
        }
        for (idx, arg) in parsed.args.iter().enumerate() {
            if let Some(taint) = self.eval_arg_taint(arg, env) {
                edges
                    .entry((parsed.method_name.clone(), idx))
                    .or_insert(taint);
            }
        }
    }

    fn apply_receiver_mutations(&self, call: &SyntaxNode, env: &mut LocalEnv) {
        let parsed = parse_kotlin_call(call);
        let Some(recv_name) = parsed.receiver_text.as_deref() else {
            return;
        };

        // Element-/key-precise Kotlin collection mutations.
        match parsed.method_name.as_str() {
            "add" => {
                if parsed.args.len() == 1 {
                    let taint = self.eval_arg_taint(&parsed.args[0], env);
                    env.list_elements
                        .entry(recv_name.to_string())
                        .or_default()
                        .push(taint);
                    Self::recompute_list_whole_taint(recv_name, env);
                    return;
                }
                if parsed.args.len() == 2 {
                    let taint = self.eval_arg_taint(&parsed.args[1], env);
                    if let Some(KtConstVal::Int(i)) = self.eval_arg_const(&parsed.args[0], env) {
                        if i >= 0 {
                            let idx = usize::try_from(i).unwrap_or(0);
                            let elems = env.list_elements.entry(recv_name.to_string()).or_default();
                            if idx <= elems.len() {
                                elems.insert(idx, taint);
                            } else {
                                elems.resize(idx, None);
                                elems.push(taint);
                            }
                            Self::recompute_list_whole_taint(recv_name, env);
                            return;
                        }
                    }
                    if let Some(t) = taint {
                        env.tainted.insert(recv_name.to_string(), t);
                    }
                    return;
                }
            }
            "set" if parsed.args.len() == 2 => {
                let taint = self.eval_arg_taint(&parsed.args[1], env);
                if let Some(const_idx) = self.eval_arg_const(&parsed.args[0], env) {
                    match const_idx {
                        KtConstVal::Int(i) if i >= 0 => {
                            let idx = usize::try_from(i).unwrap_or(0);
                            let elems = env.list_elements.entry(recv_name.to_string()).or_default();
                            if elems.len() <= idx {
                                elems.resize(idx + 1, None);
                            }
                            elems[idx] = taint;
                            Self::recompute_list_whole_taint(recv_name, env);
                            return;
                        }
                        KtConstVal::Str(key) => {
                            env.map_entries
                                .entry(recv_name.to_string())
                                .or_default()
                                .insert(key, taint);
                            Self::recompute_map_whole_taint(recv_name, env);
                            return;
                        }
                        _ => {}
                    }
                }
                if let Some(t) = taint {
                    env.tainted.insert(recv_name.to_string(), t);
                }
                return;
            }
            "put" if parsed.args.len() == 2 => {
                let taint = self.eval_arg_taint(&parsed.args[1], env);
                if let Some(KtConstVal::Str(key)) = self.eval_arg_const(&parsed.args[0], env) {
                    env.map_entries
                        .entry(recv_name.to_string())
                        .or_default()
                        .insert(key, taint);
                    Self::recompute_map_whole_taint(recv_name, env);
                    return;
                }
                if let Some(t) = taint {
                    env.tainted.insert(recv_name.to_string(), t);
                }
                return;
            }
            "removeAt" if parsed.args.len() == 1 => {
                if let Some(KtConstVal::Int(i)) = self.eval_arg_const(&parsed.args[0], env) {
                    if i >= 0 {
                        let idx = usize::try_from(i).unwrap_or(0);
                        if let Some(elems) = env.list_elements.get_mut(recv_name) {
                            if idx < elems.len() {
                                elems.remove(idx);
                            }
                        }
                        Self::recompute_list_whole_taint(recv_name, env);
                        return;
                    }
                }
            }
            "remove" if parsed.args.len() == 1 => {
                if let Some(const_key) = self.eval_arg_const(&parsed.args[0], env) {
                    match const_key {
                        KtConstVal::Str(key) => {
                            if let Some(map) = env.map_entries.get_mut(recv_name) {
                                map.remove(&key);
                            }
                            Self::recompute_map_whole_taint(recv_name, env);
                            return;
                        }
                        KtConstVal::Int(i) if i >= 0 => {
                            let idx = usize::try_from(i).unwrap_or(0);
                            if let Some(elems) = env.list_elements.get_mut(recv_name) {
                                if idx < elems.len() {
                                    elems.remove(idx);
                                }
                            }
                            Self::recompute_list_whole_taint(recv_name, env);
                            return;
                        }
                        _ => {}
                    }
                }
            }
            "clear" => {
                if let Some(elems) = env.list_elements.get_mut(recv_name) {
                    elems.clear();
                }
                if let Some(map) = env.map_entries.get_mut(recv_name) {
                    map.clear();
                }
                env.tainted.remove(recv_name);
                return;
            }
            _ => {}
        }

        let recv_type = env
            .var_types
            .get(recv_name)
            .map(String::as_str)
            .or(Some(recv_name));

        // Check built-in/bytecode TaintsReceiver summaries and Kotlin collection/builder mutators.
        if let Some(summary) = self
            .scanner
            .method_summaries
            .get_summary(recv_type, &parsed.method_name)
        {
            match &summary.taint_behavior {
                TaintBehavior::TaintsReceiver { arg_index } => {
                    if let Some(arg) = parsed.args.get(*arg_index) {
                        if let Some(taint) = self.eval_arg_taint(arg, env) {
                            env.tainted.insert(recv_name.to_string(), taint);
                        }
                    }
                    return;
                }
                TaintBehavior::TaintsReceiverFromValue { value_arg_index } => {
                    if let Some(arg) = parsed.args.get(*value_arg_index) {
                        if let Some(taint) = self.eval_arg_taint(arg, env) {
                            env.tainted.insert(recv_name.to_string(), taint);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }

        if matches!(parsed.method_name.as_str(), "append" | "addAll" | "command") {
            for arg in &parsed.args {
                if let Some(taint) = self.eval_arg_taint(arg, env) {
                    env.tainted.insert(recv_name.to_string(), taint);
                    break;
                }
            }
        }
    }

    fn seed_scope_lambda_env(
        &self,
        call: &SyntaxNode,
        lambda: &SyntaxNode,
        lambda_env: &mut LocalEnv,
    ) {
        let parsed = parse_kotlin_call(call);
        if !matches!(
            parsed.method_name.as_str(),
            "let" | "also" | "run" | "apply" | "takeIf" | "takeUnless"
        ) {
            return;
        }
        let Some(recv_taint) = parsed
            .receiver
            .as_ref()
            .and_then(|r| self.eval_arg_taint(r, lambda_env))
        else {
            return;
        };

        let explicit_params = lambda_param_names(lambda);
        if let Some(first) = explicit_params.first() {
            lambda_env.tainted.insert(first.clone(), recv_taint);
        } else {
            lambda_env.tainted.insert("it".to_string(), recv_taint);
        }
    }

    fn check_expr_sinks(&mut self, node: &SyntaxNode, env: &mut LocalEnv) {
        if node.kind() == SyntaxKind::CALL_EXPR {
            self.apply_receiver_mutations(node, env);
            self.check_call_sink(node, env);

            // Check nested subexpressions in receiver and arguments.
            let parsed = parse_kotlin_call(node);
            if let Some(CallArg::Node(recv_node)) = parsed.receiver {
                self.check_expr_sinks(&recv_node, env);
            }
            for arg in parsed.args {
                if let CallArg::Node(arg_node) = arg {
                    self.check_expr_sinks(&arg_node, env);
                }
            }

            // Descend into trailing lambdas (scope functions, Ktor route blocks, etc.).
            for sub in node.children() {
                if sub.kind() == SyntaxKind::LAMBDA_EXPR {
                    let mut lambda_env = env.clone();
                    self.seed_scope_lambda_env(node, &sub, &mut lambda_env);
                    self.analyze_statements(&sub, &mut lambda_env);
                }
            }
            return;
        }

        for child in node.children() {
            self.check_expr_sinks(&child, env);
        }
    }

    fn check_call_sink(&mut self, call: &SyntaxNode, env: &LocalEnv) {
        let parsed = parse_kotlin_call(call);
        let method = parsed.method_name.as_str();
        let recv_text = parsed.receiver_text.as_deref();
        let recv_type = recv_text
            .and_then(|r| env.var_types.get(r).map(String::as_str))
            .or_else(|| recv_text.filter(|r| r.chars().next().is_some_and(char::is_uppercase)));

        // 1. Check Kotlin constructor-style & Ktor/Exposed sinks without a dot receiver or with special rules.
        if let Some((vuln_type, param_indices, check_receiver)) = classify_kotlin_specific_sink(
            recv_text,
            recv_type,
            method,
            &parsed.args,
            self.in_rest_controller,
        ) {
            if let Some(taint) = self.find_sink_taint(&parsed, env, &param_indices, check_receiver)
            {
                if taint.is_dangerous_for(vuln_type) {
                    self.emit_taint_finding(call, vuln_type, taint, recv_text, method);
                }
            }
            return;
        }

        // 2. Check `SecurityScanner::sink_registry` across receiver type AND transitive supertypes
        //    (includes all Java/Spring/Servlet/Hibernate/JDBC sinks AND bytecode JAR transitive sinks).
        let sem = self.scanner.semantic_index();
        let sink_pattern = recv_type
            .and_then(|ty| {
                sem.supertypes_of(ty).into_iter().find_map(|sup| {
                    self.scanner
                        .sink_registry
                        .get_sink_pattern(Some(&sup), method)
                })
            })
            .or_else(|| {
                recv_text.and_then(|r| self.scanner.sink_registry.get_sink_pattern(Some(r), method))
            });

        if let Some(pattern) = sink_pattern {
            // Respect REST controller XSS suppression.
            if pattern.vuln_type == VulnType::Xss && self.in_rest_controller {
                return;
            }
            // Respect PreparedStatement safety on executeQuery()/executeUpdate() with 0 args when clean.
            if pattern.vuln_type == VulnType::SqlInjection
                && recv_text.is_some_and(|r| env.prepared_statements.contains(r))
                && parsed.args.is_empty()
                && recv_text.is_none_or(|r| !env.tainted.contains_key(r))
            {
                return;
            }

            if let Some(taint) = self.find_sink_taint(
                &parsed,
                env,
                &pattern.tainted_param_indices,
                pattern.tainted_receiver,
            ) {
                if taint.is_dangerous_for(pattern.vuln_type) {
                    self.emit_taint_finding(call, pattern.vuln_type, taint, recv_text, method);
                }
            }
            return;
        }

        // 3. Check cross-file, polymorphic Spring DI, and cross-language (Kotlin -> Java / Kotlin)
        //    parameter-to-sink summaries from `WorkspaceSemanticIndex`.
        if let Some(cls) = recv_type {
            let qualifier = recv_text.and_then(|r| env.var_qualifiers.get(r).map(String::as_str));
            let param_sinks = sem.param_sinks_for(cls, method, qualifier);
            let mut emitted: HashSet<(VulnType, String, String)> = HashSet::new();
            for ps in param_sinks {
                if !self.scanner.config.interprocedural && ps.sink_location.file != self.file {
                    continue;
                }
                let Some(arg) = parsed.args.get(ps.param_index) else {
                    continue;
                };
                let Some(taint) = self.eval_arg_taint(arg, env) else {
                    continue;
                };
                if !taint.is_dangerous_for(ps.vuln_type) {
                    continue;
                }
                if !emitted.insert((
                    ps.vuln_type,
                    ps.callee_class.clone(),
                    ps.callee_method.clone(),
                )) {
                    continue;
                }

                let call_loc = self.node_location(call);
                let call_snippet = call.text().to_string();
                let sink_file = ps
                    .sink_location
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?");
                let recv_label = recv_text.unwrap_or(cls);
                let message = format!(
                    "Potential {} in Kotlin via call to `{recv_label}.{method}()` -> `{}.{}()` (argument {} reaches sink at {}:{})",
                    ps.vuln_type.description(),
                    ps.callee_class,
                    ps.callee_method,
                    ps.param_index,
                    sink_file,
                    ps.sink_location.line
                );

                let mut finding = Finding::new(
                    ps.vuln_type,
                    message,
                    ps.sink_location.clone(),
                    ps.sink_snippet.clone(),
                )
                .with_rule_id(format!("kotlin-semantic-taint:{}", ps.vuln_type.as_str()));
                if let Some(path) = taint.path() {
                    finding.dataflow = path
                        .iter()
                        .map(crate::taint::state::FlowStep::to_finding_step)
                        .collect();
                }
                finding.dataflow.push(crate::finding::FlowStep {
                    location: call_loc,
                    description: format!(
                        "Passed tainted argument {} into `{}.{}()`",
                        ps.param_index, ps.callee_class, ps.callee_method
                    ),
                    code_snippet: call_snippet,
                });
                finding.dataflow.push(crate::finding::FlowStep {
                    location: ps.sink_location.clone(),
                    description: format!(
                        "Reaches {} sink in `{}.{}()`",
                        ps.vuln_type.description(),
                        ps.callee_class,
                        ps.callee_method
                    ),
                    code_snippet: ps.sink_snippet,
                });
                finding.sink_location = Some(ps.sink_location);
                finding.confidence = 0.9;
                finding.set_source_kind(taint.source_kind().map(|k| format!("{k:?}")));
                finding.set_sink_kind(Some(format!("{}.{}", ps.callee_class, ps.callee_method)));
                self.findings.push(finding);
            }
        }
    }

    fn find_sink_taint(
        &self,
        parsed: &ParsedKotlinCall,
        env: &LocalEnv,
        param_indices: &[usize],
        check_receiver: bool,
    ) -> Option<TaintState> {
        if check_receiver {
            if let Some(ref recv) = parsed.receiver {
                if let Some(taint) = self.eval_arg_taint(recv, env) {
                    return Some(taint);
                }
            }
        }
        for &idx in param_indices {
            if let Some(arg) = parsed.args.get(idx) {
                if let Some(taint) = self.eval_arg_taint(arg, env) {
                    return Some(taint);
                }
            }
        }
        None
    }

    fn emit_taint_finding(
        &mut self,
        call: &SyntaxNode,
        vuln_type: VulnType,
        taint: TaintState,
        recv_text: Option<&str>,
        method: &str,
    ) {
        let loc = self.node_location(call);
        let target = recv_text.map_or_else(|| method.to_string(), |r| format!("{r}.{method}"));
        let final_taint = taint.propagate(
            loc.clone(),
            format!("Flows into sink `{target}`"),
            call.text().to_string(),
        );
        let message = format!(
            "Potential {} in Kotlin: untrusted data reaches `{target}`",
            vuln_type.description()
        );
        let mut finding = Finding::new(vuln_type, message, loc.clone(), call.text().to_string())
            .with_rule_id(format!("kotlin-taint:{}", vuln_type.as_str()));
        finding.sink_location = Some(loc);
        finding.confidence = 0.9;
        finding.set_source_kind(final_taint.source_kind().map(|k| format!("{k:?}")));
        finding.set_sink_kind(Some(target));
        if let Some(path) = final_taint.path() {
            finding.dataflow = path
                .iter()
                .map(crate::taint::state::FlowStep::to_finding_step)
                .collect();
        }
        self.findings.push(finding);
    }

    fn eval_arg_taint(&self, arg: &CallArg, env: &LocalEnv) -> Option<TaintState> {
        match arg {
            CallArg::Node(node) => self.eval_expr_taint(node, env),
            CallArg::Ident(name) => env.tainted.get(name).cloned(),
            CallArg::StringLit(text, range) => self.eval_kotlin_string_template(text, *range, env),
            CallArg::IntLit(_) | CallArg::BoolLit(_) => None,
        }
    }

    fn eval_arg_const(&self, arg: &CallArg, env: &LocalEnv) -> Option<KtConstVal> {
        match arg {
            CallArg::Node(node) => self.eval_expr_const(node, env),
            CallArg::Ident(name) => env.const_vars.get(name).cloned(),
            CallArg::StringLit(raw, _) => extract_const_string_from_raw(raw).map(KtConstVal::Str),
            CallArg::IntLit(i) => Some(KtConstVal::Int(*i)),
            CallArg::BoolLit(b) => Some(KtConstVal::Bool(*b)),
        }
    }

    fn eval_expr_const(&self, node: &SyntaxNode, env: &LocalEnv) -> Option<KtConstVal> {
        match node.kind() {
            SyntaxKind::LITERAL_EXPR => {
                for tok in node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    match tok.kind() {
                        SyntaxKind::INT_LITERAL => {
                            let cleaned = tok
                                .text()
                                .replace('_', "")
                                .trim_end_matches(['L', 'l', 'u', 'U'])
                                .to_string();
                            if let Ok(v) = cleaned.parse::<i64>() {
                                return Some(KtConstVal::Int(v));
                            }
                        }
                        SyntaxKind::TRUE_KW => return Some(KtConstVal::Bool(true)),
                        SyntaxKind::FALSE_KW => return Some(KtConstVal::Bool(false)),
                        k if k.is_string_literal() => {
                            return extract_const_string_from_raw(tok.text()).map(KtConstVal::Str);
                        }
                        _ => {}
                    }
                }
                None
            }
            SyntaxKind::PAREN_EXPR => {
                for el in node.children_with_tokens() {
                    match el {
                        NodeOrToken::Node(c) => {
                            if let Some(v) = self.eval_expr_const(&c, env) {
                                return Some(v);
                            }
                        }
                        NodeOrToken::Token(tok) => {
                            if let Some(arg) = token_to_call_arg(&tok) {
                                return self.eval_arg_const(&arg, env);
                            }
                        }
                    }
                }
                None
            }
            SyntaxKind::UNARY_EXPR => {
                let mut op: Option<SyntaxKind> = None;
                let mut operand: Option<CallArg> = None;
                for el in node.children_with_tokens() {
                    match el {
                        NodeOrToken::Token(tok)
                            if matches!(
                                tok.kind(),
                                SyntaxKind::BANG | SyntaxKind::MINUS | SyntaxKind::PLUS
                            ) =>
                        {
                            op = Some(tok.kind());
                        }
                        NodeOrToken::Node(c) => operand = Some(CallArg::Node(c)),
                        NodeOrToken::Token(tok) => {
                            if let Some(arg) = token_to_call_arg(&tok) {
                                operand = Some(arg);
                            }
                        }
                    }
                }
                let val = self.eval_arg_const(&operand?, env)?;
                match (op?, val) {
                    (SyntaxKind::BANG, KtConstVal::Bool(b)) => Some(KtConstVal::Bool(!b)),
                    (SyntaxKind::MINUS, KtConstVal::Int(i)) => i.checked_neg().map(KtConstVal::Int),
                    (SyntaxKind::PLUS, KtConstVal::Int(i)) => Some(KtConstVal::Int(i)),
                    _ => None,
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let mut lhs: Option<CallArg> = None;
                let mut op: Option<SyntaxKind> = None;
                let mut rhs: Option<CallArg> = None;
                for el in node.children_with_tokens() {
                    match el {
                        NodeOrToken::Token(tok)
                            if matches!(
                                tok.kind(),
                                SyntaxKind::PLUS
                                    | SyntaxKind::MINUS
                                    | SyntaxKind::STAR
                                    | SyntaxKind::SLASH
                                    | SyntaxKind::PERCENT
                                    | SyntaxKind::EQEQ
                                    | SyntaxKind::BANGEQ
                                    | SyntaxKind::EQEQEQ
                                    | SyntaxKind::BANGEQEQ
                                    | SyntaxKind::LT
                                    | SyntaxKind::LTEQ
                                    | SyntaxKind::GT
                                    | SyntaxKind::GTEQ
                                    | SyntaxKind::AMPAMP
                                    | SyntaxKind::PIPEPIPE
                            ) =>
                        {
                            if op.is_none() {
                                op = Some(tok.kind());
                            }
                        }
                        NodeOrToken::Node(c) => {
                            if op.is_none() {
                                lhs = Some(CallArg::Node(c));
                            } else if rhs.is_none() {
                                rhs = Some(CallArg::Node(c));
                            }
                        }
                        NodeOrToken::Token(tok) => {
                            if let Some(arg) = token_to_call_arg(&tok) {
                                if op.is_none() {
                                    lhs = Some(arg);
                                } else if rhs.is_none() {
                                    rhs = Some(arg);
                                }
                            }
                        }
                    }
                }
                let op = op?;
                let lv = self.eval_arg_const(&lhs?, env)?;
                let rv = self.eval_arg_const(&rhs?, env)?;
                match (op, lv, rv) {
                    (SyntaxKind::PLUS, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        a.checked_add(b).map(KtConstVal::Int)
                    }
                    (SyntaxKind::MINUS, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        a.checked_sub(b).map(KtConstVal::Int)
                    }
                    (SyntaxKind::STAR, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        a.checked_mul(b).map(KtConstVal::Int)
                    }
                    (SyntaxKind::SLASH, KtConstVal::Int(a), KtConstVal::Int(b)) if b != 0 => {
                        a.checked_div(b).map(KtConstVal::Int)
                    }
                    (SyntaxKind::PERCENT, KtConstVal::Int(a), KtConstVal::Int(b)) if b != 0 => {
                        a.checked_rem(b).map(KtConstVal::Int)
                    }
                    (SyntaxKind::PLUS, KtConstVal::Str(a), KtConstVal::Str(b)) => {
                        Some(KtConstVal::Str(format!("{a}{b}")))
                    }
                    (SyntaxKind::EQEQ | SyntaxKind::EQEQEQ, a, b) => Some(KtConstVal::Bool(a == b)),
                    (SyntaxKind::BANGEQ | SyntaxKind::BANGEQEQ, a, b) => {
                        Some(KtConstVal::Bool(a != b))
                    }
                    (SyntaxKind::LT, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        Some(KtConstVal::Bool(a < b))
                    }
                    (SyntaxKind::LTEQ, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        Some(KtConstVal::Bool(a <= b))
                    }
                    (SyntaxKind::GT, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        Some(KtConstVal::Bool(a > b))
                    }
                    (SyntaxKind::GTEQ, KtConstVal::Int(a), KtConstVal::Int(b)) => {
                        Some(KtConstVal::Bool(a >= b))
                    }
                    (SyntaxKind::AMPAMP, KtConstVal::Bool(a), KtConstVal::Bool(b)) => {
                        Some(KtConstVal::Bool(a && b))
                    }
                    (SyntaxKind::PIPEPIPE, KtConstVal::Bool(a), KtConstVal::Bool(b)) => {
                        Some(KtConstVal::Bool(a || b))
                    }
                    _ => None,
                }
            }
            _ => {
                // Single-token wrapper node
                for tok in node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    if let Some(arg) = token_to_call_arg(&tok) {
                        return self.eval_arg_const(&arg, env);
                    }
                }
                None
            }
        }
    }

    fn eval_expr_taint(&self, node: &SyntaxNode, env: &LocalEnv) -> Option<TaintState> {
        match node.kind() {
            SyntaxKind::LITERAL_EXPR => {
                for tok in node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    if tok.kind().is_string_literal() {
                        return self.eval_kotlin_string_template(tok.text(), tok.text_range(), env);
                    }
                }
                None
            }
            SyntaxKind::PAREN_EXPR | SyntaxKind::UNARY_EXPR | SyntaxKind::AS_EXPR => {
                // `x!!`, `(x)`, `x as String`, `x as? String`
                for child in node.children() {
                    if let Some(t) = self.eval_expr_taint(&child, env) {
                        return Some(t);
                    }
                }
                for tok in node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    if matches!(tok.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT) {
                        if let Some(t) = env.tainted.get(unquote_ident(tok.text())) {
                            return Some(t.clone());
                        }
                    }
                }
                None
            }
            SyntaxKind::BINARY_EXPR => {
                // Named argument `sql = expr` -> evaluate RHS only
                if let Some((_, rhs)) = split_named_arg(node) {
                    return self.eval_expr_taint(&rhs, env);
                }
                // Check child nodes and bare ident/string tokens (handles `+`, `?:`, etc.)
                for el in node.children_with_tokens() {
                    match el {
                        NodeOrToken::Node(child) => {
                            if let Some(t) = self.eval_expr_taint(&child, env) {
                                return Some(t);
                            }
                        }
                        NodeOrToken::Token(tok) => {
                            if matches!(tok.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT)
                            {
                                if let Some(t) = env.tainted.get(unquote_ident(tok.text())) {
                                    return Some(t.clone());
                                }
                            } else if tok.kind().is_string_literal() {
                                if let Some(t) = self.eval_kotlin_string_template(
                                    tok.text(),
                                    tok.text_range(),
                                    env,
                                ) {
                                    return Some(t);
                                }
                            }
                        }
                    }
                }
                None
            }
            SyntaxKind::ARRAY_ACCESS_EXPR => {
                // Ktor sources: `call.parameters["id"]`, `call.request.queryParameters["q"]`,
                // `call.request.headers["X-User"]`, `call.request.cookies["sid"]`
                let text = node.text().to_string();
                if is_ktor_subscript_source(&text) {
                    return Some(TaintState::tainted_with_kind(
                        text.trim().to_string(),
                        self.node_location(node),
                        text,
                        VulnTypes::all_vulns(),
                        TrustLevel::Untrusted,
                        SourceKind::HttpRequest,
                    ));
                }
                // Element-/key-precise collection read: `list[0]`, `map["safe"]`
                if let Some((base_var, idx_arg)) = split_array_access(node) {
                    if let Some(const_idx) = self.eval_arg_const(&idx_arg, env) {
                        match const_idx {
                            KtConstVal::Int(i) if i >= 0 => {
                                if let Some(elems) = env.list_elements.get(&base_var) {
                                    let idx = usize::try_from(i).unwrap_or(0);
                                    return elems.get(idx).and_then(Clone::clone);
                                }
                            }
                            KtConstVal::Str(key) => {
                                if let Some(map) = env.map_entries.get(&base_var) {
                                    return map.get(&key).and_then(Clone::clone);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                // Otherwise propagate taint if base array/map expression is tainted.
                if let Some(first_child) = node.children().next() {
                    if let Some(t) = self.eval_expr_taint(&first_child, env) {
                        return Some(t);
                    }
                }
                if let Some(first_ident) = node
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .find(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
                {
                    if let Some(t) = env.tainted.get(unquote_ident(first_ident.text())) {
                        return Some(t.clone());
                    }
                }
                None
            }
            SyntaxKind::MEMBER_ACCESS_EXPR | SyntaxKind::SAFE_ACCESS_EXPR => {
                // Check Ktor / Servlet property sources like `request.queryString`, `request.pathInfo`,
                // `call.request.uri`, `call.parameters`.
                let full_text = node.text().to_string();
                if is_kotlin_property_source(&full_text) {
                    return Some(TaintState::tainted_with_kind(
                        full_text.trim().to_string(),
                        self.node_location(node),
                        full_text,
                        VulnTypes::all_vulns(),
                        TrustLevel::Untrusted,
                        SourceKind::HttpRequest,
                    ));
                }
                // Propagate taint from receiver (e.g. `user.length` is clean, `user.name` is tainted)
                let member_name = trailing_ident(node);
                if matches!(
                    member_name.as_deref(),
                    Some("length" | "size" | "indices" | "lastIndex")
                ) {
                    return None;
                }
                for child in node.children() {
                    if let Some(t) = self.eval_expr_taint(&child, env) {
                        return Some(t);
                    }
                }
                if let Some(first_ident) = leading_ident(node) {
                    if let Some(t) = env.tainted.get(first_ident.as_str()) {
                        return Some(t.clone());
                    }
                }
                None
            }
            SyntaxKind::CALL_EXPR => self.eval_call_taint(node, env),
            SyntaxKind::IF_EXPR => {
                let (cond_opt, then_opt, else_opt) = split_if_expr(node);
                let const_cond = cond_opt
                    .as_ref()
                    .and_then(|c| self.eval_arg_const(c, env))
                    .and_then(|v| match v {
                        KtConstVal::Bool(b) => Some(b),
                        _ => None,
                    });
                match const_cond {
                    Some(true) => then_opt.and_then(|b| self.eval_branch_expr_taint(&b, env)),
                    Some(false) => else_opt.and_then(|b| self.eval_branch_expr_taint(&b, env)),
                    None => then_opt
                        .and_then(|b| self.eval_branch_expr_taint(&b, env))
                        .or_else(|| else_opt.and_then(|b| self.eval_branch_expr_taint(&b, env))),
                }
            }
            SyntaxKind::WHEN_EXPR => {
                let (subject_opt, entries) = split_when_expr(node);
                let subject_const = subject_opt
                    .as_ref()
                    .and_then(|s| self.eval_arg_const(s, env));
                if let Some(ref subj_val) = subject_const {
                    for entry in &entries {
                        if entry.is_else
                            || entry
                                .conditions
                                .iter()
                                .any(|c| self.eval_arg_const(c, env).as_ref() == Some(subj_val))
                        {
                            return entry
                                .body
                                .as_ref()
                                .and_then(|b| self.eval_branch_expr_taint(b, env));
                        }
                    }
                    return None;
                }
                if subject_opt.is_none() {
                    let mut result = None;
                    for entry in &entries {
                        if entry.is_else {
                            if result.is_none() {
                                result = entry
                                    .body
                                    .as_ref()
                                    .and_then(|b| self.eval_branch_expr_taint(b, env));
                            }
                            break;
                        }
                        let mut any_true = false;
                        let mut all_false = !entry.conditions.is_empty();
                        for cond in &entry.conditions {
                            match self.eval_arg_const(cond, env) {
                                Some(KtConstVal::Bool(true)) => {
                                    any_true = true;
                                    all_false = false;
                                }
                                Some(KtConstVal::Bool(false)) => {}
                                _ => all_false = false,
                            }
                        }
                        if all_false {
                            continue;
                        }
                        if result.is_none() {
                            result = entry
                                .body
                                .as_ref()
                                .and_then(|b| self.eval_branch_expr_taint(b, env));
                        }
                        if any_true {
                            break;
                        }
                    }
                    return result;
                }
                for entry in &entries {
                    if let Some(t) = entry
                        .body
                        .as_ref()
                        .and_then(|b| self.eval_branch_expr_taint(b, env))
                    {
                        return Some(t);
                    }
                }
                None
            }
            SyntaxKind::TRY_EXPR => {
                for child in node.children() {
                    if let Some(t) = self.eval_expr_taint(&child, env) {
                        return Some(t);
                    }
                }
                None
            }
            _ => {
                // Fallback for simple identifier/wrapper nodes
                for child in node.children() {
                    if let Some(t) = self.eval_expr_taint(&child, env) {
                        return Some(t);
                    }
                }
                None
            }
        }
    }

    fn eval_branch_expr_taint(&self, branch: &CallArg, env: &LocalEnv) -> Option<TaintState> {
        match branch {
            CallArg::Node(node) if node.kind() == SyntaxKind::BLOCK => {
                let mut last_expr = None;
                for child in node.children() {
                    last_expr = Some(child);
                }
                if let Some(expr) = last_expr {
                    if expr.kind() == SyntaxKind::EXPR_STMT {
                        if let Some(inner) = expr.children().next() {
                            return self.eval_expr_taint(&inner, env);
                        }
                    }
                    if let Some(t) = self.eval_expr_taint(&expr, env) {
                        return Some(t);
                    }
                }
                // Bare identifier in single-expression block `{ x }`
                node.children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
                    .last()
                    .and_then(|tok| env.tainted.get(unquote_ident(tok.text())).cloned())
            }
            _ => self.eval_arg_taint(branch, env),
        }
    }

    fn eval_call_taint(&self, call: &SyntaxNode, env: &LocalEnv) -> Option<TaintState> {
        let parsed = parse_kotlin_call(call);
        let method = parsed.method_name.as_str();
        let recv_text = parsed.receiver_text.as_deref();
        let recv_type = recv_text
            .and_then(|r| env.var_types.get(r).map(String::as_str))
            .or_else(|| recv_text.filter(|r| r.chars().next().is_some_and(char::is_uppercase)));
        let sem = self.scanner.semantic_index();

        // 0. Element-/key-precise Kotlin collection getters (`list.get(0)`, `list.first()`,
        //    `list.last()`, `map.get("safe")`, `map.getValue("safe")`, `map.getOrDefault("safe", "")`).
        if let Some(rname) = recv_text {
            match method {
                "get" | "getValue" | "getOrNull" | "elementAt" | "elementAtOrNull"
                    if !parsed.args.is_empty() =>
                {
                    if let Some(const_idx) = self.eval_arg_const(&parsed.args[0], env) {
                        match const_idx {
                            KtConstVal::Int(i) if i >= 0 => {
                                if let Some(elems) = env.list_elements.get(rname) {
                                    let idx = usize::try_from(i).unwrap_or(0);
                                    return elems.get(idx).and_then(Clone::clone);
                                }
                            }
                            KtConstVal::Str(key) => {
                                if let Some(map) = env.map_entries.get(rname) {
                                    return map.get(&key).and_then(Clone::clone);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "getOrDefault" if parsed.args.len() >= 2 => {
                    if let Some(KtConstVal::Str(key)) = self.eval_arg_const(&parsed.args[0], env) {
                        if let Some(map) = env.map_entries.get(rname) {
                            return map
                                .get(&key)
                                .and_then(Clone::clone)
                                .or_else(|| self.eval_arg_taint(&parsed.args[1], env));
                        }
                    }
                }
                "first" | "firstOrNull" if parsed.args.is_empty() => {
                    if let Some(elems) = env.list_elements.get(rname) {
                        return elems.first().and_then(Clone::clone);
                    }
                }
                "last" | "lastOrNull" if parsed.args.is_empty() => {
                    if let Some(elems) = env.list_elements.get(rname) {
                        return elems.last().and_then(Clone::clone);
                    }
                }
                _ => {}
            }
        }

        // 1. Check Kotlin/Ktor/Servlet taint sources (with transitive supertype lookup).
        if let Some(kind) = classify_kotlin_source(recv_text, recv_type, method) {
            let desc = recv_text.map_or_else(|| method.to_string(), |r| format!("{r}.{method}"));
            return Some(TaintState::tainted_with_kind(
                desc,
                self.node_location(call),
                call.text().to_string(),
                VulnTypes::all_vulns(),
                kind.trust_level(),
                kind,
            ));
        }
        let source_kind = recv_type
            .and_then(|ty| {
                sem.supertypes_of(ty)
                    .into_iter()
                    .find_map(|sup| self.scanner.source_registry.is_source(Some(&sup), method))
            })
            .or_else(|| self.scanner.source_registry.is_source(recv_text, method));
        if let Some(kind) = source_kind {
            let desc = recv_text.map_or_else(|| method.to_string(), |r| format!("{r}.{method}"));
            return Some(TaintState::tainted_with_kind(
                desc,
                self.node_location(call),
                call.text().to_string(),
                VulnTypes::all_vulns(),
                kind.trust_level(),
                kind,
            ));
        }

        // 2. Check Kotlin numeric/type-conversion sanitizers (e.g., `user.toInt()`, `toLongOrNull()`).
        if is_kotlin_safe_conversion(recv_text, method) {
            return None;
        }

        // 3. Check `WorkspaceSemanticIndex` polymorphic / cross-language summaries (Kotlin <-> Java)
        //    and `MethodSummaryRegistry` (built-in + bytecode JAR summaries) across supertypes.
        let ws_summary = recv_type.and_then(|ty| {
            let qualifier = recv_text.and_then(|r| env.var_qualifiers.get(r).map(String::as_str));
            let ws = self.scanner.workspace_summaries.read().ok()?;
            sem.lookup_polymorphic_summary(ty, method, qualifier, &**ws)
        });
        let summary_opt: Option<std::borrow::Cow<'_, crate::method_summaries::MethodSummary>> =
            ws_summary.map(std::borrow::Cow::Owned).or_else(|| {
                recv_type
                    .and_then(|ty| {
                        sem.supertypes_of(ty).into_iter().find_map(|sup| {
                            self.scanner
                                .method_summaries
                                .get_summary(Some(&sup), method)
                                .map(std::borrow::Cow::Borrowed)
                        })
                    })
                    .or_else(|| {
                        self.scanner
                            .method_summaries
                            .get_summary(recv_text, method)
                            .map(std::borrow::Cow::Borrowed)
                    })
            });

        if let Some(summary) = summary_opt {
            // If the summary sanitizes specific vulnerability classes (e.g., Java or Kotlin
            // sanitizer helper / DI interface implementation), apply sanitization directly.
            if !summary.sanitized_for.is_empty() {
                let input_taint = match &summary.taint_behavior {
                    TaintBehavior::PropagatesArg { arg_index } => parsed
                        .args
                        .get(*arg_index)
                        .and_then(|a| self.eval_arg_taint(a, env)),
                    TaintBehavior::CombinesArgs { arg_indices } => {
                        arg_indices.iter().find_map(|idx| {
                            parsed
                                .args
                                .get(*idx)
                                .and_then(|a| self.eval_arg_taint(a, env))
                        })
                    }
                    _ => parsed
                        .receiver
                        .as_ref()
                        .and_then(|r| self.eval_arg_taint(r, env))
                        .or_else(|| parsed.args.iter().find_map(|a| self.eval_arg_taint(a, env))),
                };
                if let Some(taint) = input_taint {
                    let sanitized = taint.sanitize(summary.sanitized_for);
                    if sanitized.is_clean() {
                        return None;
                    }
                    return Some(sanitized);
                }
                return None;
            }

            match &summary.taint_behavior {
                TaintBehavior::AlwaysClean => return None,
                TaintBehavior::AlwaysTainted => {
                    let desc =
                        recv_text.map_or_else(|| method.to_string(), |r| format!("{r}.{method}"));
                    return Some(TaintState::tainted_with_kind(
                        desc,
                        self.node_location(call),
                        call.text().to_string(),
                        VulnTypes::all_vulns(),
                        TrustLevel::SemiTrusted,
                        SourceKind::Deserialization,
                    ));
                }
                TaintBehavior::PropagatesReceiver => {
                    if let Some(ref recv) = parsed.receiver {
                        if let Some(t) = self.eval_arg_taint(recv, env) {
                            return Some(t);
                        }
                    }
                    if summary.exact {
                        return None;
                    }
                }
                TaintBehavior::PropagatesArg { arg_index } => {
                    if let Some(arg) = parsed.args.get(*arg_index) {
                        if let Some(t) = self.eval_arg_taint(arg, env) {
                            return Some(t);
                        }
                    }
                    if summary.exact {
                        return None;
                    }
                }
                TaintBehavior::CombinesArgs { arg_indices } => {
                    for &idx in arg_indices {
                        if let Some(arg) = parsed.args.get(idx) {
                            if let Some(t) = self.eval_arg_taint(arg, env) {
                                return Some(t);
                            }
                        }
                    }
                    if summary.exact {
                        return None;
                    }
                }
                TaintBehavior::PropagatesAll => {
                    if let Some(ref recv) = parsed.receiver {
                        if let Some(t) = self.eval_arg_taint(recv, env) {
                            return Some(t);
                        }
                    }
                    for arg in &parsed.args {
                        if let Some(t) = self.eval_arg_taint(arg, env) {
                            return Some(t);
                        }
                    }
                    if summary.exact {
                        return None;
                    }
                }
                TaintBehavior::TaintsReceiver { .. }
                | TaintBehavior::TaintsReceiverFromValue { .. } => {}
            }
        }

        // 4. Check registered sanitizers across receiver type and transitive supertypes
        //    (e.g., `HtmlUtils.htmlEscape`, `URLEncoder.encode`, `Pattern.quote`).
        let sanitized_opt = recv_type
            .and_then(|ty| {
                sem.supertypes_of(ty).into_iter().find_map(|sup| {
                    self.scanner
                        .sanitizer_registry
                        .is_sanitizer(Some(&sup), method)
                })
            })
            .or_else(|| {
                self.scanner
                    .sanitizer_registry
                    .is_sanitizer(recv_text, method)
            });
        if let Some(sanitized_vulns) = sanitized_opt {
            let input_taint = parsed
                .receiver
                .as_ref()
                .and_then(|r| self.eval_arg_taint(r, env))
                .or_else(|| parsed.args.iter().find_map(|a| self.eval_arg_taint(a, env)));
            if let Some(taint) = input_taint {
                let sanitized = taint.sanitize(sanitized_vulns);
                if sanitized.is_clean() {
                    return None;
                }
                return Some(sanitized);
            }
            return None;
        }

        // 5. Kotlin scope functions: `tainted.let { v -> ... }`, `.also { ... }`, `.run { ... }`, `.apply { ... }`
        if matches!(method, "let" | "run" | "also" | "apply") {
            let recv_taint = parsed
                .receiver
                .as_ref()
                .and_then(|r| self.eval_arg_taint(r, env));
            if matches!(method, "also" | "apply") {
                return recv_taint;
            }
            if let Some(lambda) = call
                .children()
                .find(|c| c.kind() == SyntaxKind::LAMBDA_EXPR)
            {
                let mut lambda_env = env.clone();
                if let Some(rt) = recv_taint {
                    let params = lambda_param_names(&lambda);
                    let binding = params.first().cloned().unwrap_or_else(|| "it".to_string());
                    lambda_env.tainted.insert(binding, rt);
                }
                // Return taint of the last expression in the lambda body.
                return self.eval_lambda_return_taint(&lambda, &lambda_env);
            }
        }

        // 6. Default conservative propagation: receiver or any argument taint flows to return value.
        if let Some(ref recv) = parsed.receiver {
            if let Some(t) = self.eval_arg_taint(recv, env) {
                return Some(t);
            }
        }
        for arg in &parsed.args {
            if let Some(t) = self.eval_arg_taint(arg, env) {
                return Some(t);
            }
        }
        None
    }

    fn infer_expr_type_with_semantic(&self, expr: &SyntaxNode, env: &LocalEnv) -> Option<String> {
        if let Some(basic) = infer_expr_type(expr) {
            return Some(basic);
        }
        if expr.kind() == SyntaxKind::CALL_EXPR {
            let parsed = parse_kotlin_call(expr);
            let recv_type = parsed
                .receiver_text
                .as_deref()
                .and_then(|r| env.var_types.get(r).map(String::as_str))
                .or_else(|| {
                    parsed
                        .receiver_text
                        .as_deref()
                        .filter(|r| r.chars().next().is_some_and(char::is_uppercase))
                });
            if let Some(rty) = recv_type {
                let sem = self.scanner.semantic_index();
                if let Some(ret) = sem.resolve_method_return_type(rty, None, &parsed.method_name) {
                    return Some(ret.raw_type);
                }
            }
        }
        None
    }

    fn eval_lambda_return_taint(&self, lambda: &SyntaxNode, env: &LocalEnv) -> Option<TaintState> {
        let mut last_expr = None;
        for child in lambda.children() {
            if child.kind() != SyntaxKind::LAMBDA_PARAMETERS {
                last_expr = Some(child);
            }
        }
        if let Some(expr) = last_expr {
            if expr.kind() == SyntaxKind::EXPR_STMT {
                if let Some(inner) = expr.children().next() {
                    return self.eval_expr_taint(&inner, env);
                }
            }
            if let Some(t) = self.eval_expr_taint(&expr, env) {
                return Some(t);
            }
        }
        // Handle bare identifier lambda body like `{ it }` or `{ v -> v }`
        let last_ident = lambda
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
            .last();
        last_ident.and_then(|tok| env.tainted.get(unquote_ident(tok.text())).cloned())
    }

    /// Evaluate a Kotlin string literal (`"..."` or `"""..."""`) for `$ident` and `${expr}`
    /// template interpolations.
    fn eval_kotlin_string_template(
        &self,
        raw: &str,
        range: rowan::TextRange,
        env: &LocalEnv,
    ) -> Option<TaintState> {
        let is_raw = raw.starts_with("\"\"\"");
        let inner = if is_raw {
            raw.strip_prefix("\"\"\"")
                .and_then(|s| s.strip_suffix("\"\"\""))
                .unwrap_or("")
        } else {
            raw.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or("")
        };

        let bytes = inner.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if !is_raw && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'$' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'{' {
                    // Find matching '}' respecting nested braces and quotes.
                    let expr_start = i + 2;
                    let mut depth = 1usize;
                    let mut j = expr_start;
                    while j < bytes.len() && depth > 0 {
                        match bytes[j] {
                            b'{' => depth += 1,
                            b'}' => depth -= 1,
                            _ => {}
                        }
                        if depth > 0 {
                            j += 1;
                        }
                    }
                    let expr_str = &inner[expr_start..j];
                    if let Some(taint) = self.eval_template_subexpr(expr_str, range, env) {
                        return Some(taint);
                    }
                    i = j + 1;
                    continue;
                } else if (bytes[i + 1] as char).is_ascii_alphabetic() || bytes[i + 1] == b'_' {
                    let ident_start = i + 1;
                    let mut j = ident_start;
                    while j < bytes.len()
                        && ((bytes[j] as char).is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    let ident = &inner[ident_start..j];
                    if let Some(taint) = env.tainted.get(ident) {
                        let loc = self.range_location(range);
                        return Some(taint.propagate(
                            loc,
                            format!("Interpolated `${ident}` into Kotlin string template"),
                            raw.to_string(),
                        ));
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
        None
    }

    fn eval_template_subexpr(
        &self,
        expr_str: &str,
        outer_range: rowan::TextRange,
        env: &LocalEnv,
    ) -> Option<TaintState> {
        let trimmed = expr_str.trim();
        if let Some(taint) = env.tainted.get(trimmed) {
            let loc = self.range_location(outer_range);
            return Some(taint.propagate(
                loc,
                format!("Interpolated `${{{trimmed}}}` into Kotlin string template"),
                trimmed.to_string(),
            ));
        }

        // Parse `${...}` snippet inside a dummy property so `hyperion_kotlin::parse` yields a full expression CST.
        let wrapper = format!("val __tpl = {trimmed}");
        let sub_tree = hyperion_kotlin::parse(&wrapper);
        let sub_root = SyntaxNode::new_root(sub_tree.green_node);
        let prop = sub_root
            .children()
            .find(|c| c.kind() == SyntaxKind::PROPERTY_DECL)?;
        let init = property_initializer(&prop)?;
        self.eval_expr_taint(&init, env).map(|taint| {
            let loc = self.range_location(outer_range);
            taint.propagate(
                loc,
                format!("Interpolated `${{{trimmed}}}` into Kotlin string template"),
                trimmed.to_string(),
            )
        })
    }

    // =========================================================================
    // Kotlin Pattern-Based Security Checks (Crypto, Secrets, TLS, Cookies)
    // =========================================================================

    fn check_property_patterns(&mut self, prop: &SyntaxNode) {
        let (enclosing_class, enclosing_fn) = enclosing_kotlin_context(prop, &self.file);
        if crate::context::is_demo_or_test_context(
            &self.file,
            &enclosing_class,
            enclosing_fn.as_deref(),
        ) {
            return;
        }
        let Some((name, _)) = property_name_and_type(prop) else {
            return;
        };
        let lower_name = name.to_lowercase();
        let Some(init) = property_initializer(prop) else {
            return;
        };

        // 1. Hardcoded secrets in `val apiKey = "..."` / `val password = "..."`
        let is_secret_name = lower_name.contains("password")
            || lower_name.contains("passwd")
            || lower_name.contains("secret")
            || lower_name.contains("apikey")
            || lower_name.contains("api_key")
            || lower_name.contains("accesskey")
            || lower_name.contains("privatekey")
            || lower_name.contains("jwt_key")
            || lower_name.contains("auth_token");

        if is_secret_name && init.kind() == SyntaxKind::LITERAL_EXPR {
            if let Some(val) = extract_plain_string_literal(&init) {
                if is_likely_hardcoded_secret(&val) {
                    let loc = self.node_location(prop);
                    let mut finding = Finding::new(
                        VulnType::HardcodedSecret,
                        format!(
                            "Hardcoded secret in Kotlin property `{name}`. Load secrets from environment variables or a vault."
                        ),
                        loc,
                        prop.text().to_string(),
                    )
                    .with_rule_id("kotlin-pattern:hardcoded_secret");
                    finding.severity = Severity::High;
                    finding.confidence = 0.85;
                    self.findings.push(finding);
                }
            }
        }

        // 2. Insecure Random assigned to security-sensitive property
        let is_security_random_name = lower_name.contains("token")
            || lower_name.contains("secret")
            || lower_name.contains("nonce")
            || lower_name.contains("otp")
            || lower_name.contains("salt")
            || lower_name.contains("session")
            || lower_name.contains("key");
        if is_security_random_name {
            let init_text = init.text().to_string();
            if (init_text.contains("Random(") || init_text.contains("Random."))
                && !init_text.contains("SecureRandom")
            {
                let loc = self.node_location(prop);
                let mut finding = Finding::new(
                    VulnType::InsecureRandom,
                    format!(
                        "Non-cryptographic `Random` used for security-sensitive value `{name}`. Use `java.security.SecureRandom`."
                    ),
                    loc,
                    prop.text().to_string(),
                )
                .with_rule_id("kotlin-pattern:insecure_random");
                finding.severity = Severity::Medium;
                finding.confidence = 0.85;
                self.findings.push(finding);
            }
        }
    }

    fn run_pattern_checks(&mut self, root: &SyntaxNode) {
        let mut calls = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::CALL_EXPR, &mut calls);
        for call in &calls {
            let parsed = parse_kotlin_call(call);
            let recv = parsed.receiver_text.as_deref().unwrap_or("");
            let method = parsed.method_name.as_str();

            // Weak Hash: MessageDigest.getInstance("MD5" | "SHA-1" | "SHA1")
            if recv.ends_with("MessageDigest") && method == "getInstance" {
                if let Some(alg) = first_string_arg(&parsed.args) {
                    let upper = alg.to_uppercase();
                    if matches!(upper.as_str(), "MD5" | "MD4" | "MD2" | "SHA-1" | "SHA1") {
                        let loc = self.node_location(call);
                        let mut finding = Finding::new(
                            VulnType::WeakHashAlgorithm,
                            format!(
                                "Weak hash algorithm `{alg}` used in Kotlin. Use `SHA-256` or `SHA-384`."
                            ),
                            loc,
                            call.text().to_string(),
                        )
                        .with_rule_id("kotlin-pattern:weak_hash");
                        finding.severity = Severity::Medium;
                        finding.confidence = 0.95;
                        self.findings.push(finding);
                    }
                }
            }

            // Weak Cipher: Cipher.getInstance("AES/ECB/..." | "DES..." | "RC4" | "Blowfish")
            if recv.ends_with("Cipher") && method == "getInstance" {
                if let Some(xform) = first_string_arg(&parsed.args) {
                    let upper = xform.to_uppercase();
                    if upper.contains("/ECB")
                        || upper == "AES"
                        || upper.starts_with("DES")
                        || upper.starts_with("RC2")
                        || upper.starts_with("RC4")
                        || upper.starts_with("ARCFOUR")
                        || upper.starts_with("BLOWFISH")
                    {
                        let loc = self.node_location(call);
                        let mut finding = Finding::new(
                            VulnType::WeakEncryptionMode,
                            format!(
                                "Insecure cipher transformation `{xform}` in Kotlin. Use `AES/GCM/NoPadding`."
                            ),
                            loc,
                            call.text().to_string(),
                        )
                        .with_rule_id("kotlin-pattern:weak_encryption_mode");
                        finding.severity = Severity::High;
                        finding.confidence = 0.95;
                        self.findings.push(finding);
                    }
                }
            }

            // Insecure TLS: SSLContext.getInstance("SSLv3" | "TLSv1" | "TLSv1.0" | "TLSv1.1")
            if recv.ends_with("SSLContext") && method == "getInstance" {
                if let Some(proto) = first_string_arg(&parsed.args) {
                    let upper = proto.to_uppercase();
                    if matches!(
                        upper.as_str(),
                        "SSL" | "SSLV2" | "SSLV3" | "TLS" | "TLSV1" | "TLSV1.0" | "TLSV1.1"
                    ) {
                        let loc = self.node_location(call);
                        let mut finding = Finding::new(
                            VulnType::InsecureTls,
                            format!(
                                "Deprecated TLS/SSL protocol `{proto}`. Use `TLSv1.2` or `TLSv1.3`."
                            ),
                            loc,
                            call.text().to_string(),
                        )
                        .with_rule_id("kotlin-pattern:insecure_tls");
                        finding.severity = Severity::High;
                        finding.confidence = 0.95;
                        self.findings.push(finding);
                    }
                }
            }

            // Insecure Cookie: cookie.setSecure(false) / cookie.setHttpOnly(false)
            if matches!(method, "setSecure" | "setHttpOnly")
                && parsed
                    .args
                    .first()
                    .is_some_and(|a| arg_text(a).trim() == "false")
            {
                let loc = self.node_location(call);
                let mut finding = Finding::new(
                    VulnType::InsecureCookie,
                    format!("Cookie security flag disabled via `{method}(false)`."),
                    loc,
                    call.text().to_string(),
                )
                .with_rule_id("kotlin-pattern:insecure_cookie");
                finding.severity = Severity::Medium;
                finding.confidence = 0.9;
                self.findings.push(finding);
            }
        }

        // Kotlin property-syntax cookie flags: `cookie.isHttpOnly = false`, `cookie.secure = false`
        let mut binaries = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::BINARY_EXPR, &mut binaries);
        for bin in &binaries {
            if !self.is_assignment_expr(bin) {
                continue;
            }
            let (lhs, _, rhs) = split_assignment(bin);
            let lhs_trim = lhs.trim();
            let rhs_is_false = rhs.is_some_and(|r| r.text().to_string().trim() == "false");
            if rhs_is_false
                && (lhs_trim.ends_with(".isHttpOnly")
                    || lhs_trim.ends_with(".httpOnly")
                    || lhs_trim.ends_with(".secure"))
            {
                let loc = self.node_location(bin);
                let mut finding = Finding::new(
                    VulnType::InsecureCookie,
                    format!("Cookie security attribute disabled via `{lhs_trim} = false`."),
                    loc,
                    bin.text().to_string(),
                )
                .with_rule_id("kotlin-pattern:insecure_cookie");
                finding.severity = Severity::Medium;
                finding.confidence = 0.9;
                self.findings.push(finding);
            }
        }
    }

    fn node_location(&self, node: &SyntaxNode) -> Location {
        self.range_location(node.text_range())
    }

    fn range_location(&self, range: rowan::TextRange) -> Location {
        let (start_line, start_col) = self.lines.line_col(range.start());
        let (end_line, end_col) = self.lines.line_col(range.end());
        Location {
            file: self.file.clone(),
            line: start_line,
            column: start_col,
            end_line,
            end_column: end_col,
        }
    }
}

// =============================================================================
// Kotlin CST Extraction Helpers
// =============================================================================

struct KotlinParam {
    name: String,
    type_name: Option<String>,
    annotations: Vec<String>,
    node: SyntaxNode,
}

enum CallArg {
    Node(SyntaxNode),
    Ident(String),
    StringLit(String, rowan::TextRange),
    IntLit(i64),
    BoolLit(bool),
}

struct ParsedKotlinCall {
    receiver: Option<CallArg>,
    receiver_text: Option<String>,
    method_name: String,
    args: Vec<CallArg>,
}

struct WhenEntryParts {
    is_else: bool,
    conditions: Vec<CallArg>,
    body: Option<CallArg>,
}

fn token_to_call_arg(tok: &SyntaxToken) -> Option<CallArg> {
    match tok.kind() {
        SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT => {
            Some(CallArg::Ident(unquote_ident(tok.text()).to_string()))
        }
        SyntaxKind::INT_LITERAL => {
            let cleaned = tok
                .text()
                .replace('_', "")
                .trim_end_matches(['L', 'l', 'u', 'U'])
                .to_string();
            cleaned.parse::<i64>().ok().map(CallArg::IntLit)
        }
        SyntaxKind::TRUE_KW => Some(CallArg::BoolLit(true)),
        SyntaxKind::FALSE_KW => Some(CallArg::BoolLit(false)),
        k if k.is_string_literal() => {
            Some(CallArg::StringLit(tok.text().to_string(), tok.text_range()))
        }
        _ => None,
    }
}

fn extract_const_string_from_raw(raw: &str) -> Option<String> {
    let inner = if raw.starts_with("\"\"\"") {
        raw.strip_prefix("\"\"\"")?.strip_suffix("\"\"\"")?
    } else {
        raw.strip_prefix('"')?.strip_suffix('"')?
    };
    if inner.contains('$') {
        return None;
    }
    Some(inner.to_string())
}

fn enclosing_kotlin_context(node: &SyntaxNode, file: &Path) -> (String, Option<String>) {
    let mut class_name: Option<String> = None;
    let mut fn_name: Option<String> = None;
    for anc in node.ancestors() {
        match anc.kind() {
            SyntaxKind::FUNCTION_DECL if fn_name.is_none() => {
                fn_name = function_name(&anc);
            }
            SyntaxKind::CLASS_DECL | SyntaxKind::OBJECT_DECL if class_name.is_none() => {
                let mut saw_kw = false;
                for tok in anc
                    .children_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                {
                    if matches!(tok.kind(), SyntaxKind::CLASS_KW | SyntaxKind::OBJECT_KW) {
                        saw_kw = true;
                        continue;
                    }
                    if saw_kw
                        && matches!(tok.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT)
                    {
                        class_name = Some(unquote_ident(tok.text()).to_string());
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    let resolved_class = class_name.unwrap_or_else(|| {
        file.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    });
    (resolved_class, fn_name)
}

fn extract_kotlin_qualifier(node: &SyntaxNode) -> Option<String> {
    for child in node.children() {
        if child.kind() == SyntaxKind::ANNOTATION {
            let text = child.text().to_string();
            let trimmed = text.trim();
            if trimmed.starts_with("@Qualifier")
                || trimmed.starts_with("@field:Qualifier")
                || trimmed.starts_with("@param:Qualifier")
            {
                if let Some(start) = trimmed.find('"') {
                    let rest = &trimmed[start + 1..];
                    if let Some(end) = rest.find('"') {
                        return Some(rest[..end].to_string());
                    }
                }
            }
        } else if child.kind() == SyntaxKind::MODIFIERS {
            if let Some(q) = extract_kotlin_qualifier(&child) {
                return Some(q);
            }
        }
    }
    None
}

fn collect_nodes_of_kind(node: &SyntaxNode, kind: SyntaxKind, out: &mut Vec<SyntaxNode>) {
    if node.kind() == kind {
        out.push(node.clone());
    }
    for child in node.children() {
        collect_nodes_of_kind(&child, kind, out);
    }
}

fn unquote_ident(raw: &str) -> &str {
    raw.strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .unwrap_or(raw)
}

fn function_name(func: &SyntaxNode) -> Option<String> {
    let mut saw_fun = false;
    for el in func.children_with_tokens() {
        if let NodeOrToken::Token(tok) = el {
            if tok.kind() == SyntaxKind::FUN_KW {
                saw_fun = true;
                continue;
            }
            if saw_fun && matches!(tok.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT) {
                return Some(unquote_ident(tok.text()).to_string());
            }
        }
    }
    None
}

fn function_parameters(func: &SyntaxNode) -> Vec<KotlinParam> {
    let Some(param_list) = func
        .children()
        .find(|c| c.kind() == SyntaxKind::PARAMETER_LIST)
    else {
        return Vec::new();
    };

    param_list
        .children()
        .filter(|c| c.kind() == SyntaxKind::PARAMETER)
        .filter_map(|p| {
            let annotations = collect_annotation_names(&p);
            let name = p
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
                .map(|t| unquote_ident(t.text()).to_string())?;
            let type_name = p
                .children()
                .find(|c| matches!(c.kind(), SyntaxKind::TYPE_REF | SyntaxKind::NULLABLE_TYPE))
                .map(|t| extract_simple_type_name(&t.text().to_string()));
            Some(KotlinParam {
                name,
                type_name,
                annotations,
                node: p,
            })
        })
        .collect()
}

fn collect_annotation_names(node: &SyntaxNode) -> Vec<String> {
    let mut names = Vec::new();
    for child in node.children() {
        if child.kind() == SyntaxKind::ANNOTATION {
            if let Some(ident) = child
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .find(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
            {
                names.push(unquote_ident(ident.text()).to_string());
            }
        } else if child.kind() == SyntaxKind::MODIFIERS {
            names.extend(collect_annotation_names(&child));
        }
    }
    names
}

fn has_kotlin_annotation(node: &SyntaxNode, target: &str) -> bool {
    collect_annotation_names(node).iter().any(|a| a == target)
}

fn is_tainted_kotlin_param(param: &KotlinParam) -> bool {
    param.annotations.iter().any(|ann| {
        matches!(
            ann.as_str(),
            "RequestParam"
                | "PathVariable"
                | "RequestBody"
                | "RequestHeader"
                | "CookieValue"
                | "ModelAttribute"
                | "QueryParam"
                | "PathParam"
                | "HeaderParam"
                | "FormParam"
                | "MatrixParam"
                | "QueryValue"
                | "Body"
                | "Header"
        )
    })
}

fn property_name_and_type(prop: &SyntaxNode) -> Option<(String, Option<String>)> {
    let mut saw_kw = false;
    let mut name = None;
    for el in prop.children_with_tokens() {
        if let NodeOrToken::Token(tok) = el {
            if matches!(tok.kind(), SyntaxKind::VAL_KW | SyntaxKind::VAR_KW) {
                saw_kw = true;
                continue;
            }
            if saw_kw && matches!(tok.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT) {
                name = Some(unquote_ident(tok.text()).to_string());
                break;
            }
        }
    }
    let name = name?;
    let type_name = prop
        .children()
        .find(|c| matches!(c.kind(), SyntaxKind::TYPE_REF | SyntaxKind::NULLABLE_TYPE))
        .map(|t| extract_simple_type_name(&t.text().to_string()));
    Some((name, type_name))
}

fn property_initializer(prop: &SyntaxNode) -> Option<SyntaxNode> {
    let mut saw_eq = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::EQ => saw_eq = true,
            NodeOrToken::Node(n) if saw_eq => return Some(n),
            _ => {}
        }
    }
    None
}

fn property_initializer_arg(prop: &SyntaxNode) -> Option<CallArg> {
    let mut saw_eq = false;
    for el in prop.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::EQ => saw_eq = true,
            NodeOrToken::Node(n) if saw_eq => return Some(CallArg::Node(n)),
            NodeOrToken::Token(t) if saw_eq => {
                if let Some(arg) = token_to_call_arg(&t) {
                    return Some(arg);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_assignment(node: &SyntaxNode) -> (String, bool, Option<SyntaxNode>) {
    let mut lhs = String::new();
    let mut saw_op = false;
    let mut is_plus_eq = false;
    let mut rhs = None;

    for el in node.children_with_tokens() {
        if !saw_op {
            match el {
                NodeOrToken::Token(t)
                    if matches!(t.kind(), SyntaxKind::EQ | SyntaxKind::PLUSEQ) =>
                {
                    saw_op = true;
                    is_plus_eq = t.kind() == SyntaxKind::PLUSEQ;
                }
                NodeOrToken::Token(t) => lhs.push_str(t.text()),
                NodeOrToken::Node(n) => lhs.push_str(&n.text().to_string()),
            }
        } else if let NodeOrToken::Node(n) = el {
            rhs = Some(n);
            break;
        }
    }
    (lhs, is_plus_eq, rhs)
}

fn split_assignment_full(node: &SyntaxNode) -> (Option<SyntaxNode>, String, bool, Option<CallArg>) {
    let mut lhs_node = None;
    let mut lhs = String::new();
    let mut saw_op = false;
    let mut is_plus_eq = false;
    let mut rhs = None;

    for el in node.children_with_tokens() {
        if saw_op {
            match el {
                NodeOrToken::Node(n) => {
                    rhs = Some(CallArg::Node(n));
                    break;
                }
                NodeOrToken::Token(t) => {
                    if let Some(arg) = token_to_call_arg(&t) {
                        rhs = Some(arg);
                        break;
                    }
                }
            }
        } else {
            match el {
                NodeOrToken::Token(t)
                    if matches!(t.kind(), SyntaxKind::EQ | SyntaxKind::PLUSEQ) =>
                {
                    saw_op = true;
                    is_plus_eq = t.kind() == SyntaxKind::PLUSEQ;
                }
                NodeOrToken::Token(t) => lhs.push_str(t.text()),
                NodeOrToken::Node(n) => {
                    lhs.push_str(&n.text().to_string());
                    lhs_node = Some(n);
                }
            }
        }
    }
    (lhs_node, lhs, is_plus_eq, rhs)
}

fn split_if_expr(if_node: &SyntaxNode) -> (Option<CallArg>, Option<CallArg>, Option<CallArg>) {
    let mut cond: Option<CallArg> = None;
    let mut then_branch: Option<CallArg> = None;
    let mut else_branch: Option<CallArg> = None;
    let mut in_cond = false;
    let mut saw_rparen = false;
    let mut saw_else = false;

    for el in if_node.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::L_PAREN && !saw_rparen => {
                in_cond = true;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::R_PAREN && in_cond => {
                in_cond = false;
                saw_rparen = true;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::ELSE_KW && saw_rparen => {
                saw_else = true;
            }
            NodeOrToken::Node(n) => {
                if in_cond && cond.is_none() {
                    cond = Some(CallArg::Node(n));
                } else if saw_rparen && !saw_else && then_branch.is_none() {
                    then_branch = Some(CallArg::Node(n));
                } else if saw_else && else_branch.is_none() {
                    else_branch = Some(CallArg::Node(n));
                }
            }
            NodeOrToken::Token(t) => {
                if let Some(arg) = token_to_call_arg(&t) {
                    if in_cond && cond.is_none() {
                        cond = Some(arg);
                    } else if saw_rparen && !saw_else && then_branch.is_none() {
                        then_branch = Some(arg);
                    } else if saw_else && else_branch.is_none() {
                        else_branch = Some(arg);
                    }
                }
            }
        }
    }

    (cond, then_branch, else_branch)
}

fn split_when_expr(when_node: &SyntaxNode) -> (Option<CallArg>, Vec<WhenEntryParts>) {
    let mut subject: Option<CallArg> = None;
    let mut entries = Vec::new();
    let mut in_parens = false;
    let mut saw_lbrace = false;

    for el in when_node.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::L_PAREN && !saw_lbrace => {
                in_parens = true;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::R_PAREN && in_parens => {
                in_parens = false;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::L_BRACE => {
                saw_lbrace = true;
            }
            NodeOrToken::Node(n) if in_parens && subject.is_none() => {
                subject = Some(CallArg::Node(n));
            }
            NodeOrToken::Token(t) if in_parens && subject.is_none() => {
                subject = token_to_call_arg(&t);
            }
            NodeOrToken::Node(n) if n.kind() == SyntaxKind::WHEN_ENTRY => {
                entries.push(parse_when_entry(&n));
            }
            _ => {}
        }
    }

    (subject, entries)
}

fn parse_when_entry(entry: &SyntaxNode) -> WhenEntryParts {
    let mut is_else = false;
    let mut conditions = Vec::new();
    let mut body = None;
    let mut saw_arrow = false;

    for el in entry.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::ELSE_KW && !saw_arrow => {
                is_else = true;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::ARROW => {
                saw_arrow = true;
            }
            NodeOrToken::Node(n) => {
                if !saw_arrow {
                    conditions.push(CallArg::Node(n));
                } else if body.is_none() {
                    body = Some(CallArg::Node(n));
                }
            }
            NodeOrToken::Token(t) => {
                if let Some(arg) = token_to_call_arg(&t) {
                    if !saw_arrow {
                        conditions.push(arg);
                    } else if body.is_none() {
                        body = Some(arg);
                    }
                }
            }
        }
    }

    WhenEntryParts {
        is_else,
        conditions,
        body,
    }
}

fn split_array_access(node: &SyntaxNode) -> Option<(String, CallArg)> {
    let mut base_var: Option<String> = None;
    let mut idx_arg: Option<CallArg> = None;
    let mut in_brackets = false;

    for el in node.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::L_BRACKET => {
                in_brackets = true;
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::R_BRACKET => {
                in_brackets = false;
            }
            NodeOrToken::Token(t) if !in_brackets => {
                if matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT)
                    && base_var.is_none()
                {
                    base_var = Some(unquote_ident(t.text()).to_string());
                }
            }
            NodeOrToken::Node(n) if in_brackets && idx_arg.is_none() => {
                idx_arg = Some(CallArg::Node(n));
            }
            NodeOrToken::Token(t) if in_brackets && idx_arg.is_none() => {
                idx_arg = token_to_call_arg(&t);
            }
            _ => {}
        }
    }

    Some((base_var?, idx_arg?))
}

fn split_infix_to(node: &SyntaxNode) -> Option<(CallArg, CallArg)> {
    let mut lhs: Option<CallArg> = None;
    let mut saw_to = false;
    let mut rhs: Option<CallArg> = None;

    for el in node.children_with_tokens() {
        match el {
            NodeOrToken::Token(t)
                if !saw_to
                    && matches!(t.kind(), SyntaxKind::IDENT)
                    && t.text() == "to"
                    && lhs.is_some() =>
            {
                saw_to = true;
            }
            NodeOrToken::Node(n) => {
                if !saw_to && lhs.is_none() {
                    lhs = Some(CallArg::Node(n));
                } else if saw_to && rhs.is_none() {
                    rhs = Some(CallArg::Node(n));
                }
            }
            NodeOrToken::Token(t) => {
                if let Some(arg) = token_to_call_arg(&t) {
                    if !saw_to && lhs.is_none() {
                        lhs = Some(arg);
                    } else if saw_to && rhs.is_none() {
                        rhs = Some(arg);
                    }
                }
            }
        }
    }

    Some((lhs?, rhs?))
}

fn split_named_arg(node: &SyntaxNode) -> Option<(String, SyntaxNode)> {
    let mut ident = None;
    let mut saw_eq = false;
    for el in node.children_with_tokens() {
        match el {
            NodeOrToken::Token(t) if !saw_eq && matches!(t.kind(), SyntaxKind::IDENT) => {
                ident = Some(t.text().to_string());
            }
            NodeOrToken::Token(t) if t.kind() == SyntaxKind::EQ => {
                saw_eq = true;
            }
            NodeOrToken::Node(n) if saw_eq => {
                return Some((ident?, n));
            }
            _ => {}
        }
    }
    None
}

fn parse_kotlin_call(call: &SyntaxNode) -> ParsedKotlinCall {
    let mut receiver: Option<CallArg> = None;
    let mut receiver_text: Option<String> = None;
    let mut method_name = String::new();
    let mut args = Vec::new();
    let mut in_parens = false;

    for el in call.children_with_tokens() {
        match el {
            NodeOrToken::Token(tok) if !in_parens => match tok.kind() {
                SyntaxKind::L_PAREN => in_parens = true,
                SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT => {
                    method_name = unquote_ident(tok.text()).to_string();
                }
                _ => {}
            },
            NodeOrToken::Node(node) if !in_parens => match node.kind() {
                SyntaxKind::MEMBER_ACCESS_EXPR | SyntaxKind::SAFE_ACCESS_EXPR => {
                    let (r_arg, r_text, m_name) = split_member_access(&node);
                    receiver = r_arg;
                    receiver_text = r_text;
                    method_name = m_name;
                }
                SyntaxKind::TYPE_ARGUMENT_LIST | SyntaxKind::LAMBDA_EXPR => {}
                _ => {
                    method_name = node.text().to_string().trim().to_string();
                }
            },
            NodeOrToken::Token(tok) if in_parens => match tok.kind() {
                SyntaxKind::R_PAREN => in_parens = false,
                _ => {
                    if let Some(arg) = token_to_call_arg(&tok) {
                        args.push(arg);
                    }
                }
            },
            NodeOrToken::Node(node) if in_parens => {
                args.push(CallArg::Node(node));
            }
            _ => {}
        }
    }

    ParsedKotlinCall {
        receiver,
        receiver_text,
        method_name,
        args,
    }
}

fn split_member_access(node: &SyntaxNode) -> (Option<CallArg>, Option<String>, String) {
    // Collect tokens/nodes before the last DOT/SAFE_CALL as receiver, and the last ident as member name.
    let mut last_dot_idx = None;
    let elements: Vec<_> = node.children_with_tokens().collect();
    for (idx, el) in elements.iter().enumerate() {
        if let NodeOrToken::Token(tok) = el {
            if matches!(tok.kind(), SyntaxKind::DOT | SyntaxKind::SAFE_CALL) {
                last_dot_idx = Some(idx);
            }
        }
    }
    let Some(dot_idx) = last_dot_idx else {
        return (None, None, node.text().to_string().trim().to_string());
    };

    let member = elements[dot_idx + 1..]
        .iter()
        .find_map(|el| match el {
            NodeOrToken::Token(t)
                if matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT) =>
            {
                Some(unquote_ident(t.text()).to_string())
            }
            _ => None,
        })
        .unwrap_or_default();

    let mut recv_text = String::new();
    let mut recv_arg = None;
    for el in &elements[..dot_idx] {
        match el {
            NodeOrToken::Node(n) => {
                recv_text.push_str(&n.text().to_string());
                recv_arg = Some(CallArg::Node(n.clone()));
            }
            NodeOrToken::Token(t) => {
                if !t.kind().is_trivia() {
                    recv_text.push_str(t.text());
                }
                if matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT) {
                    recv_arg = Some(CallArg::Ident(unquote_ident(t.text()).to_string()));
                } else if t.kind().is_string_literal() {
                    recv_arg = Some(CallArg::StringLit(t.text().to_string(), t.text_range()));
                }
            }
        }
    }

    let recv_trimmed = recv_text.trim().to_string();
    let recv_opt = (!recv_trimmed.is_empty()).then_some(recv_trimmed);
    (recv_arg, recv_opt, member)
}

fn lambda_param_names(lambda: &SyntaxNode) -> Vec<String> {
    let Some(params) = lambda
        .children()
        .find(|c| c.kind() == SyntaxKind::LAMBDA_PARAMETERS)
    else {
        return Vec::new();
    };
    params
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
        .map(|t| unquote_ident(t.text()).to_string())
        .collect()
}

fn leading_ident(node: &SyntaxNode) -> Option<String> {
    node.children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
        .map(|t| unquote_ident(t.text()).to_string())
}

fn trailing_ident(node: &SyntaxNode) -> Option<String> {
    node.children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT))
        .last()
        .map(|t| unquote_ident(t.text()).to_string())
}

fn extract_simple_type_name(raw: &str) -> String {
    let no_null = raw.trim().trim_end_matches('?');
    let no_generics = no_null.split('<').next().unwrap_or(no_null).trim();
    no_generics
        .rsplit('.')
        .next()
        .unwrap_or(no_generics)
        .to_string()
}

fn infer_expr_type(expr: &SyntaxNode) -> Option<String> {
    if expr.kind() != SyntaxKind::CALL_EXPR {
        return None;
    }
    let parsed = parse_kotlin_call(expr);
    if parsed.receiver.is_none()
        && parsed
            .method_name
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
    {
        return Some(parsed.method_name);
    }
    match parsed.method_name.as_str() {
        "createStatement" => Some("Statement".to_string()),
        "prepareStatement" => Some("PreparedStatement".to_string()),
        "getRuntime" => Some("Runtime".to_string()),
        "getWriter" => Some("PrintWriter".to_string()),
        _ => None,
    }
}

fn extract_plain_string_literal(node: &SyntaxNode) -> Option<String> {
    let tok: SyntaxToken = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .find(|t| t.kind().is_string_literal())?;
    let text = tok.text();
    let inner = if text.starts_with("\"\"\"") {
        text.strip_prefix("\"\"\"")?.strip_suffix("\"\"\"")?
    } else {
        text.strip_prefix('"')?.strip_suffix('"')?
    };
    Some(inner.to_string())
}

fn first_string_arg(args: &[CallArg]) -> Option<String> {
    let first = args.first()?;
    match first {
        CallArg::StringLit(text, _) => {
            let inner = text
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(text);
            Some(inner.to_string())
        }
        CallArg::Node(node) => extract_plain_string_literal(node),
        CallArg::Ident(_) | CallArg::IntLit(_) | CallArg::BoolLit(_) => None,
    }
}

fn arg_text(arg: &CallArg) -> String {
    match arg {
        CallArg::Node(n) => n.text().to_string(),
        CallArg::Ident(s) | CallArg::StringLit(s, _) => s.clone(),
        CallArg::IntLit(i) => i.to_string(),
        CallArg::BoolLit(b) => b.to_string(),
    }
}

fn is_likely_hardcoded_secret(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.len() < 6 || trimmed.contains('$') || trimmed.starts_with("http") {
        return false;
    }
    let lower = trimmed.to_lowercase();
    let placeholder_tokens = [
        "changeme",
        "example",
        "placeholder",
        "your_",
        "your-",
        "dummy",
        "sample",
        "test",
        "todo",
        "xxxx",
        "****",
    ];
    !placeholder_tokens.iter().any(|p| lower.contains(p))
}

fn is_ktor_subscript_source(text: &str) -> bool {
    let normalized = text.replace([' ', '\n', '\r', '\t'], "");
    normalized.contains("parameters[")
        || normalized.contains("queryParameters[")
        || normalized.contains("headers[")
        || normalized.contains("cookies[")
        || normalized.contains("request.headers[")
}

fn is_kotlin_property_source(text: &str) -> bool {
    let normalized = text.replace([' ', '\n', '\r', '\t'], "");
    normalized.ends_with(".queryString")
        || normalized.ends_with(".pathInfo")
        || normalized.ends_with(".requestURI")
        || normalized.ends_with(".request.uri")
}

fn classify_kotlin_source(
    recv_text: Option<&str>,
    recv_type: Option<&str>,
    method: &str,
) -> Option<SourceKind> {
    if matches!(method, "readLine" | "readln" | "readlnOrNull") && recv_text.is_none() {
        return Some(SourceKind::CommandLine);
    }
    let recv = recv_type.or(recv_text).unwrap_or("");
    // Ktor `call.receive()`, `call.receiveText()`, `call.receiveParameters()`
    if (recv == "call"
        || recv.ends_with("ApplicationCall")
        || recv.rsplit('.').next() == Some("call"))
        && matches!(
            method,
            "receive" | "receiveText" | "receiveParameters" | "receiveStream" | "receiveChannel"
        )
    {
        return Some(SourceKind::HttpRequest);
    }
    // Ktor `call.parameters.get("id")` / `queryParameters.get("id")`
    if (recv.ends_with("parameters")
        || recv.ends_with("queryParameters")
        || recv.ends_with("headers")
        || recv.ends_with("cookies"))
        && matches!(method, "get" | "getAll" | "getOrFail")
    {
        return Some(SourceKind::HttpRequest);
    }
    None
}

fn is_kotlin_safe_conversion(recv_text: Option<&str>, method: &str) -> bool {
    if matches!(
        method,
        "toInt"
            | "toIntOrNull"
            | "toLong"
            | "toLongOrNull"
            | "toShort"
            | "toShortOrNull"
            | "toByte"
            | "toByteOrNull"
            | "toDouble"
            | "toDoubleOrNull"
            | "toFloat"
            | "toFloatOrNull"
            | "toBoolean"
            | "toBooleanStrict"
            | "toBooleanStrictOrNull"
            | "toBigDecimal"
            | "toBigDecimalOrNull"
            | "toBigInteger"
            | "toBigIntegerOrNull"
    ) {
        return true;
    }
    if let Some(recv) = recv_text {
        let simple = recv.rsplit('.').next().unwrap_or(recv);
        if matches!(
            (simple, method),
            (
                "Integer" | "Long" | "Short" | "Byte" | "Double" | "Float" | "Boolean",
                "parseInt"
                    | "parseLong"
                    | "parseShort"
                    | "parseByte"
                    | "parseDouble"
                    | "parseFloat"
                    | "parseBoolean"
                    | "valueOf"
            ) | ("UUID", "fromString")
        ) {
            return true;
        }
    }
    false
}

fn classify_kotlin_specific_sink(
    recv_text: Option<&str>,
    recv_type: Option<&str>,
    method: &str,
    args: &[CallArg],
    in_rest_controller: bool,
) -> Option<(VulnType, Vec<usize>, bool)> {
    // Kotlin constructor calls (no `new` keyword): `File(path)`, `ProcessBuilder(cmd)`, `URL(url)`
    if recv_text.is_none() {
        return match method {
            "File" | "FileInputStream" | "FileOutputStream" | "FileReader" | "FileWriter" => {
                Some((VulnType::PathTraversal, vec![0, 1], false))
            }
            "ProcessBuilder" => Some((VulnType::CommandInjection, vec![0, 1, 2, 3], false)),
            "URL" | "URI" => Some((VulnType::Ssrf, vec![0], false)),
            _ => None,
        };
    }

    let recv = recv_type.or(recv_text).unwrap_or("");
    let simple_recv = recv.rsplit('.').next().unwrap_or(recv);

    // Ktor sinks: `call.respondRedirect(url)`, `call.respondText(html, ContentType.Text.Html)`
    if simple_recv == "call" || simple_recv == "ApplicationCall" {
        if method == "respondRedirect" {
            return Some((VulnType::OpenRedirect, vec![0], false));
        }
        if matches!(method, "respondText" | "respondHtml") && !in_rest_controller {
            let is_html = method == "respondHtml"
                || args
                    .iter()
                    .skip(1)
                    .any(|a| arg_text(a).to_lowercase().contains("html"));
            if is_html {
                return Some((VulnType::Xss, vec![0], false));
            }
        }
    }

    // Ktor HttpClient SSRF: `httpClient.get(url)`, `client.post(url)`
    if simple_recv.to_lowercase().contains("httpclient")
        && matches!(method, "get" | "post" | "put" | "delete" | "request")
    {
        return Some((VulnType::Ssrf, vec![0], false));
    }

    // Kotlin Exposed raw SQL: `TransactionManager.current().exec(sql)` or `exec(sql)`
    if (simple_recv.contains("Transaction") || recv.contains("TransactionManager"))
        && method == "exec"
    {
        return Some((VulnType::SqlInjection, vec![0], false));
    }

    // Runtime.getRuntime().exec(cmd) (where receiver expression text ends with `getRuntime()`)
    if (recv.contains("Runtime") || recv.ends_with("getRuntime()")) && method == "exec" {
        return Some((VulnType::CommandInjection, vec![0], false));
    }

    // Files / Paths / Path stdlib
    if matches!(simple_recv, "Paths" | "Path") && matches!(method, "get" | "of" | "resolve") {
        return Some((VulnType::PathTraversal, vec![0, 1], false));
    }

    None
}
