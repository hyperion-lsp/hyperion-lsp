// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Signature Help Provider
//!
//! Provides signature help (parameter hints) when typing method calls.
//! Shows method signatures with parameter names and types as the user types.

use crate::semantic_host::ReadTxn;
use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_semantics::db::{FileId, ParseDatabase};
use hyperion_semantics::inference::TypeInferenceEngine;
use hyperion_semantics::resolver::ResolverBuilder;
use hyperion_semantics::symbol::Type;
use hyperion_workspace::WorkspaceIndex;
use std::sync::Arc;
use tower_lsp::lsp_types::{
    ParameterInformation, ParameterLabel, Position, SignatureHelp, SignatureInformation,
};
use tracing::debug;

use std::sync::LazyLock;

use crate::navigation_util::position_to_offset;

static PACKAGE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"package\s+([\w.]+)\s*;").expect("valid package regex"));
static CLASS_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"class\s+(\w+)").expect("valid class regex"));

/// What the declaration of a record says about its canonical constructor.
struct RecordHeader {
    /// One `Type name` per component, as written.
    components: Vec<String>,
    /// Source ranges of constructors declared without a parameter list.
    compact_constructors: Vec<std::ops::Range<usize>>,
}

/// Provides signature help for method calls
pub struct SignatureHelpProvider<'txn> {
    txn: &'txn ReadTxn,
    workspace_index: Arc<WorkspaceIndex>,
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use hyperion_semantics::db::{Database, Language, SourceDatabase};
    use tempfile::tempdir;

    #[test]
    fn signature_candidates_render_concrete_receiver_projection_with_names() {
        let temp = tempdir().expect("temp workspace");
        let index = Arc::new(WorkspaceIndex::new(temp.path().to_path_buf()));
        index
            .index_file_with_source(
                &temp.path().join("p/Types.java"),
                concat!(
                    "package p; class Text {} class Base<T> { ",
                    "T convert(T value, T... rest) { return value; } } ",
                    "class Child<U> extends Base<U> {}"
                ),
            )
            .expect("generic signature fixture should index");
        let host = crate::semantic_host::SemanticHost::new(Arc::clone(&index));
        let txn = host.read_now();
        let provider = SignatureHelpProvider::new(&txn, Arc::clone(&index));

        let candidates =
            provider.get_method_signature_candidates("p.Child", &["p.Text".to_string()], "convert");
        let [(_, signature)] = candidates.as_slice() else {
            panic!("one projected signature expected: {candidates:#?}")
        };
        assert_eq!(
            signature.label,
            "p.Text convert(p.Text value, p.Text... rest)"
        );
        assert_eq!(signature.parameters.as_ref().map(Vec::len), Some(2));

        let self_type = provider
            .infer_current_class("package p; class Child<U> { void use() { convert(); } }")
            .expect("generic self type");
        let Type::Class(self_class) = self_type else {
            panic!("generic self must be a class type")
        };
        assert_eq!(self_class.type_arguments.len(), 1);
        assert_eq!(self_class.type_arguments[0].to_string(), "U");

        let nested_source = Arc::new(
            "package p; class Outer<T> { class Inner<V> { void use() { convert(); } } }"
                .to_string(),
        );
        let nested_path = temp.path().join("p/Outer.java");
        index
            .index_file_with_source(&nested_path, nested_source.as_ref())
            .expect("nested generic fixture should index");
        let file_id = index.get_file_id(&nested_path).expect("nested file id");
        let mut db = Database::default();
        db.set_file_text_tracked(file_id, Arc::clone(&nested_source));
        db.set_file_language(file_id, Language::Java);
        let root = db.parse_file(file_id).syntax();
        let call = root
            .descendants()
            .find(|node| node.kind() == SyntaxKind::METHOD_CALL_EXPR)
            .expect("nested call expression");
        let nested_receiver = provider
            .infer_enclosing_class(&call, nested_source.as_ref())
            .expect("nearest nested receiver");
        let Type::Class(nested_class) = nested_receiver else {
            panic!("nested receiver must be a class")
        };
        assert_eq!(nested_class.qualified_name(), "p.Outer.Inner");
        assert_eq!(nested_class.type_arguments.len(), 2);
        assert_eq!(nested_class.type_arguments[0].to_string(), "T");
        assert_eq!(nested_class.type_arguments[1].to_string(), "V");
    }
}

impl<'txn> SignatureHelpProvider<'txn> {
    /// Create a new SignatureHelpProvider
    pub const fn new(txn: &'txn ReadTxn, workspace_index: Arc<WorkspaceIndex>) -> Self {
        Self {
            txn,
            workspace_index,
        }
    }

    /// Get signature help at the given position
    ///
    /// # Arguments
    /// * `file_id` - The file ID
    /// * `position` - The cursor position
    /// * `source_text` - The source code
    ///
    /// # Returns
    /// SignatureHelp with signatures and active parameter, or None if not in a method call
    pub fn signature_help(
        &self,
        file_id: FileId,
        position: Position,
        source_text: &str,
    ) -> Result<Option<SignatureHelp>, String> {
        debug!(
            "Signature help request at position {:?} in file {:?}",
            position, file_id
        );

        // Convert position to offset
        let offset = position_to_offset(source_text, position)
            .map_err(|e| format!("Failed to convert position: {e}"))?;

        // Reuse the incremental parse registered by didOpen/didChange. Besides
        // avoiding a full reparse per keystroke, this keeps signature help on
        // the same syntax snapshot as the other semantic features.
        let root = self.txn.parse_file(file_id).syntax();

        // The innermost invocation whose own parentheses hold the cursor is
        // the one being typed, whatever it is nested in.
        let Some(call) = Self::find_call_site(&root, offset) else {
            debug!(
                "No method call or constructor found at position (offset {})",
                offset
            );
            return Ok(None);
        };

        if matches!(
            call.kind(),
            SyntaxKind::NEW_EXPR
                | SyntaxKind::EXPLICIT_CONSTRUCTOR_INVOCATION
                | SyntaxKind::ENUM_CONSTANT
        ) {
            let class_fqn = if call.kind() == SyntaxKind::NEW_EXPR {
                let Some(class_name) = self.extract_constructor_info(&call) else {
                    return Ok(None);
                };
                debug!("Found constructor context: class={}", class_name);

                // Resolve class name to FQN
                use crate::navigation::import_resolver::resolve_class_fqn_via_imports;
                resolve_class_fqn_via_imports(&self.workspace_index, file_id, &class_name)
                    .unwrap_or_else(|_| {
                        // Try with current package
                        self.resolve_type_name(&class_name, source_text)
                    })
            } else {
                let Some(class_fqn) = self.explicit_constructor_target(&call) else {
                    return Ok(None);
                };
                class_fqn
            };

            debug!("Resolved constructor class FQN: {}", class_fqn);

            // Get constructor signatures
            let mut sigs = self.get_constructor_signatures(&class_fqn);

            // Determine active parameter
            let active_parameter = Self::active_argument_index(&call, offset);
            let active_signature = self.select_best_signature(&sigs, active_parameter);
            let active_parameter =
                Self::clamp_to_varargs(&mut sigs, active_signature, active_parameter);

            debug!(
                "Found {} constructor signature(s), active parameter: {}, active signature: {}",
                sigs.len(),
                active_parameter,
                active_signature
            );

            if sigs.is_empty() {
                return Ok(None);
            }

            Ok(Some(SignatureHelp {
                signatures: sigs,
                active_signature: Some(active_signature as u32),
                active_parameter: Some(active_parameter),
            }))
        } else if let Some((method_name, receiver_type, call_node)) =
            self.extract_method_call_info(&call, &root, offset, source_text, file_id)
        {
            debug!(
                "Found method call context: method={}, receiver={:?}",
                method_name, receiver_type
            );

            // Resolve the receiver type to get the class FQN
            let (mut class_fqn, mut receiver_type) = if let Some(receiver_type) = receiver_type {
                let Some(type_name) = self.type_to_fqn(&receiver_type) else {
                    return Ok(None);
                };
                // Try to resolve via imports
                use crate::navigation::import_resolver::resolve_class_fqn_via_imports;
                let class_fqn =
                    resolve_class_fqn_via_imports(&self.workspace_index, file_id, &type_name)
                        .unwrap_or(type_name);
                (class_fqn, receiver_type)
            } else {
                debug!("No receiver type - might be local method call");
                return Ok(None);
            };

            debug!("Resolved class FQN: {}", class_fqn);

            // Determine active parameter
            let active_parameter = Self::active_argument_index(&call_node, offset);
            let receiver_arguments = match &receiver_type {
                Type::Class(class) => class
                    .type_arguments
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            let mut candidates =
                self.get_method_signature_candidates(&class_fqn, &receiver_arguments, &method_name);
            let unqualified = !call_node
                .children_with_tokens()
                .any(|child| child.kind() == SyntaxKind::DOT);
            // JLS 15.12.1: an unqualified name is searched in each lexically
            // enclosing class, innermost first; the first one with a member
            // of that name supplies every candidate.
            if candidates.is_empty() && unqualified {
                let outer_owners = call_node
                    .first_token()
                    .map(|token| crate::inherited_members::lexical_type_fqns(&token))
                    .unwrap_or_default();
                for owner in outer_owners.into_iter().skip(1) {
                    let Some(owner_type) = self.receiver_type_for_fqn(&owner) else {
                        continue;
                    };
                    let owner_arguments = match &owner_type {
                        Type::Class(class) => class
                            .type_arguments
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>(),
                        _ => Vec::new(),
                    };
                    let found = self.get_method_signature_candidates(
                        &owner,
                        &owner_arguments,
                        &method_name,
                    );
                    if !found.is_empty() {
                        candidates = found;
                        class_fqn = owner;
                        receiver_type = owner_type;
                        break;
                    }
                }
            }
            // JLS 6.4.1: a method of an enclosing class shadows a static
            // import, so imports are consulted only when none has the name.
            let from_static_import = candidates.is_empty() && unqualified && {
                candidates = self.static_import_candidates(file_id, &method_name);
                !candidates.is_empty()
            };
            let symbol_table =
                ResolverBuilder::with_workspace(file_id, Arc::clone(&self.workspace_index))
                    .build_symbol_table(&root);
            let inference = ResolverBuilder::for_var_inference(
                file_id,
                symbol_table,
                Arc::clone(&self.workspace_index),
            );
            let mut argument_types = inference.infer_method_call_argument_types(&call_node);
            if active_parameter > 0 && active_parameter as usize >= argument_types.len() {
                argument_types.resize(active_parameter as usize + 1, Type::Unknown);
            }
            // JLS 15.12.2.1: only accessible methods are potentially
            // applicable, so the rest are not overloads worth showing.
            let (access_owners, access_qualifier) = Self::call_site_access(&call_node);
            if !access_owners.is_empty() && !from_static_import {
                candidates.retain(|(declaration, _)| {
                    self.workspace_index.is_member_accessible(
                        &class_fqn,
                        &access_owners,
                        access_qualifier,
                        declaration,
                    )
                });
            }
            let mut sigs: Vec<_> = candidates
                .iter()
                .map(|(_, information)| information.clone())
                .collect();
            let resolved_fqn = if from_static_import {
                self.workspace_index
                    .get_imports(file_id)
                    .and_then(|imports| {
                        let resolver = hyperion_workspace::import_resolver::ImportResolver::new(
                            &imports,
                            &self.workspace_index,
                        );
                        resolver
                            .resolve_static_callable_invocation(
                                &method_name,
                                &crate::navigation::import_resolver::invocation_argument_types(
                                    &argument_types,
                                ),
                            )
                            .map(|symbol| symbol.fqn.clone())
                    })
            } else {
                hyperion_semantics::call_resolution::resolve_call(
                    &self.workspace_index,
                    &class_fqn,
                    Some(&receiver_type),
                    &method_name,
                    &argument_types,
                )
                .map(|resolved| resolved.declaration.fqn.clone())
            };
            let active_signature = resolved_fqn
                .and_then(|fqn| {
                    candidates
                        .iter()
                        .position(|(declaration, _)| declaration.fqn == fqn)
                })
                .unwrap_or_else(|| self.select_best_signature(&sigs, active_parameter));
            let active_parameter =
                Self::clamp_to_varargs(&mut sigs, active_signature, active_parameter);

            debug!(
                "Found {} signature(s), active parameter: {}, active signature: {}",
                sigs.len(),
                active_parameter,
                active_signature
            );

            if sigs.is_empty() {
                return Ok(None);
            }

            Ok(Some(SignatureHelp {
                signatures: sigs,
                active_signature: Some(active_signature as u32),
                active_parameter: Some(active_parameter),
            }))
        } else {
            Ok(None)
        }
    }

    /// Select the best matching signature based on parameter count
    ///
    /// Chooses the signature whose parameter count best matches the current argument index
    fn select_best_signature(
        &self,
        signatures: &[SignatureInformation],
        active_param: u32,
    ) -> usize {
        if signatures.is_empty() {
            return 0;
        }

        // Find signature that best matches current parameter count
        let mut best_idx = 0;
        let mut best_diff = usize::MAX;

        for (idx, sig) in signatures.iter().enumerate() {
            let param_count = sig.parameters.as_ref().map_or(0, std::vec::Vec::len);

            // The signature has to have a parameter at the cursor's argument
            // index, so the closest one that does is the best fit. With the
            // cursor at the first argument an empty list is also a fit.
            let is_varargs = Self::is_varargs(sig);
            let active = active_param as usize;
            let diff = if active == 0 {
                param_count
            } else if param_count > active {
                param_count - active - 1
            } else if is_varargs {
                500
            } else {
                // No parameter at the cursor: prefer the signature that comes closest.
                (active + 1 - param_count) + 1000
            };

            if diff < best_diff {
                best_diff = diff;
                best_idx = idx;
            }
        }

        best_idx
    }

    /// Find the invocation whose argument list contains the cursor.
    ///
    /// Walks up from the cursor and returns the first `ARG_LIST` whose own
    /// parentheses enclose it, together with its owner (a method call or a
    /// `new` expression). The walk stops at the body of an anonymous class
    /// (the members after the `{` of a `new` expression): it is not an
    /// argument of the call that encloses the `new`.
    fn find_call_site(root: &SyntaxNode, offset: u32) -> Option<SyntaxNode> {
        let tokens = root.token_at_offset(rowan::TextSize::from(offset));
        let candidates = [tokens.clone().right_biased(), tokens.left_biased()];
        for token in candidates.into_iter().flatten() {
            let Some(parent) = token.parent() else {
                continue;
            };
            for node in parent.ancestors() {
                match node.kind() {
                    SyntaxKind::NEW_EXPR if Self::cursor_in_anonymous_class_body(&node, offset) => {
                        break;
                    }
                    SyntaxKind::ARG_LIST if Self::cursor_inside_parentheses(&node, offset) => {
                        let owner = node.parent()?;
                        return matches!(
                            owner.kind(),
                            SyntaxKind::METHOD_CALL_EXPR
                                | SyntaxKind::NEW_EXPR
                                | SyntaxKind::EXPLICIT_CONSTRUCTOR_INVOCATION
                                | SyntaxKind::ENUM_CONSTANT
                        )
                        .then_some(owner);
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn cursor_in_anonymous_class_body(new_expr: &SyntaxNode, offset: u32) -> bool {
        new_expr
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .any(|token| {
                token.kind() == SyntaxKind::L_BRACE
                    && token.text_range().end() <= rowan::TextSize::from(offset)
            })
    }

    /// The types lexically enclosing a call, innermost first, and whether it
    /// is written `super.m(...)` or `super(...)`: what Java's access rules
    /// (JLS 6.6) need to know about the call site.
    fn call_site_access(
        call: &SyntaxNode,
    ) -> (Vec<String>, hyperion_workspace::FieldAccessQualifier) {
        let owners = call
            .first_token()
            .map(|token| crate::inherited_members::lexical_type_fqns(&token))
            .unwrap_or_default();
        let through_super = call
            .children_with_tokens()
            .any(|child| child.kind() == SyntaxKind::SUPER_KW);
        let qualifier = if through_super {
            hyperion_workspace::FieldAccessQualifier::Super
        } else {
            hyperion_workspace::FieldAccessQualifier::Expression
        };
        (owners, qualifier)
    }

    /// Whether the offset is after the `(` of the argument list and, if the
    /// list is closed, not after its `)`.
    fn cursor_inside_parentheses(arg_list: &SyntaxNode, offset: u32) -> bool {
        let offset = rowan::TextSize::from(offset);
        let mut tokens = arg_list
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token);
        let Some(open) = tokens.clone().find(|t| t.kind() == SyntaxKind::L_PAREN) else {
            return false;
        };
        if offset < open.text_range().end() {
            return false;
        }
        tokens
            .find(|t| t.kind() == SyntaxKind::R_PAREN)
            .is_none_or(|close| offset <= close.text_range().start())
    }

    /// The class whose constructors an explicit constructor invocation or an
    /// enum constant calls (JLS 8.8.7.1, 8.9.1): the enclosing class for
    /// `this(...)` and an enum constant, its direct superclass for
    /// `super(...)`. A qualified `outer.super(...)` is left undecided.
    fn explicit_constructor_target(&self, invocation: &SyntaxNode) -> Option<String> {
        let first = invocation.first_token()?;
        let enclosing = crate::inherited_members::lexical_type_fqns(&first)
            .into_iter()
            .next()?;
        if invocation.kind() == SyntaxKind::ENUM_CONSTANT {
            return Some(enclosing);
        }
        let keyword = invocation
            .children_with_tokens()
            .filter_map(rowan::NodeOrToken::into_token)
            .find(|token| matches!(token.kind(), SyntaxKind::THIS_KW | SyntaxKind::SUPER_KW))?;
        if keyword.kind() == SyntaxKind::THIS_KW {
            return Some(enclosing);
        }
        if invocation
            .children_with_tokens()
            .any(|child| child.kind() == SyntaxKind::DOT)
        {
            return None;
        }
        // JLS 8.1.4: without an `extends` clause the superclass is Object.
        Some(
            self.workspace_index
                .get_parent_class(&enclosing)
                .unwrap_or_else(|| "java.lang.Object".to_string()),
        )
    }

    /// Extract the class name from a NEW_EXPR node
    ///
    /// NEW_EXPR structure: NEW_KW, CLASS_TYPE, METHOD_CALL_EXPR (with parens)
    fn extract_constructor_info(&self, node: &SyntaxNode) -> Option<String> {
        debug!("Extracting constructor info from: '{}'", node.text());

        // The class name is the type's own identifiers: `ArrayList<String>`
        // and `ArrayList<>` both name `ArrayList`, and `Outer<T>.Inner<U>`
        // names `Outer.Inner`. Type arguments are separate child nodes.
        let class_type = node
            .children()
            .find(|n| n.kind() == SyntaxKind::CLASS_TYPE)?;
        let class_name: String = class_type
            .children_with_tokens()
            .flat_map(|child| match child {
                rowan::NodeOrToken::Token(token) => vec![token],
                rowan::NodeOrToken::Node(node) if node.kind() == SyntaxKind::QUALIFIED_NAME => node
                    .children_with_tokens()
                    .filter_map(|part| part.into_token())
                    .collect(),
                rowan::NodeOrToken::Node(_) => Vec::new(),
            })
            .filter(|token| token.kind().is_identifier() || token.kind() == SyntaxKind::DOT)
            .map(|token| token.text().to_string())
            .collect();
        if class_name.is_empty() {
            return None;
        }

        debug!("Found class name: {}", class_name);

        Some(class_name)
    }

    /// Extract method name, receiver type, and paren offset from a method call node
    fn extract_method_call_info(
        &self,
        node: &SyntaxNode,
        root: &SyntaxNode,
        offset: u32,
        source_text: &str,
        file_id: FileId,
    ) -> Option<(String, Option<Type>, SyntaxNode)> {
        let text = node.text().to_string();
        debug!("Extracting from method call node: '{}'", text);

        // METHOD_CALL_EXPR is self-contained:
        // 1) receiver.method(args) => [receiver_expr, DOT, IDENT, ARG_LIST]
        // 2) method(args)          => [NAME_EXPR, ARG_LIST]
        let found_dot = node
            .children_with_tokens()
            .any(|child| child.kind() == SyntaxKind::DOT);

        let mut receiver_expr = None;
        let mut receiver_text = None;
        if found_dot {
            for child in node.children_with_tokens() {
                if child.kind() == SyntaxKind::DOT {
                    break;
                }
                match child {
                    rowan::NodeOrToken::Node(n) if n.kind() != SyntaxKind::ARG_LIST => {
                        receiver_text = Some(n.text().to_string());
                        receiver_expr = Some(n);
                        break;
                    }
                    rowan::NodeOrToken::Token(t)
                        if t.kind() == SyntaxKind::THIS_KW || t.kind() == SyntaxKind::SUPER_KW =>
                    {
                        receiver_text = Some(t.text().to_string());
                        break;
                    }
                    _ => {}
                }
            }
        }

        let method_name = if found_dot {
            let mut saw_dot = false;
            let mut method_name = None;

            for child in node.children_with_tokens() {
                match child {
                    rowan::NodeOrToken::Token(t) if t.kind() == SyntaxKind::DOT => {
                        saw_dot = true;
                    }
                    rowan::NodeOrToken::Node(n) if n.kind() == SyntaxKind::ARG_LIST => {
                        break;
                    }
                    rowan::NodeOrToken::Token(t) if saw_dot && t.kind().is_identifier() => {
                        method_name = Some(t.text().to_string());
                    }
                    _ => {}
                }
            }

            method_name
        } else {
            node.children()
                .find(|n| n.kind() == SyntaxKind::NAME_EXPR)
                .and_then(|name_expr| Self::extract_name_expr_identifier(&name_expr))
        };

        let method_name = method_name?;

        // Try to resolve receiver type
        let receiver_type = if let Some(receiver_expr) = receiver_expr {
            self.infer_receiver_expression_type(&receiver_expr, root, file_id)
                .or_else(|| {
                    receiver_text.as_deref().and_then(|receiver_text| {
                        self.infer_receiver_type_with_resolver(
                            receiver_text,
                            root,
                            offset,
                            source_text,
                            file_id,
                        )
                    })
                })
        } else if let Some(receiver_text) = receiver_text {
            self.infer_receiver_type_with_resolver(
                &receiver_text,
                root,
                offset,
                source_text,
                file_id,
            )
        } else {
            // Local method call: syntax establishes the nearest enclosing
            // nested/secondary type. Regex recovery is only for incomplete
            // trees that do not retain a declaration ancestor.
            self.infer_enclosing_class(node, source_text)
                .or_else(|| self.infer_current_class(source_text))
        };

        debug!(
            "Extracted: method='{}', receiver_type={:?}",
            method_name, receiver_type
        );

        Some((method_name, receiver_type, node.clone()))
    }

    /// Infer complex receiver expressions such as fluent method-call chains.
    fn infer_receiver_expression_type(
        &self,
        receiver: &SyntaxNode,
        root: &SyntaxNode,
        file_id: FileId,
    ) -> Option<Type> {
        let builder = ResolverBuilder::with_workspace(file_id, self.workspace_index.clone());
        let resolver = builder.build_from_syntax(root);
        let engine = TypeInferenceEngine::new(self.workspace_index.clone(), file_id);
        let inferred = engine.infer_expression(receiver, &resolver, None);
        (!matches!(inferred, Type::Unknown)).then_some(inferred)
    }

    fn extract_name_expr_identifier(node: &SyntaxNode) -> Option<String> {
        node.children_with_tokens().find_map(|child| match child {
            rowan::NodeOrToken::Token(t) if t.kind().is_identifier() => Some(t.text().to_string()),
            _ => None,
        })
    }

    /// Infer the type of a receiver expression using SymbolResolver
    fn infer_receiver_type_with_resolver(
        &self,
        receiver: &str,
        root: &SyntaxNode,
        offset: u32,
        source_text: &str,
        file_id: FileId,
    ) -> Option<Type> {
        // Build resolver
        let builder = ResolverBuilder::with_workspace(file_id, self.workspace_index.clone());
        let mut resolver = builder.build_from_syntax(root);

        // Find scope at cursor position
        let scope = resolver.find_scope_at_offset(offset)?;

        // Try to resolve the receiver as a variable
        if let Some(resolved) = resolver.resolve_in_scope(receiver, scope) {
            return Some(resolved.ty);
        }

        // Fallback to simple heuristic
        let pattern = format!(r"(\w+)\s+{}\s*=", regex::escape(receiver));
        if let Ok(re) = regex::Regex::new(&pattern) {
            if let Some(caps) = re.captures(source_text) {
                if let Some(type_name) = caps.get(1).map(|m| m.as_str().to_string()) {
                    // Try to resolve type name to FQN
                    return hyperion_semantics::type_parser::parse_type_string(
                        &self.resolve_type_name(&type_name, source_text),
                    );
                }
            }
        }

        // A receiver can itself be an imported class in a static invocation,
        // e.g. `Collections.singletonList(...)`.
        crate::navigation::import_resolver::resolve_class_fqn_via_imports(
            &self.workspace_index,
            file_id,
            receiver,
        )
        .ok()
        .and_then(|fqn| hyperion_semantics::type_parser::parse_type_string(&fqn))
    }

    /// Convert a Type to FQN
    fn type_to_fqn(&self, typ: &Type) -> Option<String> {
        match typ {
            Type::Class(class_type) => {
                if let Some(ref pkg) = class_type.package {
                    Some(format!("{}.{}", pkg, class_type.name))
                } else {
                    Some(class_type.name.to_string())
                }
            }
            _ => None,
        }
    }

    /// Resolve a simple type name to FQN using package context
    fn resolve_type_name(&self, type_name: &str, source_text: &str) -> String {
        // Extract package from source
        if let Some(caps) = PACKAGE_RE.captures(source_text) {
            if let Some(pkg) = caps.get(1) {
                // Try workspace lookup with package prefix
                let fqn_candidate = format!("{}.{}", pkg.as_str(), type_name);
                if self.workspace_index.get_symbol(&fqn_candidate).is_some() {
                    return fqn_candidate;
                }
            }
        }

        // Fallback: return simple name
        type_name.to_string()
    }

    /// Infer the current class (for local method calls)
    fn infer_current_class(&self, source_text: &str) -> Option<Type> {
        // Extract package and class name to build FQN
        let package = PACKAGE_RE
            .captures(source_text)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str());

        let class_name = CLASS_RE
            .captures(source_text)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str())?;

        // Build FQN
        let fqn = match package {
            Some(pkg) => Some(format!("{pkg}.{class_name}")),
            None => Some(class_name.to_string()),
        }?;
        self.receiver_type_for_fqn(&fqn)
    }

    fn infer_enclosing_class(&self, node: &SyntaxNode, source_text: &str) -> Option<Type> {
        let mut names = node
            .ancestors()
            .filter(|ancestor| {
                matches!(
                    ancestor.kind(),
                    SyntaxKind::CLASS_DECL
                        | SyntaxKind::INTERFACE_DECL
                        | SyntaxKind::ENUM_DECL
                        | SyntaxKind::RECORD_DECL
                )
            })
            .filter_map(|declaration| {
                declaration.children_with_tokens().find_map(|child| {
                    child
                        .as_token()
                        .filter(|token| token.kind() == SyntaxKind::IDENT)
                        .map(|token| token.text().to_string())
                })
            })
            .collect::<Vec<_>>();
        names.reverse();
        let class_name = names.join(".");
        if class_name.is_empty() {
            return None;
        }
        let package = PACKAGE_RE
            .captures(source_text)
            .and_then(|captures| captures.get(1))
            .map(|package| package.as_str());
        let fqn = package.map_or(class_name.clone(), |package| {
            format!("{package}.{class_name}")
        });
        self.receiver_type_for_fqn(&fqn)
    }

    fn receiver_type_for_fqn(&self, fqn: &str) -> Option<Type> {
        let arguments: Vec<String> = self
            .workspace_index
            .project_owner_type_arguments(fqn, &[], fqn)
            .map(|parameters| {
                parameters
                    .into_iter()
                    .map(|(parameter, _)| parameter.name.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let receiver = if arguments.is_empty() {
            fqn.to_string()
        } else {
            format!("{fqn}<{}>", arguments.join(", "))
        };
        hyperion_semantics::type_parser::parse_type_string(&receiver)
    }

    /// The index of the argument the cursor is in: the commas that separate
    /// the call's own arguments and end before the cursor. Commas inside
    /// type arguments, array initializers, nested calls, literals and
    /// comments are not children of the argument list, so they never count.
    fn active_argument_index(call: &SyntaxNode, offset: u32) -> u32 {
        let offset = rowan::TextSize::from(offset);
        call.children()
            .find(|child| child.kind() == SyntaxKind::ARG_LIST)
            .map_or(0, |arg_list| {
                arg_list
                    .children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .filter(|token| {
                        token.kind() == SyntaxKind::COMMA && token.text_range().end() <= offset
                    })
                    .count() as u32
            })
    }

    /// Arguments past the last parameter of a variable-arity method belong
    /// to that parameter (JLS 8.4.1, 15.12.2.4). Returns the index to report
    /// for the active signature and records it on each variable-arity one.
    fn clamp_to_varargs(
        signatures: &mut [SignatureInformation],
        active_signature: usize,
        active_parameter: u32,
    ) -> u32 {
        let mut reported = active_parameter;
        for (index, signature) in signatures.iter_mut().enumerate() {
            let count = signature.parameters.as_ref().map_or(0, Vec::len) as u32;
            if count > 0 && active_parameter >= count && Self::is_varargs(signature) {
                signature.active_parameter = Some(count - 1);
                if index == active_signature {
                    reported = count - 1;
                }
            }
        }
        reported
    }

    /// Whether the last parameter of the signature is declared `T...`.
    fn is_varargs(signature: &SignatureInformation) -> bool {
        signature
            .parameters
            .as_ref()
            .and_then(|parameters| parameters.last())
            .is_some_and(|last| match &last.label {
                ParameterLabel::Simple(text) => text.contains("..."),
                ParameterLabel::LabelOffsets([start, end]) => {
                    let units: Vec<u16> = signature.label.encode_utf16().collect();
                    units
                        .get(*start as usize..*end as usize)
                        .is_some_and(|slice| String::from_utf16_lossy(slice).contains("..."))
                }
            })
    }

    /// The overloads of `name` that the file's static imports bring into
    /// scope (JLS 7.5.3 and 7.5.4). Accessibility is decided by the import
    /// resolver, which hover and go-to-definition share.
    fn static_import_candidates(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Vec<(Arc<hyperion_workspace::Symbol>, SignatureInformation)> {
        let Some(imports) = self.workspace_index.get_imports(file_id) else {
            return Vec::new();
        };
        let resolver = hyperion_workspace::import_resolver::ImportResolver::new(
            &imports,
            &self.workspace_index,
        );
        let imported = resolver.resolve_static_callables(name);
        let wanted: std::collections::HashSet<&str> =
            imported.iter().map(|symbol| &*symbol.fqn).collect();
        let owners: std::collections::BTreeSet<&str> = imported
            .iter()
            .filter_map(|symbol| symbol.container.as_deref())
            .collect();
        owners
            .into_iter()
            .flat_map(|owner| self.get_method_signature_candidates(owner, &[], name))
            .filter(|(declaration, _)| wanted.contains(&*declaration.fqn))
            .collect()
    }

    /// The components of a record and the source ranges of its compact
    /// constructors, read from the declaration. `None` for anything that is
    /// not a record whose source is available.
    fn record_header(&self, record_fqn: &str) -> Option<RecordHeader> {
        let symbol = self.workspace_index.get_symbol(record_fqn)?;
        if symbol.kind != tower_lsp::lsp_types::SymbolKind::STRUCT {
            return None;
        }
        let definition = self
            .workspace_index
            .find_symbol_definition(&hyperion_workspace::SymbolTarget::for_symbol(&symbol))?;
        let root = self.txn.parse_file(definition.location.file_id).syntax();
        let record = root.descendants().find(|node| {
            node.kind() == SyntaxKind::RECORD_DECL
                && crate::inherited_members::type_declaration_fqn(node).as_deref()
                    == Some(record_fqn)
        })?;
        let components = record
            .children()
            .find(|node| node.kind() == SyntaxKind::PARAM_LIST)
            .map(|list| {
                list.children()
                    .filter(|node| node.kind() == SyntaxKind::PARAM)
                    .map(|param| {
                        param
                            .text()
                            .to_string()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .collect()
            })
            .unwrap_or_default();
        let compact_constructors = record
            .descendants()
            .filter(|node| {
                node.kind() == SyntaxKind::CONSTRUCTOR_DECL
                    && !node
                        .children()
                        .any(|child| child.kind() == SyntaxKind::PARAM_LIST)
            })
            .map(|node| {
                usize::from(node.text_range().start())..usize::from(node.text_range().end())
            })
            .collect();
        Some(RecordHeader {
            components,
            compact_constructors,
        })
    }

    /// The parameter types of a declaration with names, generics, qualifiers
    /// and annotations removed, so `java.util.List<String> xs` and `List ys`
    /// compare equal. Overloads differ by erasure (JLS 8.4.2).
    fn erased_parameter_types<S: AsRef<str>>(parameters: &[S]) -> Vec<String> {
        parameters
            .iter()
            .map(|parameter| {
                let parameter = parameter.as_ref().trim();
                let parameter = parameter.strip_prefix("vararg ").unwrap_or(parameter);
                let mut depth = 0_u32;
                let without_generics: String = parameter
                    .chars()
                    .filter(|character| match character {
                        '<' => {
                            depth += 1;
                            false
                        }
                        '>' => {
                            depth = depth.saturating_sub(1);
                            false
                        }
                        _ => depth == 0,
                    })
                    .collect();
                let declared_type = without_generics
                    .trim()
                    .rsplit_once(char::is_whitespace)
                    .map_or(without_generics.trim(), |(ty, _)| ty);
                let declared_type = declared_type
                    .rsplit(char::is_whitespace)
                    .next()
                    .unwrap_or("");
                declared_type
                    .rsplit('.')
                    .next()
                    .unwrap_or(declared_type)
                    .replace("...", "[]")
            })
            .collect()
    }

    /// Render every canonical overload candidate for signature help.
    fn get_method_signature_candidates(
        &self,
        class_fqn: &str,
        receiver_arguments: &[String],
        method_name: &str,
    ) -> Vec<(Arc<hyperion_workspace::Symbol>, SignatureInformation)> {
        self.workspace_index
            .find_projected_effective_methods_by_name(class_fqn, receiver_arguments, method_name)
            .into_iter()
            .filter_map(|method| {
                let signature = method.projection?;
                let symbol = method.definition.symbol;
                let return_type = signature.return_type.as_deref().unwrap_or("void");
                let parameter_declarations = signature.parameter_declarations();
                let params_str = parameter_declarations.join(", ");
                let type_params_str = if signature.type_parameters.is_empty() {
                    String::new()
                } else {
                    let parameters: Vec<_> = signature
                        .type_parameters
                        .iter()
                        .map(|parameter| {
                            if parameter.bounds.is_empty() {
                                parameter.name.to_string()
                            } else {
                                format!(
                                    "{} extends {}",
                                    parameter.name,
                                    parameter.bounds.join(" & ")
                                )
                            }
                        })
                        .collect();
                    format!("<{}> ", parameters.join(", "))
                };
                let label = format!("{type_params_str}{return_type} {method_name}({params_str})");
                let parameters = if signature.parameters.is_empty() {
                    Vec::new()
                } else {
                    self.parse_parameters(&params_str, &label)
                };
                let information = SignatureInformation {
                    label,
                    documentation: symbol.documentation.as_ref().map(|documentation| {
                        tower_lsp::lsp_types::Documentation::String(documentation.to_string())
                    }),
                    parameters: Some(parameters),
                    active_parameter: None,
                };
                Some((symbol, information))
            })
            .collect()
    }

    /// Get all constructor signatures for a class (handles overloads)
    fn get_constructor_signatures(&self, class_fqn: &str) -> Vec<SignatureInformation> {
        debug!("Getting constructor signatures for {}", class_fqn);

        let mut signatures = Vec::new();

        // Use get_constructors_for_class for O(1) lookup instead of O(N) search()
        let constructors = self.workspace_index.get_constructors_for_class(class_fqn);
        let declares_constructors = !constructors.is_empty();

        // Extract simple class name for display
        let simple_class_name = class_fqn
            .rsplit_once('.')
            .map_or(class_fqn, |(_, simple)| simple);

        // JLS 8.10.4: the canonical constructor of a record is implicit when it
        // is not declared, and a compact constructor declares it without
        // writing the parameters.
        let record = self.record_header(class_fqn);

        for symbol in constructors {
            if let Some(record) = &record {
                let declares_canonical = Self::erased_parameter_types(&symbol.parameters)
                    == Self::erased_parameter_types(&record.components);
                let is_compact = record
                    .compact_constructors
                    .iter()
                    .any(|range| range.contains(&(symbol.range.start as usize)));
                if declares_canonical || is_compact {
                    continue;
                }
            }
            // Build constructor signature: ClassName(params) or <T> ClassName(params)
            let params_str = symbol.parameters.join(", ");

            // Include type parameters for generic constructors
            let type_params_str = if symbol.type_parameters.is_empty() {
                String::new()
            } else {
                let params: Vec<_> = symbol
                    .type_parameters
                    .iter()
                    .map(|tp| {
                        if tp.bounds.is_empty() {
                            tp.name.to_string()
                        } else {
                            format!("{} extends {}", tp.name, tp.bounds.join(" & "))
                        }
                    })
                    .collect();
                format!("<{}> ", params.join(", "))
            };

            let label = format!("{type_params_str}{simple_class_name}({params_str})");

            // Parse parameters
            let parameters = if symbol.parameters.is_empty() {
                vec![]
            } else {
                self.parse_parameters(&params_str, &label)
            };

            signatures.push(SignatureInformation {
                label: label.clone(),
                documentation: symbol
                    .documentation
                    .as_ref()
                    .map(|doc| tower_lsp::lsp_types::Documentation::String(doc.to_string())),
                parameters: Some(parameters),
                active_parameter: None,
            });
        }

        if let Some(record) = &record {
            let params_str = record.components.join(", ");
            let label = format!("{simple_class_name}({params_str})");
            let parameters = if record.components.is_empty() {
                Vec::new()
            } else {
                self.parse_parameters(&params_str, &label)
            };
            signatures.insert(
                0,
                SignatureInformation {
                    label,
                    documentation: None,
                    parameters: Some(parameters),
                    active_parameter: None,
                },
            );
        }

        // JLS 8.8.9: a class that declares no constructor has the implicit
        // no-argument one, and JLS 15.9.5.1 gives an anonymous class that
        // implements an interface the same. A name that does not resolve to a
        // type has no constructors at all, so nothing is invented for it.
        if !declares_constructors {
            let implicit = self
                .workspace_index
                .get_symbol(class_fqn)
                .is_some_and(|symbol| {
                    matches!(
                        symbol.kind,
                        tower_lsp::lsp_types::SymbolKind::CLASS
                            | tower_lsp::lsp_types::SymbolKind::INTERFACE
                    )
                });
            if implicit {
                signatures.push(SignatureInformation {
                    label: format!("{simple_class_name}()"),
                    documentation: Some(tower_lsp::lsp_types::Documentation::String(
                        "Default constructor".to_string(),
                    )),
                    parameters: Some(vec![]),
                    active_parameter: None,
                });
            }
        }

        debug!(
            "Found {} constructor signature(s) for {}",
            signatures.len(),
            class_fqn
        );
        signatures
    }

    /// Parse parameter string like "String name, int age" into ParameterInformation
    ///
    /// BUG FIX: Now properly handles:
    /// 1. Sequential parameter searching (avoids duplicate offsets for same-type params)
    /// 2. Generic type parameters with commas (e.g., Map<String, Integer>)
    fn parse_parameters(&self, params_str: &str, full_label: &str) -> Vec<ParameterInformation> {
        let mut parameters = Vec::new();

        // Split by comma, respecting generic angle brackets
        let params = Self::split_parameters_respecting_generics(params_str);

        // Parameters start after the opening parenthesis; searching from the
        // start of the label would match the same text in the return type or
        // method name (`double abs(double a)`). Type parameters come before
        // the first `(`, so it is still the right one for generic methods.
        let mut search_start = full_label.find('(').map_or(0, |open| open + 1);

        for param in params {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }

            // Find where this parameter appears in the full label, starting from search_start
            // This ensures sequential parameters get correct, non-overlapping offsets
            if let Some(relative_start) = full_label[search_start..].find(param) {
                let start = search_start + relative_start;
                let end = start + param.len();
                // LSP offsets count UTF-16 code units, not UTF-8 bytes.
                let utf16_offset =
                    |byte_offset: usize| full_label[..byte_offset].encode_utf16().count() as u32;
                parameters.push(ParameterInformation {
                    label: ParameterLabel::LabelOffsets([utf16_offset(start), utf16_offset(end)]),
                    documentation: None,
                });
                // Move search_start past this parameter for next iteration
                search_start = end;
            } else {
                // Fallback: use string label
                parameters.push(ParameterInformation {
                    label: ParameterLabel::Simple(param.to_string()),
                    documentation: None,
                });
            }
        }

        parameters
    }

    /// Split parameter string by commas, respecting generic angle brackets.
    ///
    /// Handles cases like "List<String> items, Map<String, Integer> config"
    /// where naive split(',') would break on the comma inside Map<String, Integer>.
    fn split_parameters_respecting_generics(params_str: &str) -> Vec<&str> {
        let mut result = Vec::new();
        let mut start = 0;
        let mut angle_depth: i32 = 0;

        for (i, ch) in params_str.char_indices() {
            match ch {
                '<' => angle_depth += 1,
                '>' => angle_depth = angle_depth.saturating_sub(1),
                ',' if angle_depth == 0 => {
                    result.push(&params_str[start..i]);
                    start = i + 1; // Skip the comma
                }
                _ => {}
            }
        }

        // Add the last parameter (everything after last comma or entire string)
        if start < params_str.len() {
            result.push(&params_str[start..]);
        }

        result
    }
}
