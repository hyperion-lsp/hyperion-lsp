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
    scanner.finalize_findings(&mut findings, source);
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
    /// Class/file-level property declared types.
    property_types: HashMap<String, String>,
}

#[derive(Clone, Default)]
struct LocalEnv {
    tainted: HashMap<String, TaintState>,
    var_types: HashMap<String, String>,
    prepared_statements: HashSet<String>,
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

        // Collect class/top-level property types and run pattern checks on declarations.
        let mut properties = Vec::new();
        collect_nodes_of_kind(root, SyntaxKind::PROPERTY_DECL, &mut properties);
        for prop in &properties {
            if let Some((name, Some(ty))) = property_name_and_type(prop) {
                self.property_types.insert(name, ty);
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
            prepared_statements: HashSet::new(),
        }
    }

    fn initial_env_for_function(&self, func: &SyntaxNode) -> LocalEnv {
        let mut env = self.base_env();
        let fn_name = function_name(func);

        for (idx, param) in function_parameters(func).into_iter().enumerate() {
            if let Some(ty) = param.type_name.clone() {
                env.var_types.insert(param.name.clone(), ty);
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
                        self.check_expr_sinks(&sub, env);
                    }
                }
                SyntaxKind::CALL_EXPR => {
                    self.check_expr_sinks(&child, env);
                }
                SyntaxKind::BLOCK
                | SyntaxKind::IF_EXPR
                | SyntaxKind::WHEN_EXPR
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

        let Some(init_expr) = property_initializer(prop) else {
            return;
        };

        // Infer type from constructor/call initializer when not explicitly annotated.
        if !env.var_types.contains_key(&var_name) {
            if let Some(inferred) = infer_expr_type(&init_expr) {
                if inferred == "PreparedStatement" {
                    env.prepared_statements.insert(var_name.clone());
                }
                env.var_types.insert(var_name.clone(), inferred);
            }
        }

        if let Some(edges) = edges {
            if init_expr.kind() == SyntaxKind::CALL_EXPR {
                self.record_intrafile_call_edges(&init_expr, env, edges);
            }
        }
        if report_sinks {
            self.check_expr_sinks(&init_expr, env);
        }

        if let Some(taint) = self.eval_expr_taint(&init_expr, env) {
            let loc = self.node_location(prop);
            let propagated = taint.propagate(
                loc,
                format!("Assigned to `{var_name}`"),
                prop.text().to_string(),
            );
            env.tainted.insert(var_name.clone(), propagated.clone());
            if self.property_types.contains_key(&var_name) {
                self.property_taint.insert(var_name, propagated);
            }
        } else {
            env.tainted.remove(&var_name);
        }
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
        let (lhs_text, is_plus_eq, rhs_node) = split_assignment(node);
        let Some(rhs) = rhs_node else {
            return;
        };
        if let Some(edges) = edges {
            if rhs.kind() == SyntaxKind::CALL_EXPR {
                self.record_intrafile_call_edges(&rhs, env, edges);
            }
        }
        if report_sinks {
            self.check_expr_sinks(&rhs, env);
        }

        let target_var = lhs_text
            .trim()
            .strip_prefix("this.")
            .unwrap_or(lhs_text.trim())
            .to_string();
        if target_var.is_empty() {
            return;
        }

        if let Some(taint) = self.eval_expr_taint(&rhs, env) {
            let loc = self.node_location(node);
            let propagated = taint.propagate(
                loc,
                format!("Assigned to `{target_var}`"),
                node.text().to_string(),
            );
            env.tainted.insert(target_var.clone(), propagated.clone());
            if self.property_types.contains_key(&target_var) || lhs_text.trim().starts_with("this.")
            {
                self.property_taint.insert(target_var, propagated);
            }
        } else if !is_plus_eq {
            env.tainted.remove(&target_var);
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

        if matches!(
            parsed.method_name.as_str(),
            "append" | "add" | "addAll" | "put" | "command"
        ) {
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
        let recv_type = recv_text.and_then(|r| env.var_types.get(r).map(String::as_str));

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

        // 2. Check `SecurityScanner::sink_registry` (includes all Java/Spring/Servlet/Hibernate/JDBC
        //    sinks AND all bytecode-derived JAR transitive sinks from Batch 2A!).
        let sink_pattern = recv_type
            .and_then(|ty| {
                self.scanner
                    .sink_registry
                    .get_sink_pattern(Some(ty), method)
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
            SyntaxKind::IF_EXPR | SyntaxKind::WHEN_EXPR | SyntaxKind::TRY_EXPR => {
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

    fn eval_call_taint(&self, call: &SyntaxNode, env: &LocalEnv) -> Option<TaintState> {
        let parsed = parse_kotlin_call(call);
        let method = parsed.method_name.as_str();
        let recv_text = parsed.receiver_text.as_deref();
        let recv_type = recv_text.and_then(|r| env.var_types.get(r).map(String::as_str));

        // 1. Check Kotlin/Ktor/Servlet taint sources.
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
        if let Some(kind) = self
            .scanner
            .source_registry
            .is_source(recv_type.or(recv_text), method)
        {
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

        // 3. Check `MethodSummaryRegistry` (includes exact bytecode summaries from Batch 2A!).
        if let Some(summary) = self
            .scanner
            .method_summaries
            .get_summary(recv_type.or(recv_text), method)
        {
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

        // 4. Check registered sanitizers (e.g., `HtmlUtils.htmlEscape`, `URLEncoder.encode`, `Pattern.quote`).
        if let Some(sanitized_vulns) = self
            .scanner
            .sanitizer_registry
            .is_sanitizer(recv_type.or(recv_text), method)
        {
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
}

struct ParsedKotlinCall {
    receiver: Option<CallArg>,
    receiver_text: Option<String>,
    method_name: String,
    args: Vec<CallArg>,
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
                SyntaxKind::IDENT | SyntaxKind::BACKTICK_IDENT => {
                    args.push(CallArg::Ident(unquote_ident(tok.text()).to_string()));
                }
                k if k.is_string_literal() => {
                    args.push(CallArg::StringLit(tok.text().to_string(), tok.text_range()));
                }
                _ => {}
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
        CallArg::Ident(_) => None,
    }
}

fn arg_text(arg: &CallArg) -> String {
    match arg {
        CallArg::Node(n) => n.text().to_string(),
        CallArg::Ident(s) | CallArg::StringLit(s, _) => s.clone(),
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
