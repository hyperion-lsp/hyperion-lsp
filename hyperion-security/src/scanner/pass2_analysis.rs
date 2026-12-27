// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Pass 2 analysis methods for SecurityVisitor.
//!
//! This module contains the main AST-walking methods used during the second pass
//! of taint analysis: visiting blocks, statements, expressions, local variable
//! declarations, assignments, lambda expressions, and sink/constructor checks.

use crate::finding::{Finding, FlowStep, Location, VulnType};
use crate::taint::{TaintState, TaintTracker};

use hyperion_parser::syntax::{AstNode, MethodCallExpr, SyntaxKind, SyntaxNode};
use tracing::{debug, info};

use super::collection_taint;
use super::method_call_pattern;
use super::sink_detection;
use super::utilities::{
    code_snippet_from_node, confidence_for_taint, first_class_type_arg, is_expr_kind, is_stmt_kind,
    lambda_parameter_names, looks_like_identifier_expr, simple_class_type_name,
};
use super::visitor::SecurityVisitor;

impl SecurityVisitor<'_> {
    pub(super) fn visit_block(&mut self, node: &SyntaxNode) {
        for child in node.children() {
            self.visit_stmt(&child);
        }
    }

    fn visit_stmt(&mut self, node: &SyntaxNode) {
        match node.kind() {
            SyntaxKind::BLOCK_STMT => {
                self.visit_block(node);
            }
            SyntaxKind::EXPR_STMT => {
                for child in node.children() {
                    self.visit_expr(&child);
                }
            }
            SyntaxKind::LOCAL_VAR_DECL => {
                self.visit_local_var_decl(node);
            }
            SyntaxKind::FOREACH_STMT => {
                self.visit_foreach_stmt(node);
            }
            SyntaxKind::IF_STMT => {
                self.visit_if_stmt(node);
            }
            SyntaxKind::SWITCH_STMT => {
                self.visit_switch_stmt(node);
            }
            SyntaxKind::WHILE_STMT | SyntaxKind::FOR_STMT => {
                for child in node.children() {
                    if is_stmt_kind(child.kind()) {
                        self.visit_stmt(&child);
                    } else if is_expr_kind(child.kind()) {
                        self.visit_expr(&child);
                    }
                }
            }
            SyntaxKind::RETURN_STMT => {
                if self.capture_return_taints.is_some() {
                    let mut ret_taint = self
                        .taint_tracker
                        .check_method_call_pattern_taint_in_children(
                            node,
                            &|n| self.node_location(n),
                            &|n| Self::get_code_snippet(n),
                        );
                    if ret_taint.is_none() {
                        for child in node.children() {
                            if is_expr_kind(child.kind()) {
                                ret_taint = self.taint_tracker.expr_taint(
                                    &child,
                                    &|n| self.node_location(n),
                                    &|n| Self::get_code_snippet(n),
                                );
                                if ret_taint.is_some() {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(ref mut captured) = self.capture_return_taints {
                        captured.push(ret_taint);
                    }
                } else {
                    for child in node.children() {
                        if is_expr_kind(child.kind()) {
                            self.visit_expr(&child);
                        }
                    }
                }
            }
            SyntaxKind::TRY_STMT | SyntaxKind::TRY_WITH_RESOURCES_STMT => {
                for child in node.children() {
                    if child.kind() == SyntaxKind::RESOURCE_SPEC {
                        // Try-with-resources: resource initializers can contain sinks (e.g., JDBC, URL.openStream()).
                        // The parser represents resource declarations as LOCAL_VAR_DECL nodes.
                        for resource in child.children() {
                            if resource.kind() == SyntaxKind::LOCAL_VAR_DECL {
                                self.visit_local_var_decl(&resource);
                            } else if is_expr_kind(resource.kind()) {
                                self.visit_expr(&resource);
                            }
                        }
                    } else if child.kind() == SyntaxKind::BLOCK_STMT
                        || child.kind() == SyntaxKind::CATCH_CLAUSE
                        || child.kind() == SyntaxKind::FINALLY_CLAUSE
                    {
                        self.visit_block(&child);
                    }
                }
            }
            _ => {
                // Visit children recursively
                for child in node.children() {
                    if is_stmt_kind(child.kind()) {
                        self.visit_stmt(&child);
                    } else if is_expr_kind(child.kind()) {
                        self.visit_expr(&child);
                    }
                }
            }
        }
    }

    fn visit_if_stmt(&mut self, node: &SyntaxNode) {
        // Structure: if (cond) thenStmt [else elseStmt]
        let mut cond_expr: Option<SyntaxNode> = None;
        let mut then_stmt: Option<SyntaxNode> = None;
        let mut else_stmt: Option<SyntaxNode> = None;
        let mut seen_else = false;

        for child in node.children_with_tokens() {
            if let Some(tok) = child.as_token() {
                if tok.kind() == SyntaxKind::ELSE_KW {
                    seen_else = true;
                }
            } else if let Some(child_node) = child.as_node() {
                if cond_expr.is_none() && is_expr_kind(child_node.kind()) {
                    cond_expr = Some(child_node.clone());
                } else if !seen_else && then_stmt.is_none() && is_stmt_kind(child_node.kind()) {
                    then_stmt = Some(child_node.clone());
                } else if seen_else && else_stmt.is_none() && is_stmt_kind(child_node.kind()) {
                    else_stmt = Some(child_node.clone());
                }
            }
        }

        if let Some(ref cond) = cond_expr {
            self.visit_expr(cond);
        }

        let const_cond = cond_expr
            .as_ref()
            .and_then(|c| self.taint_tracker.eval_const(c))
            .and_then(|v| v.as_bool());

        match const_cond {
            Some(true) => {
                if let Some(ref then_node) = then_stmt {
                    self.visit_stmt(then_node);
                }
            }
            Some(false) => {
                if let Some(ref else_node) = else_stmt {
                    self.visit_stmt(else_node);
                }
            }
            None => {
                let before = self.taint_tracker.snapshot();
                if let Some(ref then_node) = then_stmt {
                    self.visit_stmt(then_node);
                }
                let after_then = self.taint_tracker.snapshot();
                self.taint_tracker.restore(before);
                if let Some(ref else_node) = else_stmt {
                    self.visit_stmt(else_node);
                }
                self.taint_tracker.join_branch(after_then);
            }
        }
    }

    fn visit_switch_stmt(&mut self, node: &SyntaxNode) {
        use crate::taint::ConstVal;

        fn const_vals_match(a: &ConstVal, b: &ConstVal) -> bool {
            if a == b {
                return true;
            }
            matches!((a.as_int(), b.as_int()), (Some(x), Some(y)) if x == y)
        }

        fn body_terminates(nodes: &[SyntaxNode]) -> bool {
            nodes.iter().any(|n| match n.kind() {
                SyntaxKind::BREAK_STMT
                | SyntaxKind::RETURN_STMT
                | SyntaxKind::THROW_STMT
                | SyntaxKind::CONTINUE_STMT => true,
                SyntaxKind::BLOCK_STMT => {
                    let inner: Vec<SyntaxNode> = n.children().collect();
                    body_terminates(&inner)
                }
                _ => false,
            })
        }

        let mut selector_expr: Option<SyntaxNode> = None;
        let mut clauses: Vec<SyntaxNode> = Vec::new();
        for child in node.children() {
            if selector_expr.is_none() && is_expr_kind(child.kind()) {
                selector_expr = Some(child);
            } else if child.kind() == SyntaxKind::CASE_CLAUSE {
                clauses.push(child);
            }
        }

        if let Some(ref sel) = selector_expr {
            self.visit_expr(sel);
        }

        // Parse each CASE_CLAUSE into (is_default, is_arrow, label_exprs, body_nodes)
        let parsed_clauses: Vec<(bool, bool, Vec<SyntaxNode>, Vec<SyntaxNode>)> = clauses
            .iter()
            .map(|clause| {
                let mut is_default = false;
                let mut is_arrow = false;
                let mut past_sep = false;
                let mut labels = Vec::new();
                let mut body = Vec::new();

                for elem in clause.children_with_tokens() {
                    if let Some(tok) = elem.as_token() {
                        if !past_sep {
                            match tok.kind() {
                                SyntaxKind::DEFAULT_KW => is_default = true,
                                SyntaxKind::COLON => past_sep = true,
                                SyntaxKind::ARROW => {
                                    is_arrow = true;
                                    past_sep = true;
                                }
                                _ => {}
                            }
                        }
                    } else if let Some(n) = elem.as_node() {
                        if past_sep {
                            body.push(n.clone());
                        } else if is_expr_kind(n.kind()) {
                            labels.push(n.clone());
                        }
                    }
                }
                (is_default, is_arrow, labels, body)
            })
            .collect();

        let const_selector = selector_expr
            .as_ref()
            .and_then(|s| self.taint_tracker.eval_const(s));

        if let Some(sel_val) = const_selector {
            // Find exact matching case clause, or fall back to `default`
            let mut matched_idx: Option<usize> = None;
            let mut default_idx: Option<usize> = None;
            for (idx, (is_default, _, labels, _)) in parsed_clauses.iter().enumerate() {
                if *is_default {
                    default_idx = Some(idx);
                }
                for lbl in labels {
                    if let Some(lbl_val) = self.taint_tracker.eval_const(lbl) {
                        if const_vals_match(&sel_val, &lbl_val) {
                            matched_idx = Some(idx);
                            break;
                        }
                    }
                }
                if matched_idx.is_some() {
                    break;
                }
            }

            if let Some(start_idx) = matched_idx.or(default_idx) {
                for (_, is_arrow, _, body) in &parsed_clauses[start_idx..] {
                    for item in body {
                        if is_stmt_kind(item.kind()) {
                            self.visit_stmt(item);
                        } else if is_expr_kind(item.kind()) {
                            self.visit_expr(item);
                        }
                    }
                    if *is_arrow || body_terminates(body) {
                        break;
                    }
                }
            }
            return;
        }

        // Unknown selector: execute each branch from the pre-switch snapshot and join states
        let before = self.taint_tracker.snapshot();
        let mut joined: Option<crate::taint::tracker::TaintSnapshot> = None;
        for (idx, (_, is_arrow, _, body)) in parsed_clauses.iter().enumerate() {
            if body.is_empty() && idx + 1 < parsed_clauses.len() && !*is_arrow {
                continue;
            }
            self.taint_tracker.restore(before.clone());
            for (_, arrow, _, b) in &parsed_clauses[idx..] {
                for item in b {
                    if is_stmt_kind(item.kind()) {
                        self.visit_stmt(item);
                    } else if is_expr_kind(item.kind()) {
                        self.visit_expr(item);
                    }
                }
                if *arrow || body_terminates(b) {
                    break;
                }
            }
            let snap = self.taint_tracker.snapshot();
            match &mut joined {
                Some(acc) => {
                    self.taint_tracker.restore(acc.clone());
                    self.taint_tracker.join_branch(snap);
                    *acc = self.taint_tracker.snapshot();
                }
                None => joined = Some(snap),
            }
        }
        if let Some(final_snap) = joined {
            self.taint_tracker.restore(final_snap);
            // If there was no `default` clause, the switch may also execute no branch at all
            if !parsed_clauses.iter().any(|(is_default, ..)| *is_default) {
                self.taint_tracker.join_branch(before);
            }
        }
    }

    fn visit_foreach_stmt(&mut self, node: &SyntaxNode) {
        // Structure: for ([Annotations] [final] Type var : iterable) body
        let mut seen_colon = false;
        let mut seen_rparen = false;
        let mut declared_type: Option<String> = None;
        let mut loop_var: Option<String> = None;
        let mut iterable_expr: Option<SyntaxNode> = None;
        let mut body_nodes: Vec<SyntaxNode> = Vec::new();

        for child in node.children_with_tokens() {
            if let Some(tok) = child.as_token() {
                if !seen_colon {
                    if tok.kind() == SyntaxKind::COLON {
                        seen_colon = true;
                    } else if tok.kind() == SyntaxKind::IDENT || tok.kind() == SyntaxKind::TO_KW {
                        loop_var = Some(tok.text().to_string());
                    }
                } else if !seen_rparen && tok.kind() == SyntaxKind::R_PAREN {
                    seen_rparen = true;
                }
            } else if let Some(child_node) = child.as_node() {
                if !seen_colon {
                    if child_node.kind() == SyntaxKind::CLASS_TYPE && declared_type.is_none() {
                        declared_type = simple_class_type_name(child_node);
                    }
                } else if !seen_rparen {
                    if iterable_expr.is_none() && is_expr_kind(child_node.kind()) {
                        iterable_expr = Some(child_node.clone());
                    }
                } else {
                    body_nodes.push(child_node.clone());
                }
            }
        }

        if let Some(ref iter_node) = iterable_expr {
            self.visit_expr(iter_node);
        }

        if let Some(var_name) = loop_var {
            self.current_locals.insert(var_name.clone());
            if let Some(ty) = declared_type.filter(|t| t != "var") {
                self.taint_tracker.set_var_type(var_name.clone(), ty);
            }
            if let Some(ref iter_node) = iterable_expr {
                let iter_taint =
                    self.taint_tracker
                        .expr_taint(iter_node, &|n| self.node_location(n), &|n| {
                            Self::get_code_snippet(n)
                        });
                if let Some(taint_state) = iter_taint {
                    let location = self.node_location(node);
                    let code = Self::get_code_snippet(node);
                    let propagated = taint_state.propagate(
                        location,
                        format!("Loop variable '{var_name}' from tainted iterable"),
                        code,
                    );
                    self.taint_tracker.mark_tainted(var_name, propagated);
                } else {
                    self.taint_tracker.mark_clean(&var_name);
                }
            }
        }

        for body in body_nodes {
            if is_stmt_kind(body.kind()) {
                self.visit_stmt(&body);
            } else if is_expr_kind(body.kind()) {
                self.visit_expr(&body);
            }
        }
    }

    fn visit_local_var_decl(&mut self, node: &SyntaxNode) {
        // Track if the initializer is tainted
        // The structure for `String id = request.getParameter("id");` is:
        //   LOCAL_VAR_DECL
        //     CLASS_TYPE (String)
        //     IDENT (id)          <- var name
        //     EQ
        //     NAME_EXPR (request) <- receiver
        //     DOT
        //     IDENT (getParameter) <- method name
        //     METHOD_CALL_EXPR    <- just the args
        //     SEMICOLON

        let mut var_name: Option<String> = None;
        let mut is_array_type = false;
        let mut declared_type: Option<String> = None;
        let mut declared_type_arg: Option<String> = None;

        // Collect children in order
        let children: Vec<_> = node.children_with_tokens().collect();

        // Find variable name (first IDENT or keyword-as-identifier after type)
        let mut past_type = false;
        for child in &children {
            if let Some(node) = child.as_node() {
                if node.kind() == SyntaxKind::VAR_TYPE {
                    past_type = true;
                    if declared_type.is_none() {
                        declared_type = Some("var".to_string());
                    }
                }
                if node.kind() == SyntaxKind::CLASS_TYPE
                    || node.kind() == SyntaxKind::PRIMITIVE_TYPE
                {
                    past_type = true;
                    if declared_type.is_none() && node.kind() == SyntaxKind::CLASS_TYPE {
                        declared_type = simple_class_type_name(node);
                        declared_type_arg = first_class_type_arg(node);
                    } else if declared_type.is_none() && node.kind() == SyntaxKind::PRIMITIVE_TYPE {
                        declared_type = node
                            .children_with_tokens()
                            .filter_map(rowan::NodeOrToken::into_token)
                            .find(|t| !t.kind().is_trivia())
                            .map(|t| t.text().to_string());
                    }
                }
                // Check if this is an array type (has DIMS node or [] in the type)
                if node.kind() == SyntaxKind::ARRAY_TYPE {
                    is_array_type = true;
                    past_type = true;
                }
            } else if let Some(token) = child.as_token() {
                // Check for array brackets
                if token.kind() == SyntaxKind::L_BRACKET {
                    is_array_type = true;
                }

                // Accept IDENT or keywords that can be used as identifiers (like "to", "from", etc.)
                // Stop at EQ token
                if token.kind() == SyntaxKind::EQ {
                    break;
                }
                if past_type && var_name.is_none() {
                    // Check if it's an identifier-like token (IDENT or certain keywords)
                    // Note: Some Java keywords can be used as variable names in certain contexts
                    let is_identifier_like =
                        token.kind() == SyntaxKind::IDENT || token.kind() == SyntaxKind::TO_KW;

                    if is_identifier_like {
                        var_name = Some(token.text().to_string());
                    }
                }
            }
        }

        if let Some(ref name) = var_name {
            self.current_locals.insert(name.clone());
        }

        // Check if the initialization expression is tainted
        // We need to look for method call patterns in the siblings
        let mut initializer_tainted: Option<TaintState> = self
            .taint_tracker
            .check_method_call_pattern_taint_in_children(node, &|n| self.node_location(n), &|n| {
                Self::get_code_snippet(n)
            });
        let mut is_prepared_statement = false;
        let mut is_numeric_conversion = false;
        let mut initializer_type_hint: Option<String> = None;
        let mut initializer_type_arg_hint: Option<String> = None;

        // Also check individual expression nodes
        for child in node.children() {
            if is_expr_kind(child.kind()) {
                if initializer_type_hint.is_none() {
                    if let Some(inferred) = self.taint_tracker.infer_expr_return_type(&child) {
                        initializer_type_hint = Some(inferred.raw_type);
                        if initializer_type_arg_hint.is_none() {
                            initializer_type_arg_hint = inferred.type_arg;
                        }
                    }
                }
                // Check if this creates a PreparedStatement
                if let Some(method_call) = MethodCallExpr::cast(child.clone()) {
                    if initializer_type_hint.is_none() {
                        if let Some(receiver_name) = Self::method_call_receiver_name(&method_call) {
                            if let Some(method_name) =
                                method_call.name().map(|t| t.text().to_string())
                            {
                                if matches!(
                                    method_name.as_str(),
                                    "newInstance" | "builder" | "create"
                                ) {
                                    initializer_type_hint = Some(receiver_name);
                                }
                            }
                        }
                    }
                    if self.type_analyzer.creates_prepared_statement(&method_call) {
                        is_prepared_statement = true;
                    } else if self.type_analyzer.is_sql_safe_type(&child) {
                        // Numeric conversions are safe - don't taint the variable
                        // This handles: int id = Integer.parseInt(tainted);
                        is_numeric_conversion = true;
                        initializer_tainted = None;
                    } else if let Some(taint) =
                        self.taint_tracker
                            .expr_taint(&child, &|n| self.node_location(n), &|n| {
                                Self::get_code_snippet(n)
                            })
                    {
                        initializer_tainted = Some(taint);
                    }
                } else if let Some(taint) =
                    self.taint_tracker
                        .expr_taint(&child, &|n| self.node_location(n), &|n| {
                            Self::get_code_snippet(n)
                        })
                {
                    initializer_tainted = Some(taint);
                } else if initializer_type_hint.is_none() && child.kind() == SyntaxKind::NEW_EXPR {
                    initializer_type_hint = Self::new_expr_class_name(&child);
                }
                self.visit_expr(&child);
            }
        }

        // JDBC: infer `var ps = conn.prepareStatement(...)` return type and propagate SQL-template taint.
        if initializer_type_hint.is_none() {
            if let Some(ty) = self.jdbc_prepare_return_type_in_node(node) {
                initializer_type_hint = Some(ty);
                is_prepared_statement = true;
            }
        }

        // Infer type from common factory method names when type is `var`
        // e.g., var con = getConnection(); -> Connection
        if initializer_type_hint.is_none() {
            if let Some(ty) = Self::infer_type_from_method_name_in_node(node) {
                initializer_type_hint = Some(ty);
            }
        }

        if let Some(sql_template_taint) = self.tainted_sql_template_from_jdbc_prepare_call(node) {
            initializer_tainted = Some(sql_template_taint);
        }

        // Also check for static method calls like Integer.parseInt() in siblings
        // For patterns like: int id = Integer.parseInt(tainted);
        // The structure is: CLASS_TYPE IDENT EQ NAME_EXPR DOT IDENT METHOD_CALL_EXPR
        if !is_numeric_conversion
            && initializer_tainted.is_none()
            && TaintTracker::is_numeric_type_conversion_in_siblings(node)
        {
            // Numeric conversion sanitizes the taint - no action needed
        }

        if let Some(name) = var_name {
            let inferred_type = declared_type
                .filter(|t| t != "var")
                .or(initializer_type_hint);
            if let Some(type_name) = inferred_type {
                self.taint_tracker.set_var_type(name.clone(), type_name);
            }
            if let Some(type_arg) = declared_type_arg.or(initializer_type_arg_hint) {
                self.taint_tracker.set_var_type_arg(name.clone(), type_arg);
            }
            if is_prepared_statement {
                #[cfg(test)]
                eprintln!("Marking {} as PreparedStatement", name);
                self.taint_tracker.mark_prepared_statement(name.clone());
            }

            // Find the initializer expression (the first expression after `=`)
            let init_expr: Option<SyntaxNode> = {
                let mut seen_eq = false;
                let mut found = None;
                for elem in node.children_with_tokens() {
                    if let Some(tok) = elem.as_token() {
                        if tok.kind() == SyntaxKind::EQ {
                            seen_eq = true;
                        }
                    } else if seen_eq {
                        if let Some(n) = elem.as_node() {
                            if is_expr_kind(n.kind()) {
                                found = Some(n.clone());
                                break;
                            }
                        }
                    }
                }
                found
            };

            // Precise element-level array initializer: `T[] arr = { e0, e1, ... }` or `new T[] { ... }`
            let array_init_node: Option<SyntaxNode> = init_expr.as_ref().and_then(|e| {
                if e.kind() == SyntaxKind::ARRAY_INIT_EXPR {
                    Some(e.clone())
                } else if e.kind() == SyntaxKind::NEW_EXPR {
                    e.children()
                        .find(|c| c.kind() == SyntaxKind::ARRAY_INIT_EXPR)
                } else {
                    None
                }
            });

            if is_array_type {
                if let Some(arr_init) = array_init_node {
                    let elem_taints: Vec<Option<TaintState>> = arr_init
                        .children()
                        .filter(|c| is_expr_kind(c.kind()))
                        .map(|elem| {
                            self.taint_tracker
                                .expr_taint(&elem, &|n| self.node_location(n), &|n| {
                                    Self::get_code_snippet(n)
                                })
                                .map(|t| {
                                    let location = self.node_location(node);
                                    let code = Self::get_code_snippet(node);
                                    t.propagate(
                                        location,
                                        format!(
                                            "Array '{name}' element initialized with tainted data"
                                        ),
                                        code,
                                    )
                                })
                        })
                        .collect();
                    self.taint_tracker.init_precise_array(&name, elem_taints);
                } else if let Some(taint_state) = initializer_tainted {
                    let location = self.node_location(node);
                    let code = Self::get_code_snippet(node);
                    let propagated = taint_state.propagate(
                        location,
                        format!("Array '{name}' initialized with tainted data"),
                        code,
                    );
                    self.taint_tracker
                        .mark_whole_array_tainted(&name, propagated);
                }
            } else if let Some(taint_state) = initializer_tainted {
                #[cfg(test)]
                eprintln!("Marking {} as tainted (array: {})", name, is_array_type);

                let location = self.node_location(node);
                let code = Self::get_code_snippet(node);
                let propagated =
                    taint_state.propagate(location, format!("Assigned to variable '{name}'"), code);
                self.taint_tracker.mark_tainted(name, propagated);
            } else if let Some(ref expr) = init_expr {
                // Clean initializer: initialize precise list/map tracking or record constant value
                if expr.kind() == SyntaxKind::NEW_EXPR {
                    if let Some(cls) = Self::new_expr_class_name(expr) {
                        if matches!(cls.as_str(), "ArrayList" | "LinkedList" | "Vector") {
                            self.taint_tracker.init_precise_list(&name);
                        } else if matches!(
                            cls.as_str(),
                            "HashMap"
                                | "LinkedHashMap"
                                | "TreeMap"
                                | "ConcurrentHashMap"
                                | "Hashtable"
                                | "Properties"
                        ) {
                            self.taint_tracker.init_precise_map(&name);
                        }
                    }
                }
                if let Some(const_val) = self.taint_tracker.eval_const(expr) {
                    self.taint_tracker.set_const_var(name, const_val);
                } else {
                    self.taint_tracker.clear_const_var(&name);
                }
            }
        }
    }

    /// Check a single `METHOD_CALL_EXPR` for collection mutation tracking and sink findings.
    fn check_single_method_call(&mut self, call_node: &SyntaxNode) {
        let Some(pattern) = method_call_pattern::extract_from_nested(call_node) else {
            return;
        };
        #[cfg(test)]
        eprintln!(
            "Checking sink pattern: {:?}.{}",
            pattern.receiver_name, pattern.method_name
        );

        let context_node = call_node.parent().unwrap_or_else(|| call_node.clone());

        // Handle collection mutation tracking (not sinks, just taint propagation)
        if self.handle_collection_mutation(&pattern, &context_node) {
            return;
        }

        if self.capture_return_taints.is_some() {
            return;
        }

        // Skip utility method calls that aren't sinks
        if Self::should_skip_method_call(&pattern) {
            return;
        }

        // Try to find a sink pattern for this method call
        let Some(sink_pattern) = sink_detection::find_sink_pattern(
            &pattern,
            &self.scanner.sink_registry,
            &self.taint_tracker,
        ) else {
            self.check_semantic_param_sinks(&pattern);
            return; // Not a direct built-in sink
        };

        let vuln_type = sink_pattern.vuln_type;
        debug!(
            receiver = ?pattern.receiver_name,
            method = %pattern.method_name,
            vuln_type = ?vuln_type,
            "Detected sink"
        );

        #[cfg(test)]
        eprintln!("  -> This is a sink for {:?}", vuln_type);

        // Check if we should skip this sink based on context
        if sink_detection::should_skip_sink(
            &pattern,
            sink_pattern,
            self.type_analyzer,
            &self.taint_tracker,
            &|n| Self::find_containing_method(n),
            &|r| self.is_file_output_context(r),
            &self.file,
        ) {
            return;
        }

        // Collect tainted arguments
        let (tainted_args, taint_state_opt, arg_list_node) =
            sink_detection::collect_tainted_arguments(
                pattern.call_node,
                vuln_type,
                &self.taint_tracker,
                &is_expr_kind,
                &Self::is_exception_logging_argument,
                &|n| self.node_location(n),
                &|n| Self::get_code_snippet(n),
            );
        // Check receiver taint if needed
        let receiver_taint = sink_detection::check_receiver_taint(
            sink_pattern,
            pattern.receiver_node.as_ref(),
            &self.taint_tracker,
            &|n| self.node_location(n),
            &|n| Self::get_code_snippet(n),
        );

        // Only create a finding if we have tainted data
        if tainted_args.is_empty() && receiver_taint.is_none() {
            return;
        }

        // Cross-file Thymeleaf & FreeMarker template correlation for Spring MVC model XSS sinks:
        // suppress false positives when workspace templates only render via auto-escaping
        // directives (`th:text`, `[[${...}]]`, `.ftlh`), and enrich with exact template sink
        // location when rendered unescaped (`th:utext`, `[(${...})]`, `?no_esc`).
        let mut confirmed_template_sink: Option<crate::template_context::UnescapedTemplateSink> =
            None;
        if vuln_type == VulnType::Xss
            && matches!(
                pattern.method_name.as_str(),
                "addAttribute" | "addObject" | "put"
            )
        {
            if let Ok(templates) = self.scanner.workspace_templates.read() {
                if !templates.is_empty() {
                    let attr_name = crate::template_context::extract_java_model_attribute_name(
                        pattern.call_node,
                    );
                    let method_views = Self::find_containing_method(pattern.call_node)
                        .map(|m| crate::template_context::extract_java_returned_views(&m))
                        .unwrap_or_default();
                    let class_views = Self::find_containing_class(pattern.call_node)
                        .map(|c| crate::template_context::extract_java_returned_views(&c))
                        .unwrap_or_default();

                    match templates.evaluate_model_xss(
                        attr_name.as_deref(),
                        &method_views,
                        &class_views,
                    ) {
                        crate::template_context::TemplateXssVerdict::AutoEscapedSafe => {
                            debug!(
                                attr = ?attr_name,
                                method_views = ?method_views,
                                "Suppressing Spring MVC model XSS: workspace template(s) auto-escape"
                            );
                            return;
                        }
                        crate::template_context::TemplateXssVerdict::UnescapedSink(hit) => {
                            confirmed_template_sink = Some(hit);
                        }
                        crate::template_context::TemplateXssVerdict::NoTemplatesIndexed => {}
                    }
                }
            }
        }

        info!(
            receiver = ?pattern.receiver_name,
            method = %pattern.method_name,
            vuln_type = ?vuln_type,
            tainted_args = ?tainted_args,
            "Found vulnerability: tainted data flows to sink"
        );

        // Create the finding
        let sink_context = sink_detection::SinkContext {
            tainted_args,
            taint_state: taint_state_opt,
            receiver_taint,
            arg_list_node,
        };

        let mut finding = sink_detection::create_sink_finding(
            &pattern,
            sink_pattern,
            &sink_context,
            self.scanner.logging_safety(),
            &|args, tainted| Self::is_parameterized_log_with_id_args(args, tainted),
            &|n| self.node_location(n),
            &|n| Self::get_code_snippet(n),
        );

        if let Some(hit) = confirmed_template_sink {
            let tpl_name = hit
                .template_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("template");
            finding.message = format!(
                "{} (rendered unescaped via {} in {}:{})",
                finding.message, hit.directive, tpl_name, hit.line
            );
            let tpl_loc = Location {
                file: hit.template_path,
                line: hit.line,
                column: 1,
                end_line: hit.line,
                end_column: 1,
            };
            finding.dataflow.push(FlowStep {
                location: tpl_loc.clone(),
                description: format!("Unescaped template sink ({})", hit.directive),
                code_snippet: hit.snippet,
            });
            finding.sink_location = Some(tpl_loc);
            finding.confidence = finding.confidence.max(0.95);
        }

        self.findings.push(finding);
    }

    fn find_containing_class(node: &SyntaxNode) -> Option<SyntaxNode> {
        node.ancestors().find(|a| {
            matches!(
                a.kind(),
                SyntaxKind::CLASS_DECL | SyntaxKind::INTERFACE_DECL | SyntaxKind::ENUM_DECL
            )
        })
    }

    /// Check cross-file, polymorphic Spring DI, and cross-language (Java -> Kotlin)
    /// parameter-to-sink summaries from the workspace semantic index.
    fn check_semantic_param_sinks(&mut self, pattern: &method_call_pattern::MethodCallPattern) {
        let sem = self.scanner.semantic_index();
        if sem.is_empty() {
            return;
        }

        // Skip unqualified / `this` calls (handled by Pass 1.5 intra-class interprocedural analysis).
        let Some(ref recv_name) = pattern.receiver_name else {
            return;
        };
        if recv_name == "this" {
            return;
        }

        let recv_type: Option<String> = self
            .taint_tracker
            .get_var_type(recv_name)
            .map(ToString::to_string)
            .or_else(|| {
                pattern
                    .receiver_node
                    .as_ref()
                    .and_then(|n| self.taint_tracker.infer_expr_return_type(n))
                    .map(|info| info.raw_type)
            })
            .or_else(|| {
                if recv_name.chars().next().is_some_and(char::is_uppercase) {
                    Some(recv_name.clone())
                } else {
                    None
                }
            });
        let Some(recv_type) = recv_type else {
            return;
        };

        // Avoid duplicating intra-class calls already traced by Pass 1.5.
        if self.taint_tracker.current_class() == Some(recv_type.as_str()) {
            return;
        }

        let qualifier = self.taint_tracker.get_var_qualifier(recv_name);
        let param_sinks = sem.param_sinks_for(&recv_type, &pattern.method_name, qualifier);
        if param_sinks.is_empty() {
            return;
        }

        let args: Vec<SyntaxNode> = pattern
            .call_node
            .children()
            .find(|c| c.kind() == SyntaxKind::ARG_LIST)
            .map(|al| al.children().filter(|c| is_expr_kind(c.kind())).collect())
            .unwrap_or_default();

        let mut emitted: std::collections::HashSet<(VulnType, String, String)> =
            std::collections::HashSet::new();
        for ps in param_sinks {
            if !self.scanner.config.interprocedural && ps.sink_location.file != self.file {
                continue;
            }
            let Some(arg_node) = args.get(ps.param_index) else {
                continue;
            };
            let Some(taint) =
                self.taint_tracker
                    .expr_taint(arg_node, &|n| self.node_location(n), &|n| {
                        Self::get_code_snippet(n)
                    })
            else {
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

            let call_loc = self.node_location(pattern.call_node);
            let call_snippet = Self::get_code_snippet(pattern.call_node);
            let sink_file = ps
                .sink_location
                .file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?");
            let message = format!(
                "Potential {} via call to {}.{}() -> {}.{}() (argument {} reaches sink at {}:{})",
                ps.vuln_type.description(),
                recv_name,
                pattern.method_name,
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
            .with_rule_id(format!("semantic-taint:{}", ps.vuln_type.as_str()));
            if let Some(path) = taint.path() {
                finding.dataflow = path
                    .iter()
                    .map(super::super::taint::state::FlowStep::to_finding_step)
                    .collect();
            }
            finding.dataflow.push(FlowStep {
                location: call_loc,
                description: format!(
                    "Passed tainted argument {} into {}.{}()",
                    ps.param_index, ps.callee_class, ps.callee_method
                ),
                code_snippet: call_snippet,
            });
            finding.dataflow.push(FlowStep {
                location: ps.sink_location.clone(),
                description: format!(
                    "Reaches {} sink in {}.{}()",
                    ps.vuln_type.description(),
                    ps.callee_class,
                    ps.callee_method
                ),
                code_snippet: ps.sink_snippet,
            });
            finding.sink_location = Some(ps.sink_location);
            finding.confidence = confidence_for_taint(&taint);
            finding.set_source_kind(taint.source_kind().map(|kind| format!("{kind:?}")));
            finding.set_sink_kind(Some(format!("{}.{}", ps.callee_class, ps.callee_method)));
            self.findings.push(finding);
        }
    }

    /// Handles collection mutation methods that propagate taint but aren't sinks
    ///
    /// Returns true if the method was handled (and should be skipped for sink detection)
    fn handle_collection_mutation(
        &mut self,
        pattern: &method_call_pattern::MethodCallPattern,
        parent_node: &SyntaxNode,
    ) -> bool {
        let Some(ref receiver_name) = pattern.receiver_name else {
            return false;
        };

        let handled = match pattern.method_name.as_str() {
            "append" => self.track_append_taint(receiver_name, pattern.call_node, parent_node),
            "add" => self.track_add_taint(receiver_name, pattern.call_node, parent_node),
            "set" => self.track_set_taint(receiver_name, pattern.call_node, parent_node),
            "put" | "setProperty" => self.track_put_taint(
                receiver_name,
                pattern.method_name.as_str(),
                pattern.call_node,
                parent_node,
            ),
            "remove" => collection_taint::track_remove_taint(
                receiver_name,
                pattern.call_node,
                &mut self.taint_tracker,
                &is_expr_kind,
            ),
            "clear" => collection_taint::track_clear_taint(receiver_name, &mut self.taint_tracker),
            _ => false,
        };
        handled
    }

    fn track_append_taint(
        &mut self,
        receiver_name: &str,
        call_node: &SyntaxNode,
        parent_node: &SyntaxNode,
    ) -> bool {
        // Extract immutable data before mutable borrow
        let source = self.source;
        let lines = &self.lines;
        let file = &self.file;

        collection_taint::track_append_taint(
            receiver_name,
            call_node,
            parent_node,
            &mut self.taint_tracker,
            &is_expr_kind,
            &|n| lines.location(n, file),
            &|n| code_snippet_from_node(n, source),
        )
    }

    fn track_add_taint(
        &mut self,
        receiver_name: &str,
        call_node: &SyntaxNode,
        parent_node: &SyntaxNode,
    ) -> bool {
        let source = self.source;
        let lines = &self.lines;
        let file = &self.file;

        collection_taint::track_add_taint(
            receiver_name,
            call_node,
            parent_node,
            &mut self.taint_tracker,
            &is_expr_kind,
            &|n| lines.location(n, file),
            &|n| code_snippet_from_node(n, source),
        )
    }

    fn track_set_taint(
        &mut self,
        receiver_name: &str,
        call_node: &SyntaxNode,
        parent_node: &SyntaxNode,
    ) -> bool {
        let source = self.source;
        let lines = &self.lines;
        let file = &self.file;

        collection_taint::track_set_taint(
            receiver_name,
            call_node,
            parent_node,
            &mut self.taint_tracker,
            &is_expr_kind,
            &|n| lines.location(n, file),
            &|n| code_snippet_from_node(n, source),
        )
    }

    fn track_put_taint(
        &mut self,
        receiver_name: &str,
        method_name: &str,
        call_node: &SyntaxNode,
        parent_node: &SyntaxNode,
    ) -> bool {
        let source = self.source;
        let lines = &self.lines;
        let file = &self.file;

        collection_taint::track_put_taint(
            receiver_name,
            method_name,
            call_node,
            parent_node,
            &mut self.taint_tracker,
            &is_expr_kind,
            &|n| lines.location(n, file),
            &|n| code_snippet_from_node(n, source),
        )
    }

    /// Checks if a method call should be skipped (utility methods, etc.)
    fn should_skip_method_call(pattern: &method_call_pattern::MethodCallPattern) -> bool {
        // Skip split() on StringUtils and Splitter - these are utility methods
        if pattern.method_name == "split" {
            if let Some(ref recv_name) = pattern.receiver_name {
                if recv_name.ends_with("StringUtils") || recv_name.ends_with("Splitter") {
                    return true;
                }
            }
        }
        false
    }

    fn new_expr_class_name(node: &SyntaxNode) -> Option<String> {
        if node.kind() != SyntaxKind::NEW_EXPR {
            return None;
        }

        for child in node.children() {
            if child.kind() == SyntaxKind::CLASS_TYPE {
                return simple_class_type_name(&child);
            }
        }

        None
    }

    fn method_call_receiver_name(call: &MethodCallExpr) -> Option<String> {
        call.receiver()
            .and_then(|receiver| Self::receiver_name_from_expr(receiver.syntax()))
    }

    fn receiver_name_from_expr(node: &SyntaxNode) -> Option<String> {
        match node.kind() {
            SyntaxKind::NAME_EXPR => node
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .find(|t| t.kind() == SyntaxKind::IDENT)
                .map(|t| t.text().to_string()),
            SyntaxKind::FIELD_ACCESS_EXPR => node
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .filter(|t| t.kind() == SyntaxKind::IDENT)
                .last()
                .map(|t| t.text().to_string()),
            _ => None,
        }
    }

    fn visit_expr(&mut self, node: &SyntaxNode) {
        match node.kind() {
            SyntaxKind::METHOD_CALL_EXPR => {
                self.check_method_call(node);
            }
            SyntaxKind::NEW_EXPR => {
                self.check_constructor_call(node);
            }
            SyntaxKind::ASSIGNMENT_EXPR => {
                self.visit_assignment(node);
            }
            SyntaxKind::BINARY_EXPR => {
                // Check for string concatenation that might flow to sinks
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        self.visit_expr(&child);
                    }
                }
            }
            SyntaxKind::LAMBDA_EXPR => {
                // Lambda expression: x -> expr or (x, y) -> expr
                // Phase 4.2: Visit lambda body for potential sinks
                self.visit_lambda_expr(node);
            }
            SyntaxKind::METHOD_REF_EXPR => {
                // Method references don't have bodies to visit, but they may appear as arguments
                // The taint tracking is handled in TaintTracker::expr_taint
            }
            _ => {
                // Visit children
                for child in node.children() {
                    if is_expr_kind(child.kind()) {
                        self.visit_expr(&child);
                    }
                }
            }
        }
    }

    fn is_parameterized_log_with_id_args(arg_list: &SyntaxNode, tainted_args: &[usize]) -> bool {
        if tainted_args.is_empty() {
            return false;
        }

        let args: Vec<SyntaxNode> = arg_list
            .children()
            .filter(|child| is_expr_kind(child.kind()))
            .collect();

        let first = match args.first() {
            Some(node) => node,
            None => return false,
        };

        if first.kind() != SyntaxKind::LITERAL_EXPR {
            return false;
        }

        let first_text = first.text().to_string();
        if !first_text.contains("{}") {
            return false;
        }

        for idx in tainted_args {
            let Some(arg) = args.get(*idx) else {
                return false;
            };
            if !looks_like_identifier_expr(arg.text().to_string().as_str()) {
                return false;
            }
        }

        true
    }

    fn visit_assignment(&mut self, node: &SyntaxNode) {
        // ASSIGNMENT_EXPR only contains EQ + RHS; LHS is a preceding sibling.
        // Parent (EXPR_STMT) structure:
        //   FIELD_ACCESS_EXPR (or NAME_EXPR) ← LHS sibling
        //   ASSIGNMENT_EXPR                  ← this node (contains EQ + RHS)

        tracing::debug!("visit_assignment called");

        let children: Vec<SyntaxNode> = node.children().collect();
        let rhs = children.first();

        // Get parent to find LHS sibling
        let Some(parent) = node.parent() else {
            return;
        };

        // Find LHS: the expression node immediately before ASSIGNMENT_EXPR
        let mut field_name: Option<String> = None;
        let mut var_name: Option<String> = None;
        let mut array_lhs: Option<(String, Option<usize>)> = None;

        let parent_children: Vec<_> = parent.children().collect();
        let assignment_pos = parent_children.iter().position(|n| n == node);
        if let Some(pos) = assignment_pos {
            if pos > 0 {
                let lhs = &parent_children[pos - 1];
                if lhs.kind() == SyntaxKind::FIELD_ACCESS_EXPR {
                    tracing::debug!("Found FIELD_ACCESS_EXPR as LHS");
                    // With nested trees, FIELD_ACCESS_EXPR contains THIS_EXPR + DOT + IDENT
                    field_name = lhs
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                        .filter(|t| t.kind() == SyntaxKind::IDENT)
                        .last()
                        .map(|t| t.text().to_string());
                    tracing::debug!(field = ?field_name, "Extracted field name");
                } else if lhs.kind() == SyntaxKind::NAME_EXPR {
                    tracing::debug!("Found NAME_EXPR as LHS");
                    var_name = Self::get_var_name(lhs);
                    tracing::debug!(var_name = ?var_name, "Variable name from NAME_EXPR");
                    if let Some(ref name) = var_name {
                        if !self.current_locals.contains(name) {
                            field_name = Some(name.clone());
                            tracing::debug!(field = %name, "Setting field_name");
                        }
                    }
                } else if lhs.kind() == SyntaxKind::ARRAY_ACCESS_EXPR {
                    let mut exprs = lhs.children().filter(|c| is_expr_kind(c.kind()));
                    if let Some(recv) = exprs.next() {
                        if let Some(arr_name) = Self::get_var_name(&recv) {
                            let idx = exprs
                                .next()
                                .and_then(|i| self.taint_tracker.eval_const(&i))
                                .and_then(|v| v.as_int())
                                .and_then(|i| usize::try_from(i).ok());
                            array_lhs = Some((arr_name, idx));
                        }
                    }
                }
            }
        }

        // Check if RHS is tainted
        tracing::debug!("Checking if RHS is tainted");

        let mut rhs_taint = self
            .taint_tracker
            .check_method_call_pattern_taint_in_children(node, &|n| self.node_location(n), &|n| {
                Self::get_code_snippet(n)
            });

        if rhs_taint.is_none() {
            if let Some(rhs_node) = rhs {
                tracing::debug!("No method call pattern found, checking child expression");
                rhs_taint =
                    self.taint_tracker
                        .expr_taint(rhs_node, &|n| self.node_location(n), &|n| {
                            Self::get_code_snippet(n)
                        });
            }
        }

        // JDBC: infer `var stmt; stmt = conn.prepareStatement(...)` type and propagate SQL-template taint.
        if let Some(jdbc_ty) = self.jdbc_prepare_return_type_in_node(node) {
            if let Some(ref name) = var_name {
                if self.taint_tracker.get_var_type(name).is_none() {
                    self.taint_tracker.set_var_type(name.clone(), jdbc_ty);
                }
            }
        }

        if let Some(sql_template_taint) = self.tainted_sql_template_from_jdbc_prepare_call(node) {
            rhs_taint = Some(sql_template_taint);
        }

        let is_plain_assign = node
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .any(|tok| tok.kind() == SyntaxKind::EQ);

        if let Some((arr_name, idx_opt)) = array_lhs {
            let propagated = rhs_taint.map(|t| {
                let location = self.node_location(node);
                let code = Self::get_code_snippet(node);
                t.propagate(location, format!("Assigned to array '{arr_name}'"), code)
            });
            if let Some(idx) = idx_opt {
                self.taint_tracker
                    .set_array_element_taint(&arr_name, idx, propagated);
            } else if let Some(t) = propagated {
                self.taint_tracker.mark_whole_array_tainted(&arr_name, t);
            }
        } else if let Some(taint) = rhs_taint {
            tracing::debug!(field_name = ?field_name, var_name = ?var_name, "RHS is tainted");
            let location = self.node_location(node);
            let code = Self::get_code_snippet(node);

            if let Some(field) = field_name {
                tracing::debug!(field = %field, "Marking field as tainted");
                let propagated = taint.propagate(
                    location.clone(),
                    format!("Assigned to field '{field}'"),
                    code.clone(),
                );
                self.taint_tracker.mark_field_tainted(&field, propagated);
            }

            if let Some(name) = var_name {
                let propagated =
                    taint.propagate(location, format!("Assigned to variable '{name}'"), code);
                self.taint_tracker.mark_tainted(name, propagated);
            }
        } else if let Some(name) = var_name {
            // Plain overwrite `x = cleanExpr` kills prior local taint; compound assignments
            // like `x += cleanExpr` preserve existing taint on `x`.
            if is_plain_assign && field_name.is_none() {
                self.taint_tracker.mark_clean(&name);
                if let Some(const_val) = rhs.and_then(|r| self.taint_tracker.eval_const(r)) {
                    self.taint_tracker.set_const_var(name, const_val);
                } else {
                    self.taint_tracker.clear_const_var(&name);
                }
            } else {
                self.taint_tracker.clear_const_var(&name);
            }
        }

        // Visit RHS
        if let Some(rhs_node) = rhs {
            self.visit_expr(rhs_node);
        }
    }

    pub(super) fn get_var_name(node: &SyntaxNode) -> Option<String> {
        match node.kind() {
            SyntaxKind::NAME_EXPR => {
                for child in node.children_with_tokens() {
                    if let Some(token) = child.as_token() {
                        if token.kind() == SyntaxKind::IDENT {
                            return Some(token.text().to_string());
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn visit_lambda_expr(&mut self, node: &SyntaxNode) {
        // Lambda expression: x -> expr or (x, y) -> expr
        // Phase 4.2: Visit lambda body for sinks
        //
        // Strategy:
        // 1. Lambda parameters shadow outer scope variables (handled by parser)
        // 2. Lambda can capture tainted variables from outer scope
        // 3. Visit lambda body for sinks (e.g., lambda that calls a sink with captured tainted data)

        #[cfg(test)]
        eprintln!("=== Visiting lambda expression ===");
        #[cfg(test)]
        eprintln!("Lambda text: {}", node.text());

        // A stream terminal lambda receives the elements produced by its
        // receiver pipeline. If a preceding map/flatMap captured tainted data,
        // bind that taint to the terminal lambda parameters while its body is
        // analyzed. The binding is lexical and restored afterwards.
        let parameter_names = lambda_parameter_names(node);
        let input_taint = self.stream_terminal_input_taint(node);
        let previous_bindings = input_taint.as_ref().map(|taint| {
            parameter_names
                .iter()
                .map(|name| {
                    let propagated = taint.propagate(
                        self.node_location(node),
                        format!("Stream pipeline element bound to lambda parameter '{name}'"),
                        Self::get_code_snippet(node),
                    );
                    let previous = self.taint_tracker.replace_taint(name, Some(propagated));
                    (name.clone(), previous)
                })
                .collect::<Vec<_>>()
        });

        // Visit all child expressions and statements in the lambda body
        // The lambda body can be:
        // - A single expression: x -> x + 1
        // - A block with statements: x -> { return x + 1; }
        for child in node.descendants() {
            if is_stmt_kind(child.kind()) {
                self.visit_stmt(&child);
            } else if is_expr_kind(child.kind()) && child != *node {
                // Don't re-visit the lambda expr itself
                self.visit_expr(&child);
            }
        }

        if let Some(previous_bindings) = previous_bindings {
            for (name, previous) in previous_bindings {
                self.taint_tracker.replace_taint(&name, previous);
            }
        }
    }

    fn stream_terminal_input_taint(&self, lambda: &SyntaxNode) -> Option<TaintState> {
        let arg_list = lambda.parent()?;
        if arg_list.kind() != SyntaxKind::ARG_LIST {
            return None;
        }
        let terminal_call = arg_list.parent()?;
        let pattern = method_call_pattern::extract_from_nested(&terminal_call)?;
        if !matches!(pattern.method_name.as_str(), "forEach" | "forEachOrdered") {
            return None;
        }

        let receiver = pattern.receiver_node?;
        let source = self.source;
        let lines = &self.lines;
        let file = &self.file;
        self.taint_tracker
            .expr_taint(&receiver, &|node| lines.location(node, file), &|node| {
                code_snippet_from_node(node, source)
            })
    }

    fn check_method_call(&mut self, node: &SyntaxNode) {
        let Some(call) = MethodCallExpr::cast(node.clone()) else {
            return;
        };

        // Visit receiver expressions first (left-to-right execution order) so chained calls
        // (`sb.append(x).append(y)`) and constructor sinks (`new ProcessBuilder(arg).start()`,
        // `new File(path).delete()`, `new URL(u).openConnection()`) are analyzed before the outer call.
        if let Some(receiver) = call.receiver() {
            if matches!(
                receiver.syntax().kind(),
                SyntaxKind::NEW_EXPR
                    | SyntaxKind::PAREN_EXPR
                    | SyntaxKind::CAST_EXPR
                    | SyntaxKind::METHOD_CALL_EXPR
                    | SyntaxKind::FIELD_ACCESS_EXPR
            ) {
                self.visit_expr(receiver.syntax());
            }
        }

        // Visit arguments (they may contain nested sinks or collection mutations)
        if let Some(args) = call.args() {
            for arg in args.args() {
                self.visit_expr(arg.syntax());
            }
        }

        // Check this single method call once for collection mutation or sink findings
        self.check_single_method_call(node);
    }

    fn check_constructor_call(&mut self, node: &SyntaxNode) {
        // Extract constructor class name from NEW_EXPR
        // NEW_EXPR structure: new ClassName(args) or new pkg.ClassName(args)
        let mut class_name: Option<String> = None;
        let mut arg_list: Option<SyntaxNode> = None;

        for child in node.children() {
            match child.kind() {
                SyntaxKind::CLASS_TYPE => {
                    class_name = simple_class_type_name(&child);
                }
                SyntaxKind::ARG_LIST => {
                    arg_list = Some(child.clone());
                }
                _ => {}
            }
        }

        // First, visit arguments (they might be sinks or collection mutations themselves)
        if let Some(ref args) = arg_list {
            for arg in args.children() {
                if is_expr_kind(arg.kind()) {
                    self.visit_expr(&arg);
                }
            }
        }

        if self.capture_return_taints.is_some() {
            return;
        }

        let Some(class) = class_name else {
            return;
        };

        // Determine what vulnerability type this constructor might be a sink for
        let vuln_type = if matches!(
            class.as_str(),
            "File"
                | "FileInputStream"
                | "FileOutputStream"
                | "FileReader"
                | "FileWriter"
                | "RandomAccessFile"
        ) {
            Some(VulnType::PathTraversal)
        } else if matches!(class.as_str(), "RedirectView") {
            // new RedirectView(url) - Open Redirect
            Some(VulnType::OpenRedirect)
        } else if class.as_str() == "ModelAndView" {
            // new ModelAndView("redirect:" + url) - need to check if arg contains "redirect:"
            // We'll check for tainted args, but the user must use string concat with "redirect:"
            Some(VulnType::OpenRedirect)
        } else if matches!(class.as_str(), "URL" | "URI") {
            // new URL(taintedString) or new URI(taintedString) - SSRF sink
            // The URL/URI constructor creates a URL object that can be used to make requests
            Some(VulnType::Ssrf)
        } else if class.as_str() == "ProcessBuilder" {
            // new ProcessBuilder("sh", "-c", taintedArg) - Command Injection sink
            Some(VulnType::CommandInjection)
        } else {
            None
        };

        let Some(vuln) = vuln_type else {
            return;
        };

        // Check if any argument is tainted
        let mut tainted_args = Vec::new();
        let mut taint_state_opt: Option<TaintState> = None;

        if let Some(args) = arg_list {
            for (idx, arg) in args.children().enumerate() {
                if is_expr_kind(arg.kind()) {
                    if let Some(taint) =
                        self.taint_tracker
                            .expr_taint(&arg, &|n| self.node_location(n), &|n| {
                                Self::get_code_snippet(n)
                            })
                    {
                        if taint.is_dangerous_for(vuln) {
                            tainted_args.push(idx);
                            if taint_state_opt.is_none() {
                                taint_state_opt = Some(taint);
                            }
                        }
                    }
                }
            }
        }

        if !tainted_args.is_empty() {
            let location = self.node_location(node);
            let code = Self::get_code_snippet(node);
            let message = format!(
                "Potential {} in constructor new {}() - tainted data in argument(s) {:?}",
                vuln.description(),
                class,
                tainted_args
            );

            info!(
                class = %class,
                vuln_type = ?vuln,
                tainted_args = ?tainted_args,
                "Found vulnerability in constructor"
            );

            let mut finding = Finding::new(vuln, message, location.clone(), code)
                .with_rule_id(format!("taint:{}", vuln.as_str()));
            finding.set_sink_kind(Some(format!("new {class}")));

            // Add data flow path if we have taint state
            if let Some(taint_state) = taint_state_opt {
                if let Some(path) = taint_state.path() {
                    finding.dataflow = path
                        .iter()
                        .map(super::super::taint::state::FlowStep::to_finding_step)
                        .collect();
                }
                finding.sink_location = Some(location);
                finding.confidence = confidence_for_taint(&taint_state);
                finding.set_source_kind(taint_state.source_kind().map(|kind| format!("{kind:?}")));
            }

            self.findings.push(finding);
        }
    }
}
