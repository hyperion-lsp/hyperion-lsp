// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Smart Cast Tracking for Kotlin Type Narrowing
//!
//! This module tracks type narrowing from `is` checks and null checks in Kotlin code.
//!
//! # Overview
//!
//! Kotlin smart casts narrow types after type checks:
//!
//! ```kotlin
//! fun process(obj: Any) {
//!     if (obj is String) {
//!         // obj is now smart-cast to String!
//!         println(obj.length)  // No cast needed
//!     }
//! }
//! ```
//!
//! # Supported Patterns
//!
//! - `if (x is Type)` - x is Type in true branch
//! - `if (x !is Type)` - x is Type in false/else branch
//! - `when (x) { is Type -> }` - x is Type in that branch
//! - `if (x != null)` - x is non-nullable in true branch
//! - `if (x == null)` - x is null in true branch (non-nullable in else)
//! - `x && y is Type` - y is Type after the &&
//!
//! # Architecture
//!
//! The `SmartCastContext` maintains a stack of scopes, each with its own set of
//! active smart casts. When entering a block (if body, when branch), a new scope
//! is pushed. When exiting, it's popped.
//!
//! The context is built during AST traversal and consulted during type resolution.

use crate::types::{KotlinType, Nullability};
use crate::{SyntaxKind, SyntaxNode};
use rowan::TextRange;
use std::collections::HashMap;

/// Represents a single smart cast (type narrowing)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartCastInfo {
    /// The variable being narrowed
    pub variable_name: String,

    /// The original type before narrowing (if known)
    pub original_type: Option<KotlinType>,

    /// The narrowed type
    pub narrowed_type: KotlinType,

    /// The source of this smart cast
    pub source: SmartCastSource,
}

/// How the smart cast was triggered
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartCastSource {
    /// `x is Type` check
    IsCheck,

    /// `x !is Type` in else branch
    NotIsCheck,

    /// `x != null` check
    NullCheck,

    /// `x == null` in else branch
    NullEqualsCheck,

    /// `when (x) { is Type -> }` branch
    WhenBranch,

    /// `x?.let { it }` - it is non-nullable
    SafeCallLet,

    /// Early-exit Elvis operator (`x ?: return` / `x ?: throw ...`)
    ElvisGuard,

    /// Stdlib contract check (`requireNotNull(x)` / `checkNotNull(x)`)
    ContractCheck,
}

impl SmartCastInfo {
    /// Returns `true` when this cast only proves non-nullability (placeholder `Any` type)
    /// rather than narrowing to a concrete type.
    pub fn is_null_narrowing_only(&self) -> bool {
        matches!(
            self.source,
            SmartCastSource::NullCheck
                | SmartCastSource::NullEqualsCheck
                | SmartCastSource::ElvisGuard
                | SmartCastSource::ContractCheck
        ) && self.narrowed_type == KotlinType::Any
    }
}

/// A scope-aware context for tracking active smart casts
///
/// This tracks smart casts across nested scopes, properly handling
/// scope entry/exit for if blocks, when branches, etc.
#[derive(Debug, Clone, Default)]
pub struct SmartCastContext {
    /// Stack of scopes, each with its own smart cast mappings
    /// Inner scopes inherit from outer scopes
    scopes: Vec<SmartCastScope>,
}

/// A single scope level with its smart casts
#[derive(Debug, Clone, Default)]
struct SmartCastScope {
    /// Variable name -> smart cast info
    casts: HashMap<String, SmartCastInfo>,
}

impl SmartCastContext {
    /// Create a new empty smart cast context
    pub fn new() -> Self {
        Self {
            scopes: vec![SmartCastScope::default()],
        }
    }

    /// Enter a new scope (e.g., if block, when branch)
    pub fn enter_scope(&mut self) {
        self.scopes.push(SmartCastScope {
            casts: HashMap::new(),
        });
    }

    /// Exit the current scope, discarding its smart casts
    pub fn exit_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    /// Add a smart cast to the current scope.
    ///
    /// A null-only cast does not overwrite an existing concrete type cast (e.g.,
    /// an earlier `is Dog` check) in an enclosing or current scope.
    pub fn add_smart_cast(&mut self, info: SmartCastInfo) {
        if info.is_null_narrowing_only()
            && self
                .get_smart_cast(&info.variable_name)
                .is_some_and(|existing| !existing.is_null_narrowing_only())
        {
            return;
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.casts.insert(info.variable_name.clone(), info);
        }
    }

    /// Add a type narrowing from an `is` check
    pub fn add_is_check(&mut self, variable: impl Into<String>, narrowed_type: KotlinType) {
        self.add_smart_cast(SmartCastInfo {
            variable_name: variable.into(),
            original_type: None,
            narrowed_type,
            source: SmartCastSource::IsCheck,
        });
    }

    /// Add a type narrowing from a `!is` check (for else branch)
    pub fn add_not_is_check(&mut self, variable: impl Into<String>, narrowed_type: KotlinType) {
        self.add_smart_cast(SmartCastInfo {
            variable_name: variable.into(),
            original_type: None,
            narrowed_type,
            source: SmartCastSource::NotIsCheck,
        });
    }

    /// Add a null check narrowing (`x != null`)
    pub fn add_null_check(&mut self, variable: impl Into<String>, original_type: KotlinType) {
        // Make the type non-nullable
        let narrowed = original_type.to_non_nullable();
        self.add_smart_cast(SmartCastInfo {
            variable_name: variable.into(),
            original_type: Some(original_type),
            narrowed_type: narrowed,
            source: SmartCastSource::NullCheck,
        });
    }

    /// Add a when branch smart cast
    pub fn add_when_branch(&mut self, variable: impl Into<String>, narrowed_type: KotlinType) {
        self.add_smart_cast(SmartCastInfo {
            variable_name: variable.into(),
            original_type: None,
            narrowed_type,
            source: SmartCastSource::WhenBranch,
        });
    }

    /// Get the smart cast for a variable, if any
    ///
    /// Searches from innermost to outermost scope
    pub fn get_smart_cast(&self, variable: &str) -> Option<&SmartCastInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(cast) = scope.casts.get(variable) {
                return Some(cast);
            }
        }
        None
    }

    /// Get the narrowed type for a variable, if any
    pub fn get_narrowed_type(&self, variable: &str) -> Option<&KotlinType> {
        self.get_smart_cast(variable).map(|c| &c.narrowed_type)
    }

    /// Check if a variable has an active smart cast
    pub fn has_smart_cast(&self, variable: &str) -> bool {
        self.get_smart_cast(variable).is_some()
    }

    /// Get all active smart casts (for debugging)
    pub fn all_active_casts(&self) -> Vec<&SmartCastInfo> {
        let mut result = HashMap::new();
        // Process outer to inner, so inner overrides outer
        for scope in &self.scopes {
            for (name, cast) in &scope.casts {
                result.insert(name.as_str(), cast);
            }
        }
        result.into_values().collect()
    }

    /// Current scope depth (for debugging)
    pub const fn depth(&self) -> usize {
        self.scopes.len()
    }
}

/// Condition analysis result for smart cast extraction
#[derive(Debug, Clone)]
pub struct ConditionAnalysis {
    /// Smart casts for the true branch
    pub true_branch_casts: Vec<SmartCastInfo>,

    /// Smart casts for the false/else branch
    pub false_branch_casts: Vec<SmartCastInfo>,
}

impl Default for ConditionAnalysis {
    fn default() -> Self {
        Self::new()
    }
}

impl ConditionAnalysis {
    pub const fn new() -> Self {
        Self {
            true_branch_casts: Vec::new(),
            false_branch_casts: Vec::new(),
        }
    }

    /// Merge with another analysis (for && conditions)
    pub fn merge(&mut self, other: Self) {
        self.true_branch_casts.extend(other.true_branch_casts);
        self.false_branch_casts.extend(other.false_branch_casts);
    }

    /// Negate this analysis (`!cond`), swapping true and false branch casts.
    pub fn negated(self) -> Self {
        Self {
            true_branch_casts: self.false_branch_casts,
            false_branch_casts: self.true_branch_casts,
        }
    }
}

/// Analyze a condition expression for smart casts.
///
/// Extracts smart cast information from conditions including:
/// - `x is String`, `x !is String`, `!(x is String)`
/// - `x != null`, `null != x`, `x !== null`, `x == null`, `null == x`, `x === null`
/// - `x is String && y != null` (both hold in true branch)
/// - `x == null || y == null` (both hold in false branch / after early return)
pub fn analyze_condition(condition: &SyntaxNode) -> ConditionAnalysis {
    match condition.kind() {
        SyntaxKind::PAREN_EXPR => {
            if let Some(inner) = first_expr_child(condition) {
                return analyze_condition(&inner);
            }
        }
        SyntaxKind::UNARY_EXPR => {
            let starts_with_bang = condition
                .children_with_tokens()
                .find(|el| !el.kind().is_trivia())
                .is_some_and(|el| el.kind() == SyntaxKind::BANG);
            if starts_with_bang {
                if let Some(inner) = first_expr_child(condition) {
                    return analyze_condition(&inner).negated();
                }
            }
        }
        SyntaxKind::BINARY_EXPR => {
            if let Some((op, lhs, rhs)) = split_binary_expr(condition) {
                match op {
                    SyntaxKind::AMPAMP => {
                        let mut result = ConditionAnalysis::new();
                        if let Some(l) = lhs {
                            result
                                .true_branch_casts
                                .extend(analyze_condition(&l).true_branch_casts);
                        }
                        if let Some(r) = rhs {
                            result
                                .true_branch_casts
                                .extend(analyze_condition(&r).true_branch_casts);
                        }
                        return result;
                    }
                    SyntaxKind::PIPEPIPE => {
                        let mut result = ConditionAnalysis::new();
                        if let Some(l) = lhs {
                            result
                                .false_branch_casts
                                .extend(analyze_condition(&l).false_branch_casts);
                        }
                        if let Some(r) = rhs {
                            result
                                .false_branch_casts
                                .extend(analyze_condition(&r).false_branch_casts);
                        }
                        return result;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let mut analysis = ConditionAnalysis::new();
    let tokens = collect_condition_tokens(condition);
    analyze_condition_tokens(&tokens, &mut analysis);
    analysis
}

/// First child `SyntaxNode` of a parenthesized or unary expression.
fn first_expr_child(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.children().next()
}

/// Find the top-level operator token and optional LHS/RHS child nodes of a `BINARY_EXPR`.
fn split_binary_expr(
    node: &SyntaxNode,
) -> Option<(SyntaxKind, Option<SyntaxNode>, Option<SyntaxNode>)> {
    let mut op = None;
    let mut lhs = None;
    let mut rhs = None;

    for el in node.children_with_tokens() {
        match el {
            rowan::NodeOrToken::Token(t)
                if op.is_none()
                    && matches!(t.kind(), SyntaxKind::AMPAMP | SyntaxKind::PIPEPIPE) =>
            {
                op = Some(t.kind());
            }
            rowan::NodeOrToken::Node(n) => {
                if op.is_none() {
                    lhs = Some(n);
                } else if rhs.is_none() {
                    rhs = Some(n);
                }
            }
            rowan::NodeOrToken::Token(_) => {}
        }
    }

    op.map(|k| (k, lhs, rhs))
}

/// Collect tokens from a condition node, flattening nested expressions
fn collect_condition_tokens(node: &SyntaxNode) -> Vec<(SyntaxKind, String)> {
    let mut tokens = Vec::new();

    fn collect(node: &SyntaxNode, tokens: &mut Vec<(SyntaxKind, String)>) {
        for elem in node.children_with_tokens() {
            match elem {
                rowan::NodeOrToken::Token(t) => {
                    tokens.push((t.kind(), t.text().to_string()));
                }
                rowan::NodeOrToken::Node(n) => {
                    collect(&n, tokens);
                }
            }
        }
    }

    collect(node, &mut tokens);
    tokens
}

/// Strip trivia tokens from a token slice.
fn non_trivia_tokens(tokens: &[(SyntaxKind, String)]) -> Vec<(SyntaxKind, String)> {
    tokens
        .iter()
        .filter(|(k, _)| !k.is_trivia())
        .cloned()
        .collect()
}

/// Split a non-trivia token slice on a top-level binary operator (respecting parentheses).
fn split_top_level_op(
    tokens: &[(SyntaxKind, String)],
    op: SyntaxKind,
) -> Option<Vec<&[(SyntaxKind, String)]>> {
    let mut depth = 0usize;
    let mut parts = Vec::new();
    let mut start = 0usize;

    for (idx, (kind, _)) in tokens.iter().enumerate() {
        match kind {
            SyntaxKind::L_PAREN => depth += 1,
            SyntaxKind::R_PAREN => depth = depth.saturating_sub(1),
            k if *k == op && depth == 0 => {
                parts.push(&tokens[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        None
    } else {
        parts.push(&tokens[start..]);
        Some(parts)
    }
}

/// Strip matching outermost parentheses from a non-trivia token slice.
fn strip_outer_parens(mut tokens: &[(SyntaxKind, String)]) -> &[(SyntaxKind, String)] {
    while tokens.len() >= 2
        && tokens
            .first()
            .is_some_and(|(k, _)| *k == SyntaxKind::L_PAREN)
        && tokens
            .last()
            .is_some_and(|(k, _)| *k == SyntaxKind::R_PAREN)
    {
        let mut depth = 0usize;
        let mut wraps_entire_slice = true;
        for (idx, (kind, _)) in tokens.iter().enumerate() {
            match kind {
                SyntaxKind::L_PAREN => depth += 1,
                SyntaxKind::R_PAREN => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && idx + 1 < tokens.len() {
                        wraps_entire_slice = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_entire_slice {
            tokens = &tokens[1..tokens.len() - 1];
        } else {
            break;
        }
    }
    tokens
}

/// Analyze collected tokens for smart cast patterns
fn analyze_condition_tokens(tokens: &[(SyntaxKind, String)], analysis: &mut ConditionAnalysis) {
    let clean = non_trivia_tokens(tokens);
    let sub = analyze_clean_tokens(&clean);
    analysis.merge(sub);
}

/// Recursive token-level analyzer handling parens, `!`, `||`, `&&`, and atomic checks.
fn analyze_clean_tokens(tokens: &[(SyntaxKind, String)]) -> ConditionAnalysis {
    let tokens = strip_outer_parens(tokens);
    if tokens.is_empty() {
        return ConditionAnalysis::new();
    }

    // Lowest precedence: `||`
    if let Some(parts) = split_top_level_op(tokens, SyntaxKind::PIPEPIPE) {
        let mut out = ConditionAnalysis::new();
        for part in parts {
            out.false_branch_casts
                .extend(analyze_clean_tokens(part).false_branch_casts);
        }
        return out;
    }

    // Next precedence: `&&`
    if let Some(parts) = split_top_level_op(tokens, SyntaxKind::AMPAMP) {
        let mut out = ConditionAnalysis::new();
        for part in parts {
            out.true_branch_casts
                .extend(analyze_clean_tokens(part).true_branch_casts);
        }
        return out;
    }

    // Unary `!` wrapping the rest of the expression
    if tokens.first().is_some_and(|(k, _)| *k == SyntaxKind::BANG) {
        return analyze_clean_tokens(&tokens[1..]).negated();
    }

    let mut analysis = ConditionAnalysis::new();
    analyze_atomic_tokens(tokens, &mut analysis);
    analysis
}

/// Analyze a single atomic condition (`x is T`, `x !is T`, `x != null`, `null != x`, etc.).
fn analyze_atomic_tokens(tokens: &[(SyntaxKind, String)], analysis: &mut ConditionAnalysis) {
    if tokens.len() < 3 {
        return;
    }

    // Reversed null check: `null != x`, `null !== x`, `null == x`, `null === x`
    if tokens[0].0 == SyntaxKind::NULL_KW && tokens.len() == 3 && tokens[2].0 == SyntaxKind::IDENT {
        let var_name = tokens[2].1.clone();
        match tokens[1].0 {
            SyntaxKind::BANGEQ | SyntaxKind::BANGEQEQ => {
                analysis.true_branch_casts.push(SmartCastInfo {
                    variable_name: var_name,
                    original_type: None,
                    narrowed_type: KotlinType::Any,
                    source: SmartCastSource::NullCheck,
                });
                return;
            }
            SyntaxKind::EQEQ | SyntaxKind::EQEQEQ => {
                analysis.false_branch_casts.push(SmartCastInfo {
                    variable_name: var_name,
                    original_type: None,
                    narrowed_type: KotlinType::Any,
                    source: SmartCastSource::NullEqualsCheck,
                });
                return;
            }
            _ => {}
        }
    }

    // Standard form starting with bare identifier: `x is Type`, `x !is Type`, `x != null`, `x == null`
    if tokens[0].0 != SyntaxKind::IDENT {
        return;
    }
    let var_name = tokens[0].1.clone();
    match tokens[1].0 {
        SyntaxKind::IS_KW => {
            if let Some((type_name, _)) = extract_type_name(tokens, 2) {
                analysis.true_branch_casts.push(SmartCastInfo {
                    variable_name: var_name,
                    original_type: None,
                    narrowed_type: KotlinType::simple(&type_name),
                    source: SmartCastSource::IsCheck,
                });
            }
        }
        SyntaxKind::NOT_IS => {
            if let Some((type_name, _)) = extract_type_name(tokens, 2) {
                analysis.false_branch_casts.push(SmartCastInfo {
                    variable_name: var_name,
                    original_type: None,
                    narrowed_type: KotlinType::simple(&type_name),
                    source: SmartCastSource::NotIsCheck,
                });
            }
        }
        SyntaxKind::BANGEQ | SyntaxKind::BANGEQEQ
            if tokens.len() == 3 && tokens[2].0 == SyntaxKind::NULL_KW =>
        {
            analysis.true_branch_casts.push(SmartCastInfo {
                variable_name: var_name,
                original_type: None,
                narrowed_type: KotlinType::Any,
                source: SmartCastSource::NullCheck,
            });
        }
        SyntaxKind::EQEQ | SyntaxKind::EQEQEQ
            if tokens.len() == 3 && tokens[2].0 == SyntaxKind::NULL_KW =>
        {
            analysis.false_branch_casts.push(SmartCastInfo {
                variable_name: var_name,
                original_type: None,
                narrowed_type: KotlinType::Any,
                source: SmartCastSource::NullEqualsCheck,
            });
        }
        _ => {}
    }
}

/// Extract a type name from tokens starting at given index
/// Returns the type name and the index after the type
fn extract_type_name(tokens: &[(SyntaxKind, String)], start: usize) -> Option<(String, usize)> {
    let mut i = start;

    // Skip whitespace
    while i < tokens.len() && tokens[i].0 == SyntaxKind::WHITESPACE {
        i += 1;
    }

    if i >= tokens.len() {
        return None;
    }

    // Expect IDENT for the type name
    if tokens[i].0 != SyntaxKind::IDENT {
        return None;
    }

    let mut type_parts = vec![tokens[i].1.clone()];
    i += 1;

    // Check for qualified name (Foo.Bar)
    while i + 1 < tokens.len() {
        // Skip whitespace
        if tokens[i].0 == SyntaxKind::WHITESPACE {
            i += 1;
            continue;
        }

        if tokens[i].0 == SyntaxKind::DOT {
            i += 1;
            // Skip whitespace after dot
            while i < tokens.len() && tokens[i].0 == SyntaxKind::WHITESPACE {
                i += 1;
            }
            if i < tokens.len() && tokens[i].0 == SyntaxKind::IDENT {
                type_parts.push(tokens[i].1.clone());
                i += 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    Some((type_parts.join("."), i))
}

/// Extract `(condition, then_branch, else_branch)` from an `IF_EXPR`.
///
/// Supports both block branches (`{ ... }`) and single-expression branches
/// (`if (x != null) x.length else 0`, `if (x == null) return`).
pub fn extract_if_parts(
    if_node: &SyntaxNode,
) -> (Option<SyntaxNode>, Option<SyntaxNode>, Option<SyntaxNode>) {
    if if_node.kind() != SyntaxKind::IF_EXPR {
        return (None, None, None);
    }

    let mut condition = None;
    let mut then_branch = None;
    let mut else_branch = None;

    let mut saw_if = false;
    let mut paren_depth = 0usize;
    let mut finished_cond = false;
    let mut saw_else = false;

    for elem in if_node.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Token(t) => match t.kind() {
                SyntaxKind::IF_KW => saw_if = true,
                SyntaxKind::L_PAREN if saw_if && !finished_cond => {
                    paren_depth += 1;
                }
                SyntaxKind::R_PAREN if saw_if && !finished_cond && paren_depth > 0 => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        finished_cond = true;
                    }
                }
                SyntaxKind::ELSE_KW if finished_cond => {
                    saw_else = true;
                }
                _ => {}
            },
            rowan::NodeOrToken::Node(n) => {
                if saw_if && !finished_cond && paren_depth > 0 && condition.is_none() {
                    condition = Some(n);
                } else if finished_cond && !saw_else && then_branch.is_none() {
                    then_branch = Some(n);
                } else if saw_else && else_branch.is_none() {
                    else_branch = Some(n);
                }
            }
        }
    }

    (condition, then_branch, else_branch)
}

/// Returns `true` if executing `node` unconditionally exits the enclosing
/// control-flow path (`return`, `throw`, `break`, `continue`, or a block/if
/// that always exits).
pub fn statement_always_exits(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::RETURN_EXPR
        | SyntaxKind::THROW_EXPR
        | SyntaxKind::BREAK_EXPR
        | SyntaxKind::CONTINUE_EXPR => true,
        SyntaxKind::EXPR_STMT => node.children().any(|child| statement_always_exits(&child)),
        SyntaxKind::BLOCK => node.children().any(|stmt| statement_always_exits(&stmt)),
        SyntaxKind::IF_EXPR => {
            let (_, then_branch, else_branch) = extract_if_parts(node);
            then_branch.is_some_and(|t| statement_always_exits(&t))
                && else_branch.is_some_and(|e| statement_always_exits(&e))
        }
        _ => false,
    }
}

/// Extract smart casts that take effect for statements *following* `stmt`
/// in the same enclosing block.
///
/// Recognizes:
/// - `if (x == null) return` / `if (x !is T) throw ...` / `if (x == null || y == null) return`
/// - `if (x is T) { ... } else return`
/// - `requireNotNull(x)` / `checkNotNull(x)`
/// - `x ?: return` / `val v = x ?: return`
pub fn extract_post_statement_casts(stmt: &SyntaxNode) -> Vec<SmartCastInfo> {
    let inner = if stmt.kind() == SyntaxKind::EXPR_STMT {
        match stmt.children().next() {
            Some(child) => child,
            None => return Vec::new(),
        }
    } else {
        stmt.clone()
    };

    match inner.kind() {
        SyntaxKind::IF_EXPR => {
            let (Some(cond), then_branch, else_branch) = extract_if_parts(&inner) else {
                return Vec::new();
            };
            let then_exits = then_branch.as_ref().is_some_and(statement_always_exits);
            let else_exits = else_branch.as_ref().is_some_and(statement_always_exits);
            let analysis = analyze_condition(&cond);

            if then_exits && !else_exits {
                analysis.false_branch_casts
            } else if else_exits && !then_exits {
                analysis.true_branch_casts
            } else {
                Vec::new()
            }
        }
        SyntaxKind::CALL_EXPR => extract_contract_call_casts(&inner),
        SyntaxKind::BINARY_EXPR => extract_elvis_exit_casts(&inner),
        SyntaxKind::PROPERTY_DECL => {
            // `val v = x ?: return` or `val v = requireNotNull(x)`
            for child in inner.children() {
                match child.kind() {
                    SyntaxKind::BINARY_EXPR => {
                        let casts = extract_elvis_exit_casts(&child);
                        if !casts.is_empty() {
                            return casts;
                        }
                    }
                    SyntaxKind::CALL_EXPR => {
                        let casts = extract_contract_call_casts(&child);
                        if !casts.is_empty() {
                            return casts;
                        }
                    }
                    _ => {}
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// Extract non-null smart cast from `requireNotNull(x)` or `checkNotNull(x)`.
fn extract_contract_call_casts(call: &SyntaxNode) -> Vec<SmartCastInfo> {
    let tokens = non_trivia_tokens(&collect_condition_tokens(call));
    // Matches `requireNotNull(x)` or `requireNotNull(x) { ... }` or `requireNotNull(x, ...)`
    let Some((SyntaxKind::IDENT, callee)) = tokens.first() else {
        return Vec::new();
    };
    if !matches!(callee.as_str(), "requireNotNull" | "checkNotNull") {
        return Vec::new();
    }
    if tokens.get(1).map(|(k, _)| *k) != Some(SyntaxKind::L_PAREN) {
        return Vec::new();
    }
    let Some((SyntaxKind::IDENT, arg_name)) = tokens.get(2) else {
        return Vec::new();
    };
    // Ensure the first argument is a bare identifier (followed by `,` or `)`)
    if !matches!(
        tokens.get(3).map(|(k, _)| *k),
        Some(SyntaxKind::R_PAREN | SyntaxKind::COMMA)
    ) {
        return Vec::new();
    }
    vec![SmartCastInfo {
        variable_name: arg_name.clone(),
        original_type: None,
        narrowed_type: KotlinType::Any,
        source: SmartCastSource::ContractCheck,
    }]
}

/// Extract non-null smart cast from `x ?: return` / `x ?: throw ...`.
fn extract_elvis_exit_casts(binary: &SyntaxNode) -> Vec<SmartCastInfo> {
    let mut lhs_ident = None;
    let mut saw_elvis = false;
    let mut saw_lhs_node = false;
    let mut rhs_node = None;

    for el in binary.children_with_tokens() {
        match el {
            rowan::NodeOrToken::Token(t) if t.kind().is_trivia() => {}
            rowan::NodeOrToken::Token(t) if !saw_elvis && t.kind() == SyntaxKind::ELVIS => {
                saw_elvis = true;
            }
            rowan::NodeOrToken::Token(t)
                if !saw_elvis && t.kind() == SyntaxKind::IDENT && lhs_ident.is_none() =>
            {
                lhs_ident = Some(t.text().to_string());
            }
            rowan::NodeOrToken::Node(n) => {
                if !saw_elvis {
                    saw_lhs_node = true;
                } else if rhs_node.is_none() {
                    rhs_node = Some(n);
                }
            }
            rowan::NodeOrToken::Token(_) => {
                if !saw_elvis {
                    saw_lhs_node = true;
                }
            }
        }
    }

    if saw_elvis && !saw_lhs_node {
        if let (Some(var_name), Some(rhs)) = (lhs_ident, rhs_node) {
            if statement_always_exits(&rhs) {
                return vec![SmartCastInfo {
                    variable_name: var_name,
                    original_type: None,
                    narrowed_type: KotlinType::Any,
                    source: SmartCastSource::ElvisGuard,
                }];
            }
        }
    }
    Vec::new()
}

/// Extract the subject variable name from `when (subject) { ... }` or
/// `when (val subject = expr) { ... }`.
pub fn extract_when_subject_name(when_node: &SyntaxNode) -> Option<String> {
    if when_node.kind() != SyntaxKind::WHEN_EXPR {
        return None;
    }
    let mut in_parens = false;
    let mut saw_val = false;
    let mut first_ident = None;
    let mut has_other_subject_tokens = false;

    for elem in when_node.children_with_tokens() {
        match elem {
            rowan::NodeOrToken::Token(t) if t.kind().is_trivia() => {}
            rowan::NodeOrToken::Token(t) => match t.kind() {
                SyntaxKind::L_PAREN if !in_parens => in_parens = true,
                SyntaxKind::R_PAREN if in_parens => break,
                SyntaxKind::VAL_KW if in_parens && first_ident.is_none() => saw_val = true,
                SyntaxKind::IDENT if in_parens && first_ident.is_none() => {
                    first_ident = Some(t.text().to_string());
                }
                _ if in_parens && !saw_val => {
                    has_other_subject_tokens = true;
                }
                _ => {}
            },
            rowan::NodeOrToken::Node(n) if in_parens => {
                if n.kind() == SyntaxKind::PROPERTY_DECL {
                    // `when (val x = ...)`
                    for tok in n
                        .children_with_tokens()
                        .filter_map(rowan::NodeOrToken::into_token)
                    {
                        if tok.kind() == SyntaxKind::IDENT {
                            return Some(tok.text().to_string());
                        }
                    }
                } else {
                    has_other_subject_tokens = true;
                }
            }
            rowan::NodeOrToken::Node(_) => {}
        }
    }

    if saw_val || !has_other_subject_tokens {
        first_ident
    } else {
        None
    }
}

/// Analyze a when expression for smart casts in each branch
///
/// For each `is Type` branch, creates a smart cast for the subject variable.
pub fn analyze_when_branches(
    when_node: &SyntaxNode,
    subject_name: &str,
) -> Vec<(TextRange, SmartCastInfo)> {
    let mut results = Vec::new();

    if when_node.kind() != SyntaxKind::WHEN_EXPR {
        return results;
    }

    // Find all WHEN_ENTRY nodes
    for child in when_node.children() {
        if child.kind() == SyntaxKind::WHEN_ENTRY {
            if let Some(entry_cast) = extract_when_entry_cast(&child, subject_name) {
                results.push(entry_cast);
            }
        }
    }

    results
}

/// Extract a single-type `is Type -> ...` smart cast and body range from a `WHEN_ENTRY`.
///
/// Returns `None` for multi-condition entries (`is A, is B -> ...`) or `!is` checks.
pub fn extract_when_entry_cast(
    entry: &SyntaxNode,
    subject_name: &str,
) -> Option<(TextRange, SmartCastInfo)> {
    let (body_range, type_name) = extract_when_entry_is_type(entry)?;
    Some((
        body_range,
        SmartCastInfo {
            variable_name: subject_name.to_string(),
            original_type: None,
            narrowed_type: KotlinType::simple(&type_name),
            source: SmartCastSource::WhenBranch,
        },
    ))
}

/// Extract the is-type from a when entry condition (only before `->`, rejecting commas/`!is`).
fn extract_when_entry_is_type(entry: &SyntaxNode) -> Option<(TextRange, String)> {
    let mut found_is = false;
    let mut saw_arrow = false;
    let mut type_parts = Vec::new();
    let mut body_range = None;

    for elem in entry.children_with_tokens() {
        if let Some(token) = elem.as_token() {
            if token.kind().is_trivia() {
                continue;
            }
            if !saw_arrow {
                match token.kind() {
                    SyntaxKind::ARROW => saw_arrow = true,
                    SyntaxKind::COMMA | SyntaxKind::NOT_IS => return None,
                    SyntaxKind::IS_KW => found_is = true,
                    SyntaxKind::IDENT if found_is => {
                        type_parts.push(token.text().to_string());
                    }
                    SyntaxKind::DOT if found_is => {}
                    _ => {}
                }
            }
        } else if let Some(node) = elem.as_node() {
            if !saw_arrow && found_is && node.kind() == SyntaxKind::TYPE_REF {
                let name = node
                    .descendants_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .take_while(|t| !matches!(t.kind(), SyntaxKind::L_ANGLE | SyntaxKind::LT))
                    .filter(|t| matches!(t.kind(), SyntaxKind::IDENT | SyntaxKind::DOT))
                    .map(|t| t.text().to_string())
                    .collect::<String>();
                if !name.is_empty() {
                    type_parts.clear();
                    type_parts.push(name);
                }
            } else if saw_arrow && body_range.is_none() {
                body_range = Some(node.text_range());
            }
        }
    }

    if found_is && !type_parts.is_empty() {
        let type_name = type_parts.join(".");
        let range = body_range.unwrap_or_else(|| entry.text_range());
        Some((range, type_name))
    } else {
        None
    }
}

/// Compute all flow-sensitive smart casts active at byte `offset` in a Kotlin CST.
///
/// Walks enclosing scopes from outermost to innermost, collecting:
/// - `if (...)` true-branch and else-branch casts (both block and single-expression bodies)
/// - `when (x) { is Type -> ... }` branch casts
/// - Preceding early-exit guards in enclosing blocks (`if (x == null) return`,
///   `if (x !is T) throw ...`, `x ?: return`, `requireNotNull(x)`, `checkNotNull(x)`)
///
/// Invalidates any smart cast for a variable that has a bare reassignment (`x = ...`)
/// inside the enclosing function before `offset`.
pub fn smart_casts_at_offset(root: &SyntaxNode, offset: usize) -> HashMap<String, SmartCastInfo> {
    let Ok(raw_offset) = u32::try_from(offset) else {
        return HashMap::new();
    };
    let offset_ts = rowan::TextSize::from(raw_offset);
    let root_end = root.text_range().end();
    let probe = if offset_ts >= root_end && root_end > rowan::TextSize::from(0) {
        root_end - rowan::TextSize::from(1)
    } else {
        offset_ts
    };

    let Some(token) = root
        .token_at_offset(probe)
        .left_biased()
        .or_else(|| root.token_at_offset(probe).right_biased())
    else {
        return HashMap::new();
    };
    let Some(start_node) = token.parent() else {
        return HashMap::new();
    };

    let mut ancestors: Vec<SyntaxNode> = start_node.ancestors().collect();
    ancestors.reverse(); // Outermost -> innermost

    let mut casts: HashMap<String, SmartCastInfo> = HashMap::new();

    for ancestor in &ancestors {
        match ancestor.kind() {
            SyntaxKind::BLOCK => {
                for stmt in ancestor.children() {
                    if stmt.text_range().end() <= offset_ts {
                        for cast in extract_post_statement_casts(&stmt) {
                            insert_smart_cast(&mut casts, cast);
                        }
                    }
                }
            }
            SyntaxKind::IF_EXPR => {
                let (Some(cond), then_branch, else_branch) = extract_if_parts(ancestor) else {
                    continue;
                };
                let analysis = analyze_condition(&cond);
                if then_branch
                    .as_ref()
                    .is_some_and(|b| range_contains_offset(b.text_range(), offset_ts))
                {
                    for cast in analysis.true_branch_casts {
                        insert_smart_cast(&mut casts, cast);
                    }
                } else if else_branch
                    .as_ref()
                    .is_some_and(|b| range_contains_offset(b.text_range(), offset_ts))
                {
                    for cast in analysis.false_branch_casts {
                        insert_smart_cast(&mut casts, cast);
                    }
                }
            }
            SyntaxKind::WHEN_ENTRY => {
                if let Some(when_node) = ancestor.parent() {
                    if let Some(subject) = extract_when_subject_name(&when_node) {
                        if let Some((body_range, cast)) =
                            extract_when_entry_cast(ancestor, &subject)
                        {
                            if range_contains_offset(body_range, offset_ts) {
                                insert_smart_cast(&mut casts, cast);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Drop any variable that is reassigned in the enclosing function before `offset`.
    if let Some(enclosing_fn) = ancestors
        .iter()
        .rev()
        .find(|n| n.kind() == SyntaxKind::FUNCTION_DECL)
    {
        for node in enclosing_fn.descendants() {
            if node.kind() != SyntaxKind::BINARY_EXPR || node.text_range().start() >= offset_ts {
                continue;
            }
            if let Some(assigned_var) = bare_assignment_target(&node) {
                casts.remove(&assigned_var);
            }
        }
    }

    casts
}

fn range_contains_offset(range: TextRange, offset: rowan::TextSize) -> bool {
    range.start() <= offset && offset <= range.end()
}

fn insert_smart_cast(map: &mut HashMap<String, SmartCastInfo>, info: SmartCastInfo) {
    if info.is_null_narrowing_only()
        && map
            .get(&info.variable_name)
            .is_some_and(|existing| !existing.is_null_narrowing_only())
    {
        return;
    }
    map.insert(info.variable_name.clone(), info);
}

/// If `binary_expr` is a bare variable assignment `x = ...` (not a named call argument),
/// returns `Some("x")`.
fn bare_assignment_target(node: &SyntaxNode) -> Option<String> {
    if node
        .parent()
        .is_some_and(|p| p.kind() == SyntaxKind::CALL_EXPR)
    {
        return None;
    }
    let mut lhs = None;
    let mut saw_node_before_eq = false;
    let mut saw_eq = false;
    for el in node.children_with_tokens() {
        match el {
            rowan::NodeOrToken::Token(t) if t.kind().is_trivia() => {}
            rowan::NodeOrToken::Token(t) if t.kind() == SyntaxKind::EQ => {
                saw_eq = true;
                break;
            }
            rowan::NodeOrToken::Token(t) if t.kind() == SyntaxKind::IDENT && lhs.is_none() => {
                lhs = Some(t.text().to_string());
            }
            rowan::NodeOrToken::Node(_) | rowan::NodeOrToken::Token(_) => {
                saw_node_before_eq = true;
            }
        }
    }
    (saw_eq && !saw_node_before_eq).then_some(lhs).flatten()
}

// Extension to KotlinType for smart cast operations
impl KotlinType {
    /// Convert a nullable type to non-nullable
    pub fn to_non_nullable(&self) -> KotlinType {
        match self {
            KotlinType::Class {
                fqn,
                type_arguments,
                nullability: _,
            } => KotlinType::Class {
                fqn: fqn.clone(),
                type_arguments: type_arguments.clone(),
                nullability: Nullability::NonNull,
            },
            KotlinType::Function {
                receiver,
                parameters,
                return_type,
                nullability: _,
            } => KotlinType::Function {
                receiver: receiver.clone(),
                parameters: parameters.clone(),
                return_type: return_type.clone(),
                nullability: Nullability::NonNull,
            },
            other => other.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_smart_cast_context_basic() {
        let mut ctx = SmartCastContext::new();

        ctx.add_is_check("x", KotlinType::simple("String"));

        assert!(ctx.has_smart_cast("x"));
        assert!(!ctx.has_smart_cast("y"));

        let cast = ctx.get_smart_cast("x").unwrap();
        assert_eq!(cast.variable_name, "x");
        assert_eq!(cast.narrowed_type, KotlinType::simple("String"));
    }

    #[test]
    fn test_smart_cast_context_scoping() {
        let mut ctx = SmartCastContext::new();

        // Outer scope
        ctx.add_is_check("x", KotlinType::simple("Number"));

        // Enter inner scope
        ctx.enter_scope();
        ctx.add_is_check("x", KotlinType::simple("Int"));
        ctx.add_is_check("y", KotlinType::simple("String"));

        // Inner scope should override
        assert_eq!(
            ctx.get_narrowed_type("x").unwrap(),
            &KotlinType::simple("Int")
        );
        assert_eq!(
            ctx.get_narrowed_type("y").unwrap(),
            &KotlinType::simple("String")
        );

        // Exit inner scope
        ctx.exit_scope();

        // Back to outer scope
        assert_eq!(
            ctx.get_narrowed_type("x").unwrap(),
            &KotlinType::simple("Number")
        );
        assert!(!ctx.has_smart_cast("y"));
    }

    #[test]
    fn test_null_check_smart_cast() {
        let mut ctx = SmartCastContext::new();

        let nullable_string = KotlinType::simple("String").nullable();
        ctx.add_null_check("x", nullable_string);

        let cast = ctx.get_smart_cast("x").unwrap();
        assert_eq!(cast.source, SmartCastSource::NullCheck);
        assert!(!cast.narrowed_type.is_nullable());
    }

    #[test]
    fn test_condition_analysis_is_check() {
        // Simulate tokens for: x is String
        let tokens = vec![
            (SyntaxKind::IDENT, "x".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::IS_KW, "is".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::IDENT, "String".to_string()),
        ];

        let mut analysis = ConditionAnalysis::new();
        analyze_condition_tokens(&tokens, &mut analysis);

        assert_eq!(analysis.true_branch_casts.len(), 1);
        assert_eq!(analysis.true_branch_casts[0].variable_name, "x");
        assert_eq!(
            analysis.true_branch_casts[0].narrowed_type,
            KotlinType::simple("String")
        );
    }

    #[test]
    fn test_condition_analysis_not_is_check() {
        // Simulate tokens for: x !is String
        let tokens = vec![
            (SyntaxKind::IDENT, "x".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::NOT_IS, "!is".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::IDENT, "String".to_string()),
        ];

        let mut analysis = ConditionAnalysis::new();
        analyze_condition_tokens(&tokens, &mut analysis);

        // !is puts the smart cast in the FALSE branch
        assert_eq!(analysis.true_branch_casts.len(), 0);
        assert_eq!(analysis.false_branch_casts.len(), 1);
        assert_eq!(analysis.false_branch_casts[0].variable_name, "x");
    }

    #[test]
    fn test_condition_analysis_null_check() {
        // Simulate tokens for: x != null
        let tokens = vec![
            (SyntaxKind::IDENT, "x".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::BANGEQ, "!=".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::NULL_KW, "null".to_string()),
        ];

        let mut analysis = ConditionAnalysis::new();
        analyze_condition_tokens(&tokens, &mut analysis);

        assert_eq!(analysis.true_branch_casts.len(), 1);
        assert_eq!(
            analysis.true_branch_casts[0].source,
            SmartCastSource::NullCheck
        );
    }

    #[test]
    fn test_condition_analysis_null_equals() {
        // Simulate tokens for: x == null
        let tokens = vec![
            (SyntaxKind::IDENT, "x".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::EQEQ, "==".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::NULL_KW, "null".to_string()),
        ];

        let mut analysis = ConditionAnalysis::new();
        analyze_condition_tokens(&tokens, &mut analysis);

        // == null puts the non-null cast in the FALSE (else) branch
        assert_eq!(analysis.false_branch_casts.len(), 1);
        assert_eq!(
            analysis.false_branch_casts[0].source,
            SmartCastSource::NullEqualsCheck
        );
    }

    #[test]
    fn test_qualified_type_name() {
        // Simulate tokens for: x is Result.Success
        let tokens = vec![
            (SyntaxKind::IDENT, "x".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::IS_KW, "is".to_string()),
            (SyntaxKind::WHITESPACE, " ".to_string()),
            (SyntaxKind::IDENT, "Result".to_string()),
            (SyntaxKind::DOT, ".".to_string()),
            (SyntaxKind::IDENT, "Success".to_string()),
        ];

        let mut analysis = ConditionAnalysis::new();
        analyze_condition_tokens(&tokens, &mut analysis);

        assert_eq!(analysis.true_branch_casts.len(), 1);
        assert_eq!(
            analysis.true_branch_casts[0].narrowed_type,
            KotlinType::simple("Result.Success")
        );
    }

    #[test]
    fn test_reversed_null_and_negation_and_or_guards() {
        let src = r#"
fun check(a: String?, b: Any?, c: Any) {
    if (null != a) {
        val x = a.length
    }
    if (a == null || b == null) return
    val afterOr = a.length
    if (!(c is String)) throw IllegalStateException()
    val afterNeg = c.length
}
"#;
        let parsed = crate::parse(src);
        let root = SyntaxNode::new_root(parsed.green_node);

        let inside_null_ne = src.find("a.length").unwrap();
        let casts = smart_casts_at_offset(&root, inside_null_ne);
        assert!(
            casts.contains_key("a"),
            "expected `a` smart-cast inside `if (null != a)`, got {casts:?}"
        );

        let after_or = src.find("val afterOr").unwrap();
        let casts_or = smart_casts_at_offset(&root, after_or);
        assert!(
            casts_or.contains_key("a") && casts_or.contains_key("b"),
            "expected both `a` and `b` non-null after `if (a == null || b == null) return`, got {casts_or:?}"
        );

        let after_neg = src.find("val afterNeg").unwrap();
        let casts_neg = smart_casts_at_offset(&root, after_neg);
        assert_eq!(
            casts_neg.get("c").map(|c| &c.narrowed_type),
            Some(&KotlinType::simple("String")),
            "expected `c` smart-cast to String after `if (!(c is String)) throw`, got {casts_neg:?}"
        );
    }

    #[test]
    fn test_smart_casts_at_offset_if_when_elvis_and_contracts() {
        let src = r#"
fun handle(x: Any, y: String?, z: String?) {
    if (x is Dog) x.bark()
    when (x) {
        is Cat -> x.meow()
        else -> {}
    }
    val u = y ?: return
    requireNotNull(z)
    val done = z.length
}
"#;
        let parsed = crate::parse(src);
        let root = SyntaxNode::new_root(parsed.green_node);

        let single_expr_if = src.find("x.bark()").unwrap();
        let casts_if = smart_casts_at_offset(&root, single_expr_if);
        assert_eq!(
            casts_if.get("x").map(|c| &c.narrowed_type),
            Some(&KotlinType::simple("Dog")),
            "expected single-expr if smart cast, got {casts_if:?}"
        );

        let when_branch = src.find("x.meow()").unwrap();
        let casts_when = smart_casts_at_offset(&root, when_branch);
        assert_eq!(
            casts_when.get("x").map(|c| &c.narrowed_type),
            Some(&KotlinType::simple("Cat")),
            "expected when branch smart cast, got {casts_when:?}"
        );

        let after_guards = src.find("val done").unwrap();
        let casts_done = smart_casts_at_offset(&root, after_guards);
        assert!(
            casts_done.contains_key("y"),
            "expected `y` non-null after `y ?: return`, got {casts_done:?}"
        );
        assert!(
            casts_done.contains_key("z"),
            "expected `z` non-null after `requireNotNull(z)`, got {casts_done:?}"
        );
    }

    #[test]
    fn test_smart_cast_invalidated_on_reassignment() {
        let src = r#"
fun mutate(initial: Any) {
    var x: Any = initial
    if (x !is String) return
    x = 42
    val after = x
}
"#;
        let parsed = crate::parse(src);
        let root = SyntaxNode::new_root(parsed.green_node);
        let after = src.find("val after").unwrap();
        let casts = smart_casts_at_offset(&root, after);
        assert!(
            !casts.contains_key("x"),
            "reassigned var `x` must not remain smart-cast, got {casts:?}"
        );
    }
}
