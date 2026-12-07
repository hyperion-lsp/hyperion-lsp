// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Change Signature Refactoring
//!
//! Implements method signature modifications including:
//! - Rename method
//! - Add/remove/reorder parameters
//! - Change parameter types
//! - Update all call sites automatically
//!
//! # Safety Guarantees
//!
//! - Parameter validation (valid types and names)
//! - Call site discovery before changes
//! - Preview mode (compute edits without applying)
//! - Conflict detection (name collisions)
//!
//! # Example
//!
//! ```ignore
//! use hyperion_refactor::signature::{ChangeSignatureRefactoring, ParameterChange};
//!
//! // Find method signature
//! let signature = ChangeSignatureRefactoring::find_method_signature(
//!     &db, file_id, offset, &workspace_index
//! )?;
//!
//! // Apply parameter changes
//! let changes = ParameterChange::add_parameter(Parameter::new("newParam", "String"));
//! let edits = ChangeSignatureRefactoring::compute_signature_change(
//!     &db, &signature, changes, &workspace_index
//! )?;
//! ```

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_semantics::db::FileId;
use hyperion_workspace::{SymbolLocation, WorkspaceIndex};
use rowan::{TextRange, TextSize};
use std::sync::Arc;

/// Source language of a method or function declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignatureLanguage {
    /// Java method declaration (`ReturnType name(Type param)`).
    #[default]
    Java,
    /// Kotlin function declaration (`fun name(param: Type): ReturnType`).
    Kotlin,
}

/// A method parameter with its type and name
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    /// Parameter name
    pub name: String,
    /// Parameter type (as string, e.g., "String", "List<User>")
    pub type_name: String,
    /// Annotations on the parameter (e.g., "@NotNull")
    pub annotations: Vec<String>,
    /// Whether this is a varargs parameter
    pub is_varargs: bool,
    /// Optional Kotlin default value expression (without the leading `=`).
    pub default_expr: Option<String>,
    /// Text range of the parameter in the source
    pub range: Option<TextRange>,
}

impl Parameter {
    /// Create a new parameter with name and type
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_name: type_name.into(),
            annotations: Vec::new(),
            is_varargs: false,
            default_expr: None,
            range: None,
        }
    }

    /// Create a varargs parameter
    pub fn varargs(name: impl Into<String>, element_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_name: element_type.into(),
            annotations: Vec::new(),
            is_varargs: true,
            default_expr: None,
            range: None,
        }
    }

    /// Add an annotation to the parameter
    pub fn with_annotation(mut self, annotation: impl Into<String>) -> Self {
        self.annotations.push(annotation.into());
        self
    }

    /// Attach a Kotlin default value expression to the parameter.
    pub fn with_default_expr(mut self, expr: impl Into<String>) -> Self {
        self.default_expr = Some(expr.into());
        self
    }

    /// Format parameter for display in Java syntax (e.g., "@NotNull String name")
    pub fn format(&self) -> String {
        let mut parts = Vec::new();
        for ann in &self.annotations {
            parts.push(ann.clone());
        }
        if self.is_varargs {
            parts.push(format!("{}...", self.type_name));
        } else {
            parts.push(self.type_name.clone());
        }
        parts.push(self.name.clone());
        parts.join(" ")
    }

    /// Format parameter using either Java or Kotlin declaration syntax.
    pub fn format_for(&self, language: SignatureLanguage) -> String {
        match language {
            SignatureLanguage::Java => self.format(),
            SignatureLanguage::Kotlin => {
                let mut parts = Vec::new();
                for ann in &self.annotations {
                    parts.push(ann.clone());
                }
                if self.is_varargs {
                    parts.push("vararg".to_string());
                }
                let base = if self.type_name.is_empty() {
                    self.name.clone()
                } else {
                    format!("{}: {}", self.name, self.type_name)
                };
                if let Some(ref default_expr) = self.default_expr {
                    parts.push(format!("{base} = {default_expr}"));
                } else {
                    parts.push(base);
                }
                parts.join(" ")
            }
        }
    }
}

/// Represents a method signature extracted from source code
#[derive(Debug, Clone)]
pub struct MethodSignature {
    /// File containing the method
    pub file_id: FileId,
    /// Source language of the declaration
    pub language: SignatureLanguage,
    /// Fully qualified name of the method (e.g., "com.example.MyClass.myMethod")
    pub fqn: String,
    /// Simple method name
    pub name: String,
    /// Return type (e.g., "void", "String", "List<User>", "Unit")
    pub return_type: String,
    /// Text range of the return type, or of `void`
    pub return_type_range: Option<TextRange>,
    /// Method parameters in order
    pub parameters: Vec<Parameter>,
    /// Exception types thrown (e.g., ["IOException", "SQLException"])
    pub throws: Vec<String>,
    /// Modifiers (e.g., ["public", "static"])
    pub modifiers: Vec<String>,
    /// Generic type parameters (e.g., ["T", "U extends Comparable"])
    pub type_parameters: Vec<String>,
    /// Text range of the entire method declaration
    pub declaration_range: TextRange,
    /// Text range of just the parameter list (including parentheses)
    pub parameter_list_range: Option<TextRange>,
    /// Text range of just the method name
    pub name_range: Option<TextRange>,
}

impl MethodSignature {
    /// Format the full signature for display
    pub fn format(&self) -> String {
        let params = self
            .parameters
            .iter()
            .map(|p| p.format_for(self.language))
            .collect::<Vec<_>>()
            .join(", ");

        let type_params = if self.type_parameters.is_empty() {
            String::new()
        } else {
            format!("<{}> ", self.type_parameters.join(", "))
        };

        match self.language {
            SignatureLanguage::Java => {
                let throws = if self.throws.is_empty() {
                    String::new()
                } else {
                    format!(" throws {}", self.throws.join(", "))
                };

                format!(
                    "{}{} {}({}){}",
                    type_params, self.return_type, self.name, params, throws
                )
            }
            SignatureLanguage::Kotlin => {
                let return_suffix = if self.return_type.is_empty()
                    || (self.return_type == "Unit" && self.return_type_range.is_none())
                {
                    String::new()
                } else {
                    format!(": {}", self.return_type)
                };
                format!(
                    "fun {}{}({}){}",
                    type_params, self.name, params, return_suffix
                )
            }
        }
    }

    /// Get just the simple method name with parameters for display
    pub fn format_short(&self) -> String {
        let params = self
            .parameters
            .iter()
            .map(|p| p.format_for(self.language))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}({})", self.name, params)
    }
}

/// Represents a call site where a method is invoked
#[derive(Debug, Clone)]
pub struct CallSite {
    /// File containing the call
    pub file_id: FileId,
    /// Text range of the entire method invocation (excluding trailing lambda)
    pub invocation_range: TextRange,
    /// Text range of just the argument list (including parentheses, or empty for `foo { ... }`)
    pub argument_list_range: TextRange,
    /// Explicit type arguments between callee name and `(`, e.g. `"<String>"`
    pub type_args_text: String,
    /// Whether the call has an explicit `(...)` argument list
    pub has_parens: bool,
    /// Optional trailing lambda span (including leading whitespace between `)`/name and `{...}`)
    pub trailing_lambda_range: Option<TextRange>,
    /// Arguments passed at this call site (as source text)
    pub arguments: Vec<String>,
    /// Whether this is a constructor call (new Foo())
    pub is_constructor: bool,
    /// Whether this is a super() or this() call
    pub is_chained_constructor: bool,
}

/// Describes changes to be made to a method signature
#[derive(Debug, Clone, Default)]
pub struct SignatureChange {
    /// New method name (None = keep current)
    pub new_name: Option<String>,
    /// New return type (None = keep current)
    pub new_return_type: Option<String>,
    /// Parameters to add (index, parameter)
    pub add_parameters: Vec<(usize, Parameter)>,
    /// Indices of parameters to remove
    pub remove_parameters: Vec<usize>,
    /// New parameter order (maps old index -> new index)
    pub reorder_parameters: Option<Vec<usize>>,
    /// Parameters with changed types (index, new_type)
    pub change_types: Vec<(usize, String)>,
    /// Parameters with changed names (index, new_name)
    pub rename_parameters: Vec<(usize, String)>,
    /// Default values for new parameters at call sites
    pub default_values: Vec<String>,
}

impl SignatureChange {
    /// Create an empty change (no modifications)
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a new method name
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.new_name = Some(name.into());
        self
    }

    /// Add a parameter at the specified index
    pub fn add_parameter(
        mut self,
        index: usize,
        param: Parameter,
        default_value: impl Into<String>,
    ) -> Self {
        self.add_parameters.push((index, param));
        self.default_values.push(default_value.into());
        self
    }

    /// Remove the parameter at the specified index
    pub fn remove_parameter(mut self, index: usize) -> Self {
        self.remove_parameters.push(index);
        self
    }

    /// Rename a parameter
    pub fn rename_parameter(mut self, index: usize, new_name: impl Into<String>) -> Self {
        self.rename_parameters.push((index, new_name.into()));
        self
    }

    /// Change a parameter's type
    pub fn change_parameter_type(mut self, index: usize, new_type: impl Into<String>) -> Self {
        self.change_types.push((index, new_type.into()));
        self
    }

    /// Check if this change is empty (no modifications)
    pub fn is_empty(&self) -> bool {
        self.new_name.is_none()
            && self.new_return_type.is_none()
            && self.add_parameters.is_empty()
            && self.remove_parameters.is_empty()
            && self.reorder_parameters.is_none()
            && self.change_types.is_empty()
            && self.rename_parameters.is_empty()
    }
}

/// Represents an edit to apply for signature change
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureEdit {
    /// File to edit
    pub file_id: FileId,
    /// Range to replace
    pub range: TextRange,
    /// New text to insert
    pub new_text: String,
    /// Description of this edit
    pub description: String,
}

/// Errors that can occur during signature changes
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    /// No method found at the given position
    #[error("No method found at position")]
    MethodNotFound,

    /// Invalid new name for method or parameter
    #[error("Invalid identifier: {0}")]
    InvalidName(String),

    /// Parameter index out of bounds
    #[error("Parameter index {0} out of bounds (method has {1} parameters)")]
    ParameterIndexOutOfBounds(usize, usize),

    /// Duplicate parameter name
    #[error("Duplicate parameter name: {0}")]
    DuplicateParameterName(String),

    /// Cannot change signature of this kind of method
    #[error("Cannot change signature: {0}")]
    CannotChange(String),

    /// Missing default value for new parameter
    #[error("Missing default value for new parameter '{0}'")]
    MissingDefaultValue(String),

    /// Parse error extracting signature
    #[error("Failed to parse method signature")]
    ParseError,
}

/// Change Signature refactoring engine
pub struct ChangeSignatureRefactoring;

impl ChangeSignatureRefactoring {
    /// Extract method signature from AST at the given position
    ///
    /// Returns the method signature if cursor is on a method declaration.
    pub fn extract_signature_from_node(
        file_id: FileId,
        method_node: &SyntaxNode,
        containing_class: Option<&str>,
        package: Option<&str>,
    ) -> Result<MethodSignature, SignatureError> {
        if method_node.kind() != SyntaxKind::METHOD_DECL {
            return Err(SignatureError::MethodNotFound);
        }

        let mut name = String::new();
        let mut return_type = String::new();
        let mut parameters = Vec::new();
        let mut modifiers = Vec::new();
        let mut throws = Vec::new();
        let mut type_parameters = Vec::new();
        let mut return_type_range = None;
        let mut parameter_list_range = None;
        let mut name_range = None;

        for child in method_node.children_with_tokens() {
            match child.kind() {
                SyntaxKind::IDENT if name.is_empty() => {
                    if let Some(token) = child.as_token() {
                        name = token.text().to_string();
                        name_range = Some(token.text_range());
                    }
                }
                SyntaxKind::PRIMITIVE_TYPE
                | SyntaxKind::CLASS_TYPE
                | SyntaxKind::ARRAY_TYPE
                | SyntaxKind::VAR_TYPE
                | SyntaxKind::QUALIFIED_TYPE
                    if return_type.is_empty() =>
                {
                    return_type = child
                        .as_node()
                        .map(|n| n.text().to_string().trim().to_string())
                        .unwrap_or_default();
                    return_type_range = child.as_node().map(|n| n.text_range());
                }
                SyntaxKind::VOID_KW => {
                    return_type = "void".to_string();
                    return_type_range = child.as_token().map(|t| t.text_range());
                }
                SyntaxKind::PARAM_LIST => {
                    if let Some(node) = child.as_node() {
                        parameter_list_range = Some(node.text_range());
                        parameters = Self::extract_parameters(node);
                    }
                }
                SyntaxKind::THROWS_CLAUSE => {
                    if let Some(node) = child.as_node() {
                        throws = Self::extract_throws(node);
                    }
                }
                SyntaxKind::TYPE_PARAM_LIST => {
                    if let Some(node) = child.as_node() {
                        type_parameters = Self::extract_type_parameters(node);
                    }
                }
                SyntaxKind::PUBLIC_KW => modifiers.push("public".to_string()),
                SyntaxKind::PRIVATE_KW => modifiers.push("private".to_string()),
                SyntaxKind::PROTECTED_KW => modifiers.push("protected".to_string()),
                SyntaxKind::STATIC_KW => modifiers.push("static".to_string()),
                SyntaxKind::FINAL_KW => modifiers.push("final".to_string()),
                SyntaxKind::ABSTRACT_KW => modifiers.push("abstract".to_string()),
                SyntaxKind::SYNCHRONIZED_KW => modifiers.push("synchronized".to_string()),
                SyntaxKind::NATIVE_KW => modifiers.push("native".to_string()),
                _ => {}
            }
        }

        if name.is_empty() {
            return Err(SignatureError::ParseError);
        }

        // Build FQN
        let fqn = match (package, containing_class) {
            (Some(pkg), Some(cls)) => format!("{}.{}.{}", pkg, cls, name),
            (None, Some(cls)) => format!("{}.{}", cls, name),
            (Some(pkg), None) => format!("{}.{}", pkg, name),
            (None, None) => name.clone(),
        };

        Ok(MethodSignature {
            file_id,
            language: SignatureLanguage::Java,
            fqn,
            name,
            return_type,
            return_type_range,
            parameters,
            throws,
            modifiers,
            type_parameters,
            declaration_range: method_node.text_range(),
            parameter_list_range,
            name_range,
        })
    }

    /// Extract a Kotlin function signature from a `FUNCTION_DECL` CST node.
    pub fn extract_kotlin_signature_from_node(
        file_id: FileId,
        fn_node: &hyperion_kotlin::SyntaxNode,
        containing_class: Option<&str>,
        package: Option<&str>,
    ) -> Result<MethodSignature, SignatureError> {
        use hyperion_kotlin::SyntaxKind as K;

        if fn_node.kind() != K::FUNCTION_DECL {
            return Err(SignatureError::MethodNotFound);
        }

        let mut modifiers = Vec::new();
        // Check preceding sibling MODIFIERS (when parser attaches modifiers as a sibling)
        // as well as direct MODIFIERS child inside FUNCTION_DECL.
        let mut prev = fn_node.prev_sibling_or_token();
        while let Some(elem) = prev {
            if elem.kind().is_trivia() {
                prev = elem.prev_sibling_or_token();
                continue;
            }
            if let Some(mod_node) = elem.as_node().filter(|n| n.kind() == K::MODIFIERS) {
                Self::collect_kotlin_modifiers(mod_node, &mut modifiers);
            }
            break;
        }
        for child in fn_node.children() {
            if child.kind() == K::MODIFIERS {
                Self::collect_kotlin_modifiers(&child, &mut modifiers);
            }
        }

        let mut name = String::new();
        let mut name_range = None;
        let mut return_type = "Unit".to_string();
        let mut return_type_range = None;
        let mut parameters = Vec::new();
        let mut type_parameters = Vec::new();
        let mut parameter_list_range = None;

        let mut seen_fun_kw = false;
        let mut seen_param_list = false;
        let mut after_return_colon = false;

        for elem in fn_node.children_with_tokens() {
            let kind = elem.kind();
            if kind.is_trivia() {
                continue;
            }
            if !seen_param_list {
                match kind {
                    K::FUN_KW => {
                        seen_fun_kw = true;
                    }
                    K::TYPE_PARAMETER_LIST => {
                        if let Some(node) = elem.as_node() {
                            for tp in node.children() {
                                if tp.kind() == K::TYPE_PARAMETER {
                                    type_parameters.push(tp.text().to_string().trim().to_string());
                                }
                            }
                        }
                    }
                    K::DOT if seen_fun_kw => {
                        // Extension receiver precedes `.` — reset so the token after `.` wins.
                        name.clear();
                        name_range = None;
                    }
                    K::PARAMETER_LIST => {
                        seen_param_list = true;
                        if let Some(node) = elem.as_node() {
                            parameter_list_range = Some(node.text_range());
                            parameters = Self::extract_kotlin_parameters(node);
                        }
                    }
                    _ if seen_fun_kw => {
                        if let Some(token) = elem.as_token() {
                            if is_kotlin_name_token(token.kind()) {
                                name = token.text().to_string();
                                name_range = Some(token.text_range());
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                match kind {
                    K::COLON if !after_return_colon => {
                        after_return_colon = true;
                    }
                    K::BLOCK | K::EQ | K::WHERE_CLAUSE => break,
                    _ if after_return_colon => {
                        if let Some(node) = elem.as_node() {
                            return_type = node.text().to_string().trim().to_string();
                            return_type_range = Some(node.text_range());
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }

        if name.is_empty() {
            return Err(SignatureError::ParseError);
        }

        let clean_name = name.trim_matches('`').to_string();
        let fqn = match (package, containing_class) {
            (Some(pkg), Some(cls)) if !pkg.is_empty() => format!("{pkg}.{cls}.{clean_name}"),
            (_, Some(cls)) => format!("{cls}.{clean_name}"),
            (Some(pkg), None) if !pkg.is_empty() => format!("{pkg}.{clean_name}"),
            _ => clean_name.clone(),
        };

        Ok(MethodSignature {
            file_id,
            language: SignatureLanguage::Kotlin,
            fqn,
            name: clean_name,
            return_type,
            return_type_range,
            parameters,
            throws: Vec::new(),
            modifiers,
            type_parameters,
            declaration_range: fn_node.text_range(),
            parameter_list_range,
            name_range,
        })
    }

    fn collect_kotlin_modifiers(mod_node: &hyperion_kotlin::SyntaxNode, out: &mut Vec<String>) {
        use hyperion_kotlin::SyntaxKind as K;
        for elem in mod_node.children_with_tokens() {
            if let Some(tok) = elem.as_token() {
                if matches!(
                    tok.kind(),
                    K::PUBLIC_KW
                        | K::PRIVATE_KW
                        | K::PROTECTED_KW
                        | K::INTERNAL_KW
                        | K::OVERRIDE_KW
                        | K::OPEN_KW
                        | K::ABSTRACT_KW
                        | K::SUSPEND_KW
                        | K::INLINE_KW
                        | K::OPERATOR_KW
                        | K::INFIX_KW
                        | K::EXPECT_KW
                        | K::ACTUAL_KW
                ) {
                    out.push(tok.text().to_string());
                }
            }
        }
    }

    fn extract_kotlin_parameters(param_list: &hyperion_kotlin::SyntaxNode) -> Vec<Parameter> {
        use hyperion_kotlin::SyntaxKind as K;

        let mut params = Vec::new();
        for child in param_list.children() {
            if child.kind() != K::PARAMETER {
                continue;
            }
            let mut name = String::new();
            let mut type_name = String::new();
            let mut annotations = Vec::new();
            let mut is_varargs = false;
            let mut seen_colon = false;
            let mut eq_end: Option<usize> = None;

            for elem in child.children_with_tokens() {
                let kind = elem.kind();
                if kind.is_trivia() {
                    continue;
                }
                if eq_end.is_some() {
                    break;
                }
                if !seen_colon {
                    match kind {
                        K::ANNOTATION => {
                            if let Some(node) = elem.as_node() {
                                annotations.push(node.text().to_string().trim().to_string());
                            }
                        }
                        K::VARARG_KW => {
                            is_varargs = true;
                        }
                        K::NOINLINE_KW | K::CROSSINLINE_KW | K::VAL_KW | K::VAR_KW => {}
                        K::COLON => {
                            seen_colon = true;
                        }
                        _ => {
                            if let Some(tok) = elem.as_token() {
                                if is_kotlin_name_token(tok.kind()) {
                                    name = tok.text().to_string();
                                }
                            }
                        }
                    }
                } else {
                    match kind {
                        K::EQ => {
                            if let Some(tok) = elem.as_token() {
                                let param_start = usize::from(child.text_range().start());
                                eq_end = Some(usize::from(tok.text_range().end()) - param_start);
                            }
                        }
                        _ if type_name.is_empty() => {
                            if let Some(node) = elem.as_node() {
                                type_name = node.text().to_string().trim().to_string();
                            }
                        }
                        _ => {}
                    }
                }
            }

            let default_expr = eq_end.and_then(|offset| {
                let full = child.text().to_string();
                let tail = full.get(offset..)?.trim();
                (!tail.is_empty()).then(|| tail.to_string())
            });

            if !name.is_empty() {
                params.push(Parameter {
                    name,
                    type_name,
                    annotations,
                    is_varargs,
                    default_expr,
                    range: Some(child.text_range()),
                });
            }
        }
        params
    }

    /// Extract parameters from a PARAM_LIST node
    fn extract_parameters(param_list: &SyntaxNode) -> Vec<Parameter> {
        let mut params = Vec::new();

        for child in param_list.children() {
            if child.kind() == SyntaxKind::PARAM {
                let mut name = String::new();
                let mut type_name = String::new();
                let mut annotations = Vec::new();
                let mut is_varargs = false;

                for param_child in child.children_with_tokens() {
                    match param_child.kind() {
                        SyntaxKind::IDENT => {
                            if let Some(token) = param_child.as_token() {
                                name = token.text().to_string();
                            }
                        }
                        SyntaxKind::PRIMITIVE_TYPE
                        | SyntaxKind::CLASS_TYPE
                        | SyntaxKind::ARRAY_TYPE
                        | SyntaxKind::VAR_TYPE
                        | SyntaxKind::QUALIFIED_TYPE => {
                            if let Some(node) = param_child.as_node() {
                                type_name = node.text().to_string().trim().to_string();
                            }
                        }
                        SyntaxKind::ELLIPSIS => {
                            is_varargs = true;
                        }
                        SyntaxKind::ANNOTATION => {
                            if let Some(node) = param_child.as_node() {
                                annotations.push(node.text().to_string().trim().to_string());
                            }
                        }
                        _ => {}
                    }
                }

                if !name.is_empty() {
                    params.push(Parameter {
                        name,
                        type_name,
                        annotations,
                        is_varargs,
                        default_expr: None,
                        range: Some(child.text_range()),
                    });
                }
            }
        }

        params
    }

    /// Extract exception types from a THROWS_CLAUSE node
    fn extract_throws(throws_node: &SyntaxNode) -> Vec<String> {
        let mut throws = Vec::new();
        for child in throws_node.children() {
            if child.kind() == SyntaxKind::CLASS_TYPE || child.kind() == SyntaxKind::QUALIFIED_TYPE
            {
                throws.push(child.text().to_string());
            }
        }
        throws
    }

    /// Extract type parameters from a TYPE_PARAM_LIST node
    fn extract_type_parameters(type_params: &SyntaxNode) -> Vec<String> {
        let mut params = Vec::new();
        for child in type_params.children() {
            if child.kind() == SyntaxKind::TYPE_PARAM {
                params.push(child.text().to_string());
            }
        }
        params
    }

    /// Validate a signature change
    pub fn validate_change(
        signature: &MethodSignature,
        change: &SignatureChange,
    ) -> Result<(), SignatureError> {
        // Validate new method name
        if let Some(ref new_name) = change.new_name {
            if !is_valid_identifier(new_name, signature.language) {
                return Err(SignatureError::InvalidName(new_name.clone()));
            }
        }

        // A change is edited at its source range. A missing range is refused here, so no
        // edit is silently skipped.
        if change.new_name.is_some() && signature.name_range.is_none() {
            return Err(SignatureError::CannotChange(
                "the method name's source range is unknown".to_string(),
            ));
        }
        if Self::changes_parameters(change) && signature.parameter_list_range.is_none() {
            return Err(SignatureError::CannotChange(
                "the parameter list's source range is unknown".to_string(),
            ));
        }
        let can_insert_kotlin_return_type = signature.language == SignatureLanguage::Kotlin
            && signature.parameter_list_range.is_some();
        if change
            .new_return_type
            .as_ref()
            .is_some_and(|ty| *ty != signature.return_type)
            && signature.return_type_range.is_none()
            && !can_insert_kotlin_return_type
        {
            return Err(SignatureError::CannotChange(
                "the return type's source range is unknown".to_string(),
            ));
        }

        // Validate parameter indices
        let param_count = signature.parameters.len();
        for idx in &change.remove_parameters {
            if *idx >= param_count {
                return Err(SignatureError::ParameterIndexOutOfBounds(*idx, param_count));
            }
        }

        for (idx, _) in &change.change_types {
            if *idx >= param_count {
                return Err(SignatureError::ParameterIndexOutOfBounds(*idx, param_count));
            }
        }

        for (idx, new_name) in &change.rename_parameters {
            if *idx >= param_count {
                return Err(SignatureError::ParameterIndexOutOfBounds(*idx, param_count));
            }
            if !is_valid_identifier(new_name, signature.language) {
                return Err(SignatureError::InvalidName(new_name.clone()));
            }
        }

        for (_, param) in &change.add_parameters {
            if !is_valid_identifier(&param.name, signature.language) {
                return Err(SignatureError::InvalidName(param.name.clone()));
            }
        }

        let removed: std::collections::HashSet<usize> =
            change.remove_parameters.iter().copied().collect();
        let surviving_count = param_count.saturating_sub(removed.len());

        if let Some(ref new_order) = change.reorder_parameters {
            let mut seen_order = std::collections::HashSet::with_capacity(new_order.len());
            for &idx in new_order {
                if idx >= surviving_count {
                    return Err(SignatureError::ParameterIndexOutOfBounds(
                        idx,
                        surviving_count,
                    ));
                }
                if !seen_order.insert(idx) {
                    return Err(SignatureError::CannotChange(
                        "reorder_parameters contains duplicate indices".to_string(),
                    ));
                }
            }
            if new_order.len() != surviving_count {
                return Err(SignatureError::CannotChange(
                    "reorder_parameters must be a permutation of the remaining parameters"
                        .to_string(),
                ));
            }
        }

        // Check for duplicate parameter names in final result
        let mut final_names: Vec<String> = signature
            .parameters
            .iter()
            .enumerate()
            .filter(|(i, _)| !removed.contains(i))
            .map(|(i, p)| {
                change
                    .rename_parameters
                    .iter()
                    .find(|(idx, _)| *idx == i)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| p.name.clone())
            })
            .collect();

        for (_, param) in &change.add_parameters {
            final_names.push(param.name.clone());
        }

        // Check for duplicates
        let mut seen = std::collections::HashSet::new();
        for name in &final_names {
            if !seen.insert(name.clone()) {
                return Err(SignatureError::DuplicateParameterName(name.clone()));
            }
        }

        Ok(())
    }

    /// Compute the new parameter list text after applying changes
    pub fn compute_new_parameter_list(
        signature: &MethodSignature,
        change: &SignatureChange,
    ) -> String {
        // Start with existing parameters
        let mut params: Vec<Parameter> = signature.parameters.clone();

        // Apply renames
        for (idx, new_name) in &change.rename_parameters {
            if let Some(param) = params.get_mut(*idx) {
                param.name = new_name.clone();
            }
        }

        // Apply type changes
        for (idx, new_type) in &change.change_types {
            if let Some(param) = params.get_mut(*idx) {
                param.type_name = new_type.clone();
            }
        }

        // Remove parameters (deduplicated, in reverse order to preserve indices)
        let mut remove_indices: Vec<_> = change.remove_parameters.clone();
        remove_indices.sort_by(|a, b| b.cmp(a));
        remove_indices.dedup();
        for idx in remove_indices {
            if idx < params.len() {
                params.remove(idx);
            }
        }

        // Apply reordering to surviving parameters before inserting new ones
        // (matching `compute_call_site_edit`).
        if let Some(ref new_order) = change.reorder_parameters {
            let old_params = params.clone();
            params.clear();
            for &idx in new_order {
                if idx < old_params.len() {
                    params.push(old_params[idx].clone());
                }
            }
        }

        // Add new parameters at their target positions
        for (idx, param) in &change.add_parameters {
            let insert_idx = (*idx).min(params.len());
            params.insert(insert_idx, param.clone());
        }

        // Format the parameter list
        let param_strs: Vec<String> = params
            .iter()
            .map(|p| p.format_for(signature.language))
            .collect();
        format!("({})", param_strs.join(", "))
    }

    /// Whether the change adds, removes, reorders, retypes or renames any parameter.
    fn changes_parameters(change: &SignatureChange) -> bool {
        !change.add_parameters.is_empty()
            || !change.remove_parameters.is_empty()
            || !change.change_types.is_empty()
            || !change.rename_parameters.is_empty()
            || change.reorder_parameters.is_some()
    }

    /// Compute edits for signature change at declaration site
    pub fn compute_declaration_edits(
        signature: &MethodSignature,
        change: &SignatureChange,
    ) -> Vec<SignatureEdit> {
        let mut edits = Vec::new();

        // Edit the return type if it changes
        if let Some(ref new_return_type) = change.new_return_type {
            if *new_return_type != signature.return_type {
                if let Some(range) = signature.return_type_range {
                    edits.push(SignatureEdit {
                        file_id: signature.file_id,
                        range,
                        new_text: new_return_type.clone(),
                        description: format!("Change return type to '{}'", new_return_type),
                    });
                } else if signature.language == SignatureLanguage::Kotlin {
                    if let Some(param_range) = signature.parameter_list_range {
                        edits.push(SignatureEdit {
                            file_id: signature.file_id,
                            range: TextRange::empty(param_range.end()),
                            new_text: format!(": {new_return_type}"),
                            description: format!("Add return type '{}'", new_return_type),
                        });
                    }
                }
            }
        }

        // Edit method name if changed
        if let Some(ref new_name) = change.new_name {
            if let Some(name_range) = signature.name_range {
                edits.push(SignatureEdit {
                    file_id: signature.file_id,
                    range: name_range,
                    new_text: new_name.clone(),
                    description: format!("Rename method to '{}'", new_name),
                });
            }
        }

        // Edit parameter list if any parameter changes
        if Self::changes_parameters(change) {
            if let Some(param_range) = signature.parameter_list_range {
                let new_params = Self::compute_new_parameter_list(signature, change);
                edits.push(SignatureEdit {
                    file_id: signature.file_id,
                    range: param_range,
                    new_text: new_params,
                    description: "Update parameter list".to_string(),
                });
            }
        }

        edits
    }

    /// Compute edits for a single call site
    pub fn compute_call_site_edit(
        call_site: &CallSite,
        signature: &MethodSignature,
        change: &SignatureChange,
    ) -> Option<SignatureEdit> {
        let removed_set: std::collections::HashSet<usize> =
            change.remove_parameters.iter().copied().collect();

        // Determine if the trailing lambda (when present) corresponds to the last parameter
        // and is being removed.
        let last_param_idx = signature.parameters.len().checked_sub(1);
        let trailing_lambda_removed = call_site.trailing_lambda_range.is_some()
            && last_param_idx.is_some_and(|idx| removed_set.contains(&idx));

        // Build new argument list (supporting Kotlin named arguments when calling a Kotlin fn).
        let supports_named_args = signature.language == SignatureLanguage::Kotlin;
        let has_named_args = supports_named_args
            && call_site.arguments.iter().any(|arg| {
                split_named_argument(arg)
                    .is_some_and(|(name, _)| signature.parameters.iter().any(|p| p.name == name))
            });

        let args = if has_named_args {
            Self::transform_kotlin_named_arguments(&call_site.arguments, signature, change)
        } else {
            let mut args = call_site.arguments.clone();

            // Apply removals (deduplicated, in reverse order)
            let mut remove_indices: Vec<_> = change.remove_parameters.clone();
            remove_indices.sort_by(|a, b| b.cmp(a));
            remove_indices.dedup();
            for idx in remove_indices {
                if idx < args.len() {
                    args.remove(idx);
                }
            }

            // Apply reordering if specified
            if let Some(ref new_order) = change.reorder_parameters {
                let old_args = args.clone();
                args.clear();
                for &idx in new_order {
                    if idx < old_args.len() {
                        args.push(old_args[idx].clone());
                    }
                }
            }

            // Add new parameters with default values
            for (i, (idx, _param)) in change.add_parameters.iter().enumerate() {
                let default_value = change
                    .default_values
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| "null".to_string());
                let insert_idx = (*idx).min(args.len());
                args.insert(insert_idx, default_value);
            }

            args
        };

        let args_changed = args != call_site.arguments;
        if !args_changed && change.new_name.is_none() && !trailing_lambda_removed {
            return None;
        }

        // Format the argument list: for `foo { ... }` (no parens), omit `()` if no args were added
        // and the trailing lambda stays intact.
        let need_parens = call_site.has_parens || !args.is_empty() || trailing_lambda_removed;
        let new_args = if need_parens {
            format!("({})", args.join(", "))
        } else {
            String::new()
        };

        let effective_end = if trailing_lambda_removed {
            call_site
                .trailing_lambda_range
                .map_or(call_site.invocation_range.end(), |r| r.end())
        } else {
            call_site.invocation_range.end()
        };

        let (range, new_text) = if let Some(new_name) = &change.new_name {
            (
                TextRange::new(call_site.invocation_range.start(), effective_end),
                format!("{new_name}{}{new_args}", call_site.type_args_text),
            )
        } else {
            (
                TextRange::new(call_site.argument_list_range.start(), effective_end),
                new_args,
            )
        };

        Some(SignatureEdit {
            file_id: call_site.file_id,
            range,
            new_text,
            description: format!("Update call to {}", signature.name),
        })
    }

    /// Transform a Kotlin call-site argument list that contains one or more named
    /// arguments (`param = expr`). Preserves named syntax, updates renamed labels,
    /// drops removed parameters, reorders cleanly, and uses named syntax when
    /// inserting after a named argument.
    fn transform_kotlin_named_arguments(
        raw_args: &[String],
        signature: &MethodSignature,
        change: &SignatureChange,
    ) -> Vec<String> {
        let removed: std::collections::HashSet<usize> =
            change.remove_parameters.iter().copied().collect();
        let renamed: std::collections::HashMap<usize, &str> = change
            .rename_parameters
            .iter()
            .map(|(idx, name)| (*idx, name.as_str()))
            .collect();

        // Map each original argument to (Option<orig_param_idx>, is_named, value_or_raw).
        #[derive(Clone)]
        struct MappedArg {
            orig_idx: Option<usize>,
            named: Option<String>,
            value: String,
        }

        let mut mapped: Vec<MappedArg> = Vec::with_capacity(raw_args.len());
        for (pos, raw) in raw_args.iter().enumerate() {
            if let Some((label, value)) = split_named_argument(raw) {
                if let Some(orig_idx) = signature.parameters.iter().position(|p| p.name == label) {
                    let effective_label =
                        renamed.get(&orig_idx).copied().unwrap_or(label).to_string();
                    mapped.push(MappedArg {
                        orig_idx: Some(orig_idx),
                        named: Some(effective_label),
                        value: value.to_string(),
                    });
                    continue;
                }
            }
            mapped.push(MappedArg {
                orig_idx: (pos < signature.parameters.len()).then_some(pos),
                named: None,
                value: raw.clone(),
            });
        }

        // Drop arguments for removed parameters.
        mapped.retain(|arg| arg.orig_idx.is_none_or(|idx| !removed.contains(&idx)));

        // Compute surviving original parameter indices in order (before reorder).
        let surviving_orig: Vec<usize> = (0..signature.parameters.len())
            .filter(|idx| !removed.contains(idx))
            .collect();

        // Reorder surviving arguments if requested.
        if let Some(ref new_order) = change.reorder_parameters {
            // Map orig_idx -> new position among surviving parameters.
            let mut new_rank: std::collections::HashMap<usize, usize> =
                std::collections::HashMap::new();
            for (new_pos, &surv_idx) in new_order.iter().enumerate() {
                if let Some(&orig_idx) = surviving_orig.get(surv_idx) {
                    new_rank.insert(orig_idx, new_pos);
                }
            }
            mapped.sort_by_key(|arg| {
                arg.orig_idx
                    .and_then(|orig| new_rank.get(&orig).copied())
                    .unwrap_or(usize::MAX)
            });
        }

        let mut formatted: Vec<(bool, String)> = mapped
            .into_iter()
            .map(|arg| match arg.named {
                Some(label) => (true, format!("{label} = {}", arg.value)),
                None => (false, arg.value),
            })
            .collect();

        // Insert newly added parameters; if any argument at or before the insertion point
        // is named (or all existing arguments are named), emit `name = default` so Kotlin
        // never gets a positional argument after a named one.
        for (i, (idx, param)) in change.add_parameters.iter().enumerate() {
            let default_value = change
                .default_values
                .get(i)
                .cloned()
                .unwrap_or_else(|| "null".to_string());
            let insert_idx = (*idx).min(formatted.len());
            let preceded_by_named = formatted[..insert_idx]
                .iter()
                .any(|(is_named, _)| *is_named);
            let all_named = !formatted.is_empty() && formatted.iter().all(|(n, _)| *n);
            if preceded_by_named || all_named {
                formatted.insert(
                    insert_idx,
                    (true, format!("{} = {default_value}", param.name)),
                );
            } else {
                formatted.insert(insert_idx, (false, default_value));
            }
        }

        formatted.into_iter().map(|(_, text)| text).collect()
    }

    /// Find call sites using the legacy best-effort usage snapshot.
    ///
    /// Returns the call sites and the number of usages that could not be read as one,
    /// such as a method reference or a usage whose file has no source.
    pub fn find_call_sites<F>(
        signature: &MethodSignature,
        index: &WorkspaceIndex,
        get_source: F,
    ) -> (Vec<CallSite>, usize)
    where
        F: Fn(FileId) -> Option<Arc<String>>,
    {
        let mut unresolved = 0;
        let sites = index
            .find_usages(&signature.fqn)
            .into_iter()
            .filter_map(|usage| {
                let site = get_source(usage.file_id)
                    .and_then(|source| Self::extract_call_site_from_usage(&usage, &source));
                if site.is_none() {
                    unresolved += 1;
                }
                site
            })
            .collect();
        (sites, unresolved)
    }

    /// Extract a CallSite from a SymbolLocation usage
    ///
    /// The usage range points to the method name. We need to find the
    /// argument list (or Kotlin trailing lambda / explicit type args) that follows it.
    fn extract_call_site_from_usage(usage: &SymbolLocation, source: &str) -> Option<CallSite> {
        Self::extract_call_site_from_range(usage.file_id, usage.range, source)
    }

    fn extract_call_site_from_range(
        file_id: FileId,
        name_range: hyperion_workspace::TextRange,
        source: &str,
    ) -> Option<CallSite> {
        let name_end: usize = name_range.end as usize;
        let remaining = source.get(name_end..)?;

        // Detect constructor vs normal call
        let is_constructor = {
            let before_name: usize = name_range.start as usize;
            let prefix = source.get(..before_name).unwrap_or("");
            let trimmed = prefix.trim_end();
            trimmed.ends_with("new")
        };

        // Detect super() or this() call
        let is_chained_constructor = {
            let name_str = source
                .get(name_range.start as usize..name_range.end as usize)
                .unwrap_or("");
            name_str == "super" || name_str == "this"
        };

        // Optional explicit type arguments before `(` or `{`, e.g. `parse<Int>(raw)` or `build<Foo> { ... }`.
        let (type_args_end, type_args_text) = match skip_balanced_type_args(remaining) {
            Some(end) => (end, remaining[..end].to_string()),
            None => (0, String::new()),
        };
        let after_type_args = remaining.get(type_args_end..)?;

        // Case 1: standard `(...)` argument list, optionally followed by a Kotlin trailing lambda `{ ... }`.
        if let Some(paren_rel) = next_argument_list_start(after_type_args) {
            let arg_start = name_end + type_args_end + paren_rel;
            let (paren_len, arguments) = Self::parse_argument_list(&after_type_args[paren_rel..])?;
            let arg_end = arg_start + paren_len;

            let trailing_lambda_range = source
                .get(arg_end..)
                .and_then(|after_paren| scan_trailing_lambda(after_paren, arg_end));

            return Some(CallSite {
                file_id,
                invocation_range: TextRange::new(
                    TextSize::new(name_range.start),
                    TextSize::new(arg_end as u32),
                ),
                argument_list_range: TextRange::new(
                    TextSize::new(arg_start as u32),
                    TextSize::new(arg_end as u32),
                ),
                type_args_text,
                has_parens: true,
                trailing_lambda_range,
                arguments,
                is_constructor,
                is_chained_constructor,
            });
        }

        // Case 2: Kotlin trailing-lambda-only call without parentheses: `foo { ... }` or `foo<T> { ... }`.
        let after_type_args_abs = name_end + type_args_end;
        let trailing_lambda_range = scan_trailing_lambda(after_type_args, after_type_args_abs)?;

        Some(CallSite {
            file_id,
            invocation_range: TextRange::new(
                TextSize::new(name_range.start),
                TextSize::new(after_type_args_abs as u32),
            ),
            argument_list_range: TextRange::empty(TextSize::new(after_type_args_abs as u32)),
            type_args_text,
            has_parens: false,
            trailing_lambda_range: Some(trailing_lambda_range),
            arguments: Vec::new(),
            is_constructor,
            is_chained_constructor,
        })
    }

    /// Parse an argument list starting with '(' and return (end_offset, arguments)
    ///
    /// Handles nested parentheses, braces, brackets, strings, text blocks,
    /// char literals, and Java/Kotlin line/block comments.
    fn parse_argument_list(s: &str) -> Option<(usize, Vec<String>)> {
        if !s.starts_with('(') {
            return None;
        }

        let bytes = s.as_bytes();
        let mut paren_depth: usize = 0;
        let mut brace_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        let mut args = Vec::new();
        let mut current_arg_start = 1; // Skip opening paren
        let mut i = 0;
        let mut in_string = false;
        let mut in_text_block = false;
        let mut in_char = false;

        while i < bytes.len() {
            let b = bytes[i];

            if in_text_block {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                    in_text_block = false;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }

            // Handle escape sequences in strings/chars
            if (in_string || in_char) && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }

            // Handle string literals and text blocks
            if b == b'"' && !in_char {
                if !in_string && bytes.get(i..i + 3) == Some(b"\"\"\"") {
                    in_text_block = true;
                    i += 3;
                    continue;
                }
                in_string = !in_string;
                i += 1;
                continue;
            }

            // Handle char literals
            if b == b'\'' && !in_string {
                in_char = !in_char;
                i += 1;
                continue;
            }

            // Skip content inside strings/chars
            if in_string || in_char {
                i += 1;
                continue;
            }

            // Skip line comments
            if bytes.get(i..i + 2) == Some(b"//") {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }

            // Skip block comments
            if bytes.get(i..i + 2) == Some(b"/*") {
                i += 2;
                let close = bytes
                    .get(i..)?
                    .windows(2)
                    .position(|window| window == b"*/")?;
                i += close + 2;
                continue;
            }

            match b {
                b'(' => {
                    paren_depth += 1;
                }
                b')' => {
                    if paren_depth == 1 && brace_depth == 0 && bracket_depth == 0 {
                        // End of argument list
                        let arg = s[current_arg_start..i].trim();
                        if !arg.is_empty() {
                            args.push(arg.to_string());
                        }
                        return Some((i + 1, args));
                    }
                    paren_depth = paren_depth.saturating_sub(1);
                }
                b'{' => {
                    brace_depth += 1;
                }
                b'}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                }
                b'[' => {
                    bracket_depth += 1;
                }
                b']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                }
                b',' if paren_depth == 1 && brace_depth == 0 && bracket_depth == 0 => {
                    // Argument separator at top level
                    let arg = s[current_arg_start..i].trim();
                    args.push(arg.to_string());
                    current_arg_start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }

        None // Unclosed parentheses
    }

    /// Assemble declaration and call-site edits using the historical
    /// best-effort usage snapshot.
    pub fn compute_all_edits<F>(
        signature: &MethodSignature,
        change: &SignatureChange,
        index: &WorkspaceIndex,
        get_source: F,
    ) -> Result<Vec<SignatureEdit>, SignatureError>
    where
        F: Fn(FileId) -> Option<Arc<String>>,
    {
        Self::validate_change(signature, change)?;

        let (mut call_sites, unresolved) = Self::find_call_sites(signature, index, &get_source);
        // A usage that cannot be rewritten would keep calling the old signature. A change
        // that renames or reshapes the callee is refused rather than applied in part.
        let reshapes_callers = change.new_name.is_some() || Self::changes_parameters(change);
        if unresolved > 0 && reshapes_callers {
            return Err(SignatureError::CannotChange(format!(
                "{unresolved} usage(s) cannot be rewritten, such as a method reference"
            )));
        }

        let mut edits = Self::compute_declaration_edits(signature, change);
        edits.extend(Self::compute_call_site_edits(
            &mut call_sites,
            signature,
            change,
            &get_source,
        ));
        Ok(edits)
    }

    /// Assemble declaration and call-site edits from an explicit, overload-safe
    /// list of resolved usage locations (e.g. from `find_current_usages_for_symbol_targets`).
    pub fn compute_all_edits_for_usages<F>(
        signature: &MethodSignature,
        change: &SignatureChange,
        usages: &[SymbolLocation],
        get_source: F,
    ) -> Result<Vec<SignatureEdit>, SignatureError>
    where
        F: Fn(FileId) -> Option<Arc<String>>,
    {
        Self::validate_change(signature, change)?;

        let mut call_sites = Vec::with_capacity(usages.len());
        let mut unresolved = 0usize;
        for usage in usages {
            let site = get_source(usage.file_id)
                .and_then(|source| Self::extract_call_site_from_usage(usage, &source));
            match site {
                Some(call_site) => call_sites.push(call_site),
                None => unresolved += 1,
            }
        }

        let reshapes_callers = change.new_name.is_some() || Self::changes_parameters(change);
        if unresolved > 0 && reshapes_callers {
            return Err(SignatureError::CannotChange(format!(
                "{unresolved} usage(s) cannot be rewritten, such as a method reference"
            )));
        }

        let mut edits = Self::compute_declaration_edits(signature, change);
        edits.extend(Self::compute_call_site_edits(
            &mut call_sites,
            signature,
            change,
            &get_source,
        ));
        Ok(edits)
    }

    fn compute_call_site_edits<F>(
        call_sites: &mut [CallSite],
        signature: &MethodSignature,
        change: &SignatureChange,
        get_source: &F,
    ) -> Vec<SignatureEdit>
    where
        F: Fn(FileId) -> Option<Arc<String>>,
    {
        // Process call sites innermost-first so nested/recursive calls (e.g. `foo(foo(1))`)
        // compose cleanly into a single non-overlapping edit rather than emitting
        // overlapping ranges in the same file.
        call_sites.sort_by_key(|site| (site.invocation_range.len(), site.invocation_range.start()));

        let mut call_edits: Vec<SignatureEdit> = Vec::new();
        for call_site in call_sites.iter() {
            let target_range = if change.new_name.is_some() {
                call_site.invocation_range
            } else {
                call_site.argument_list_range
            };

            let contained_indices: Vec<usize> = call_edits
                .iter()
                .enumerate()
                .filter(|(_, existing)| {
                    existing.file_id == call_site.file_id
                        && target_range.start() <= existing.range.start()
                        && existing.range.end() <= target_range.end()
                })
                .map(|(idx, _)| idx)
                .collect();

            let effective_site = if contained_indices.is_empty() {
                call_site.clone()
            } else if let Some(source) = get_source(call_site.file_id) {
                let arg_start: usize = call_site.argument_list_range.start().into();
                let arg_end: usize = call_site.argument_list_range.end().into();
                if let Some(arg_slice) = source.get(arg_start..arg_end) {
                    let mut rewritten_args = arg_slice.to_string();
                    let mut inner_edits: Vec<&SignatureEdit> = contained_indices
                        .iter()
                        .map(|&idx| &call_edits[idx])
                        .filter(|edit| {
                            let s: usize = edit.range.start().into();
                            let e: usize = edit.range.end().into();
                            s >= arg_start && e <= arg_end
                        })
                        .collect();
                    inner_edits.sort_by_key(|a| std::cmp::Reverse(a.range.start()));
                    for inner in inner_edits {
                        let rel_start = usize::from(inner.range.start()) - arg_start;
                        let rel_end = usize::from(inner.range.end()) - arg_start;
                        rewritten_args.replace_range(rel_start..rel_end, &inner.new_text);
                    }
                    let mut composed = call_site.clone();
                    if let Some((_, new_args)) = Self::parse_argument_list(&rewritten_args) {
                        composed.arguments = new_args;
                    }
                    composed
                } else {
                    call_site.clone()
                }
            } else {
                call_site.clone()
            };

            if let Some(edit) = Self::compute_call_site_edit(&effective_site, signature, change) {
                for &idx in contained_indices.iter().rev() {
                    call_edits.remove(idx);
                }
                call_edits.push(edit);
            }
        }

        call_edits
    }
}

fn is_kotlin_name_token(kind: hyperion_kotlin::SyntaxKind) -> bool {
    use hyperion_kotlin::SyntaxKind as K;
    matches!(
        kind,
        K::IDENT
            | K::BACKTICK_IDENT
            | K::BY_KW
            | K::WHERE_KW
            | K::INIT_KW
            | K::COMPANION_KW
            | K::DATA_KW
            | K::SEALED_KW
            | K::OPEN_KW
            | K::ABSTRACT_KW
            | K::OVERRIDE_KW
            | K::SUSPEND_KW
            | K::INLINE_KW
            | K::NOINLINE_KW
            | K::CROSSINLINE_KW
            | K::OPERATOR_KW
            | K::INFIX_KW
            | K::LATEINIT_KW
            | K::REIFIED_KW
            | K::EXPECT_KW
            | K::ACTUAL_KW
            | K::ENUM_KW
            | K::ANNOTATION_KW
            | K::PUBLIC_KW
            | K::PRIVATE_KW
            | K::PROTECTED_KW
            | K::INTERNAL_KW
            | K::OUT_KW
    )
}

/// Split a Kotlin named argument `name = value` into `Some((name, value))`.
/// Rejects `==`, `===`, and non-identifier prefixes.
fn split_named_argument(arg: &str) -> Option<(&str, &str)> {
    let trimmed = arg.trim();
    let bytes = trimmed.as_bytes();
    let mut i;
    if trimmed.starts_with('`') {
        i = 1;
        while i < bytes.len() && bytes[i] != b'`' {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        i += 1;
    } else {
        let mut chars = trimmed.char_indices();
        let (_, first) = chars.next()?;
        if !first.is_alphabetic() && first != '_' {
            return None;
        }
        i = first.len_utf8();
        for (idx, ch) in chars {
            if ch.is_alphanumeric() || ch == '_' {
                i = idx + ch.len_utf8();
            } else {
                break;
            }
        }
    }
    let name = &trimmed[..i];
    let rest = trimmed[i..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        // Must be single `=`, not `==` or `===`.
        if !after_eq.starts_with('=') {
            return Some((name.trim_matches('`'), after_eq.trim()));
        }
    }
    None
}

fn skip_trivia_and_comments(source: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut offset = 0;
    loop {
        while bytes
            .get(offset)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
        {
            offset += 1;
        }
        match bytes.get(offset..offset.saturating_add(2)) {
            Some(b"//") => {
                offset += 2;
                offset += bytes
                    .get(offset..)?
                    .iter()
                    .position(|byte| *byte == b'\n')?
                    + 1;
            }
            Some(b"/*") => {
                offset += 2;
                let close = bytes
                    .get(offset..)?
                    .windows(2)
                    .position(|window| window == b"*/")?;
                offset += close + 2;
            }
            _ => break,
        }
    }
    Some(offset)
}

/// If `source_after_name` starts with balanced generic type arguments `<...>`
/// followed by `(` or `{`, return the byte offset right after the closing `>`.
fn skip_balanced_type_args(source_after_name: &str) -> Option<usize> {
    let start = skip_trivia_and_comments(source_after_name)?;
    let bytes = source_after_name.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let after_gt = i + 1;
                    let next = skip_trivia_and_comments(source_after_name.get(after_gt..)?)?;
                    if matches!(bytes.get(after_gt + next), Some(b'(' | b'{')) {
                        return Some(after_gt);
                    }
                    return None;
                }
            }
            b';' | b'{' | b'}' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Scan a Kotlin trailing lambda `{ ... }` on the same call expression.
/// Returns its absolute `TextRange` (from `base_offset` to closing `}` inclusive)
/// when `{` is the next non-trivia token (without crossing a blank line or semicolon).
fn scan_trailing_lambda(after_call: &str, base_offset: usize) -> Option<TextRange> {
    let bytes = after_call.as_bytes();
    let mut offset = 0usize;
    while let Some(&b) = bytes.get(offset) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            offset += 1;
        } else {
            break;
        }
    }
    if bytes.get(offset) != Some(&b'{') {
        return None;
    }

    let mut depth = 0usize;
    let mut i = offset;
    let mut in_string = false;
    let mut in_text_block = false;
    let mut in_char = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_text_block {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                in_text_block = false;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if (in_string || in_char) && b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'"' && !in_char {
            if !in_string && bytes.get(i..i + 3) == Some(b"\"\"\"") {
                in_text_block = true;
                i += 3;
                continue;
            }
            in_string = !in_string;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_string {
            in_char = !in_char;
            i += 1;
            continue;
        }
        if in_string || in_char {
            i += 1;
            continue;
        }
        if bytes.get(i..i + 2) == Some(b"//") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes.get(i..i + 2) == Some(b"/*") {
            i += 2;
            let close = bytes.get(i..)?.windows(2).position(|w| w == b"*/")?;
            i += close + 2;
            continue;
        }
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(TextRange::new(
                        TextSize::new(base_offset as u32),
                        TextSize::new((base_offset + i + 1) as u32),
                    ));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Return the opening parenthesis only when it is the next token after a
/// method name. The historical `find('(')` implementation could steal the
/// argument list from a later statement when the usage was a method reference.
fn next_argument_list_start(source_after_name: &str) -> Option<usize> {
    let offset = skip_trivia_and_comments(source_after_name)?;
    (source_after_name.as_bytes().get(offset) == Some(&b'(')).then_some(offset)
}

fn is_valid_identifier(name: &str, language: SignatureLanguage) -> bool {
    match language {
        SignatureLanguage::Java => is_valid_java_identifier(name),
        SignatureLanguage::Kotlin => is_valid_kotlin_identifier(name),
    }
}

fn is_valid_kotlin_identifier(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with('`') && name.ends_with('`') && name.len() >= 3 {
        return !name[1..name.len() - 1].contains('`');
    }
    if is_kotlin_hard_keyword(name) {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn is_kotlin_hard_keyword(name: &str) -> bool {
    matches!(
        name,
        "as" | "break"
            | "class"
            | "continue"
            | "do"
            | "else"
            | "false"
            | "for"
            | "fun"
            | "if"
            | "in"
            | "interface"
            | "is"
            | "null"
            | "object"
            | "package"
            | "return"
            | "super"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typealias"
            | "typeof"
            | "val"
            | "var"
            | "when"
            | "while"
    )
}

fn is_valid_java_identifier(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if is_java_keyword(name) {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_alphabetic() && first != '_' && first != '$' {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn is_java_keyword(name: &str) -> bool {
    matches!(
        name,
        "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "try"
            | "void"
            | "volatile"
            | "while"
            | "true"
            | "false"
            | "null"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parameter_format() {
        let p = Parameter::new("name", "String");
        assert_eq!(p.format(), "String name");

        let p = Parameter::new("args", "String").with_annotation("@NotNull");
        assert_eq!(p.format(), "@NotNull String args");

        let p = Parameter::varargs("items", "Object");
        assert_eq!(p.format(), "Object... items");
    }

    #[test]
    fn test_signature_change_builder() {
        let change = SignatureChange::new()
            .with_name("newMethod")
            .add_parameter(0, Parameter::new("ctx", "Context"), "null")
            .remove_parameter(1);

        assert_eq!(change.new_name, Some("newMethod".to_string()));
        assert_eq!(change.add_parameters.len(), 1);
        assert_eq!(change.remove_parameters, vec![1]);
    }

    #[test]
    fn test_compute_new_parameter_list() {
        let sig = MethodSignature {
            file_id: FileId::new(0),
            language: SignatureLanguage::Java,
            fqn: "Test.method".to_string(),
            name: "method".to_string(),
            return_type: "void".to_string(),
            return_type_range: None,
            parameters: vec![Parameter::new("a", "int"), Parameter::new("b", "String")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::default(),
            parameter_list_range: None,
            name_range: None,
        };

        // Test rename
        let change = SignatureChange::new().rename_parameter(0, "newA");
        let result = ChangeSignatureRefactoring::compute_new_parameter_list(&sig, &change);
        assert_eq!(result, "(int newA, String b)");

        // Test remove
        let change = SignatureChange::new().remove_parameter(0);
        let result = ChangeSignatureRefactoring::compute_new_parameter_list(&sig, &change);
        assert_eq!(result, "(String b)");

        // Test add
        let change =
            SignatureChange::new().add_parameter(0, Parameter::new("ctx", "Context"), "null");
        let result = ChangeSignatureRefactoring::compute_new_parameter_list(&sig, &change);
        assert_eq!(result, "(Context ctx, int a, String b)");
    }

    #[test]
    fn test_validate_change() {
        let sig = MethodSignature {
            file_id: FileId::new(0),
            language: SignatureLanguage::Java,
            fqn: "Test.method".to_string(),
            name: "method".to_string(),
            return_type: "void".to_string(),
            return_type_range: None,
            parameters: vec![Parameter::new("a", "int"), Parameter::new("b", "String")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::default(),
            parameter_list_range: Some(TextRange::default()),
            name_range: None,
        };

        // Valid change
        let change = SignatureChange::new().rename_parameter(0, "newA");
        assert!(ChangeSignatureRefactoring::validate_change(&sig, &change).is_ok());

        // Invalid: out of bounds
        let change = SignatureChange::new().remove_parameter(5);
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &change),
            Err(SignatureError::ParameterIndexOutOfBounds(5, 2))
        ));

        // Invalid: duplicate name
        let change = SignatureChange::new().rename_parameter(0, "b");
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &change),
            Err(SignatureError::DuplicateParameterName(_))
        ));

        // Invalid: bad identifier
        let change = SignatureChange::new().with_name("123invalid");
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &change),
            Err(SignatureError::InvalidName(_))
        ));
    }

    #[test]
    fn test_parse_argument_list_simple() {
        // Empty args
        let (end, args) = ChangeSignatureRefactoring::parse_argument_list("()").unwrap();
        assert_eq!(end, 2);
        assert!(args.is_empty());

        // Single arg
        let (end, args) = ChangeSignatureRefactoring::parse_argument_list("(x)").unwrap();
        assert_eq!(end, 3);
        assert_eq!(args, vec!["x"]);

        // Multiple args
        let (end, args) = ChangeSignatureRefactoring::parse_argument_list("(a, b, c)").unwrap();
        assert_eq!(end, 9);
        assert_eq!(args, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_parse_argument_list_nested() {
        // Nested method call
        let (_, args) =
            ChangeSignatureRefactoring::parse_argument_list("(foo(1, 2), bar)").unwrap();
        assert_eq!(args, vec!["foo(1, 2)", "bar"]);

        // Deeply nested
        let (_, args) =
            ChangeSignatureRefactoring::parse_argument_list("(outer(inner(x)))").unwrap();
        assert_eq!(args, vec!["outer(inner(x))"]);
    }

    #[test]
    fn test_parse_argument_list_strings() {
        // String with comma
        let (_, args) = ChangeSignatureRefactoring::parse_argument_list(r#"("a,b", c)"#).unwrap();
        assert_eq!(args, vec![r#""a,b""#, "c"]);

        // String with paren
        let (_, args) = ChangeSignatureRefactoring::parse_argument_list(r#"("()", x)"#).unwrap();
        assert_eq!(args, vec![r#""()""#, "x"]);

        // Escaped quote in string
        let (_, args) =
            ChangeSignatureRefactoring::parse_argument_list(r#"("say \"hi\"", y)"#).unwrap();
        assert_eq!(args, vec![r#""say \"hi\"""#, "y"]);
    }

    #[test]
    fn test_parse_argument_list_char_literals() {
        // Char with comma-like content
        let (_, args) = ChangeSignatureRefactoring::parse_argument_list("(',', x)").unwrap();
        assert_eq!(args, vec!["','", "x"]);

        // Char with paren
        let (_, args) = ChangeSignatureRefactoring::parse_argument_list("(')', z)").unwrap();
        assert_eq!(args, vec!["')'", "z"]);
    }

    #[test]
    fn call_site_rename_replaces_the_callee_and_arguments_as_one_edit() {
        let signature = MethodSignature {
            file_id: FileId::new(7),
            language: SignatureLanguage::Java,
            fqn: "p.Subject.oldName(int)".to_owned(),
            name: "oldName".to_owned(),
            return_type: "void".to_owned(),
            return_type_range: None,
            parameters: vec![Parameter::new("value", "int")],
            throws: Vec::new(),
            modifiers: Vec::new(),
            type_parameters: Vec::new(),
            declaration_range: TextRange::default(),
            parameter_list_range: None,
            name_range: None,
        };
        let call_site = CallSite {
            file_id: FileId::new(8),
            invocation_range: TextRange::new(TextSize::new(20), TextSize::new(30)),
            argument_list_range: TextRange::new(TextSize::new(27), TextSize::new(30)),
            type_args_text: String::new(),
            has_parens: true,
            trailing_lambda_range: None,
            arguments: vec!["1".to_owned()],
            is_constructor: false,
            is_chained_constructor: false,
        };

        let edit = ChangeSignatureRefactoring::compute_call_site_edit(
            &call_site,
            &signature,
            &SignatureChange::new().with_name("newName"),
        )
        .expect("rename produces a call-site edit");
        assert_eq!(edit.range, call_site.invocation_range);
        assert_eq!(edit.new_text, "newName(1)");
    }

    #[test]
    fn argument_list_detection_does_not_steal_parentheses_from_later_code() {
        assert_eq!(next_argument_list_start(" /* comment */ (value)"), Some(15));
        assert_eq!(next_argument_list_start("::method; later()"), None);
        assert_eq!(next_argument_list_start("; later()"), None);
        assert_eq!(next_argument_list_start(" // comment\n (value)"), Some(13));
    }
}

#[cfg(test)]
mod return_type_and_refusal_tests {
    use super::*;

    fn signature(
        return_type_range: Option<TextRange>,
        name_range: Option<TextRange>,
    ) -> MethodSignature {
        MethodSignature {
            file_id: FileId::new(0),
            language: SignatureLanguage::Java,
            fqn: "Test.method".to_string(),
            name: "method".to_string(),
            return_type: "void".to_string(),
            return_type_range,
            parameters: vec![Parameter::new("a", "int")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::default(),
            parameter_list_range: Some(TextRange::new(TextSize::new(20), TextSize::new(26))),
            name_range,
        }
    }

    #[test]
    fn a_return_type_change_is_applied_at_the_return_type() {
        let sig = signature(
            Some(TextRange::new(TextSize::new(4), TextSize::new(8))),
            None,
        );
        let change = SignatureChange {
            new_return_type: Some("int".to_string()),
            ..SignatureChange::new()
        };
        let edits = ChangeSignatureRefactoring::compute_declaration_edits(&sig, &change);
        assert_eq!(
            edits.len(),
            1,
            "a return-type-only change must produce an edit"
        );
        assert_eq!(edits[0].new_text, "int");
        assert_eq!(
            edits[0].range,
            TextRange::new(TextSize::new(4), TextSize::new(8))
        );
    }

    #[test]
    fn a_return_type_change_without_its_range_is_refused() {
        let sig = signature(None, None);
        let change = SignatureChange {
            new_return_type: Some("int".to_string()),
            ..SignatureChange::new()
        };
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &change),
            Err(SignatureError::CannotChange(_))
        ));
    }

    #[test]
    fn a_rename_without_the_name_range_is_refused() {
        let sig = signature(None, None);
        let change = SignatureChange::new().with_name("renamed");
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &change),
            Err(SignatureError::CannotChange(_))
        ));
    }

    #[test]
    fn contextual_keywords_are_valid_parameter_names() {
        for name in ["record", "var", "to", "with", "module", "yield", "sealed"] {
            assert!(
                is_valid_java_identifier(name),
                "{name} is a legal identifier"
            );
        }
        assert!(!is_valid_java_identifier("class"));
    }

    #[test]
    fn add_and_reorder_parameters_stay_consistent_between_decl_and_call_site() {
        let sig = MethodSignature {
            file_id: FileId::new(0),
            language: SignatureLanguage::Java,
            fqn: "Test.method".to_string(),
            name: "method".to_string(),
            return_type: "void".to_string(),
            return_type_range: None,
            parameters: vec![Parameter::new("a", "int"), Parameter::new("b", "String")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::default(),
            parameter_list_range: Some(TextRange::new(TextSize::new(10), TextSize::new(26))),
            name_range: None,
        };
        let mut change =
            SignatureChange::new().add_parameter(0, Parameter::new("ctx", "Context"), "ctxDefault");
        change.reorder_parameters = Some(vec![1, 0]);

        assert!(ChangeSignatureRefactoring::validate_change(&sig, &change).is_ok());

        let decl = ChangeSignatureRefactoring::compute_new_parameter_list(&sig, &change);
        assert_eq!(decl, "(Context ctx, String b, int a)");

        let call_site = CallSite {
            file_id: FileId::new(1),
            invocation_range: TextRange::new(TextSize::new(0), TextSize::new(14)),
            argument_list_range: TextRange::new(TextSize::new(6), TextSize::new(14)),
            type_args_text: String::new(),
            has_parens: true,
            trailing_lambda_range: None,
            arguments: vec!["1".to_string(), "\"hi\"".to_string()],
            is_constructor: false,
            is_chained_constructor: false,
        };
        let edit = ChangeSignatureRefactoring::compute_call_site_edit(&call_site, &sig, &change)
            .expect("call site edit");
        assert_eq!(edit.new_text, "(ctxDefault, \"hi\", 1)");
    }

    #[test]
    fn validate_change_rejects_invalid_reorder_and_param_names() {
        let sig = MethodSignature {
            file_id: FileId::new(0),
            language: SignatureLanguage::Java,
            fqn: "Test.method".to_string(),
            name: "method".to_string(),
            return_type: "void".to_string(),
            return_type_range: None,
            parameters: vec![Parameter::new("a", "int"), Parameter::new("b", "String")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::default(),
            parameter_list_range: Some(TextRange::default()),
            name_range: None,
        };

        let mut dup_reorder = SignatureChange::new();
        dup_reorder.reorder_parameters = Some(vec![0, 0]);
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &dup_reorder),
            Err(SignatureError::CannotChange(_))
        ));

        let mut oob_reorder = SignatureChange::new();
        oob_reorder.reorder_parameters = Some(vec![0, 2]);
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &oob_reorder),
            Err(SignatureError::ParameterIndexOutOfBounds(2, 2))
        ));

        let bad_rename = SignatureChange::new().rename_parameter(0, "class");
        assert!(matches!(
            ChangeSignatureRefactoring::validate_change(&sig, &bad_rename),
            Err(SignatureError::InvalidName(_))
        ));
    }

    #[test]
    fn parse_argument_list_handles_braces_comments_and_text_blocks() {
        let (_, args) =
            ChangeSignatureRefactoring::parse_argument_list("(new int[]{1, 2}, arr[0])").unwrap();
        assert_eq!(args, vec!["new int[]{1, 2}", "arr[0]"]);

        let (_, args) = ChangeSignatureRefactoring::parse_argument_list(
            "(a /* , ) */, b // )\n, \"\"\"hello, \"world\")\"\"\")",
        )
        .unwrap();
        assert_eq!(
            args,
            vec!["a /* , ) */", "b // )", "\"\"\"hello, \"world\")\"\"\""]
        );
    }

    #[test]
    fn compute_all_edits_composes_nested_calls_without_overlap() {
        let source = Arc::new("class T { int f(int x) { return f(f(1)); } }".to_string());
        let file_id = FileId::new(1);
        let outer_start = source.find("f(f(1))").unwrap() as u32;
        let inner_start = source.find("f(1)").unwrap() as u32;

        let mut call_sites = vec![
            CallSite {
                file_id,
                invocation_range: TextRange::new(
                    TextSize::new(outer_start),
                    TextSize::new(outer_start + 7),
                ),
                argument_list_range: TextRange::new(
                    TextSize::new(outer_start + 1),
                    TextSize::new(outer_start + 7),
                ),
                type_args_text: String::new(),
                has_parens: true,
                trailing_lambda_range: None,
                arguments: vec!["f(1)".to_string()],
                is_constructor: false,
                is_chained_constructor: false,
            },
            CallSite {
                file_id,
                invocation_range: TextRange::new(
                    TextSize::new(inner_start),
                    TextSize::new(inner_start + 4),
                ),
                argument_list_range: TextRange::new(
                    TextSize::new(inner_start + 1),
                    TextSize::new(inner_start + 4),
                ),
                type_args_text: String::new(),
                has_parens: true,
                trailing_lambda_range: None,
                arguments: vec!["1".to_string()],
                is_constructor: false,
                is_chained_constructor: false,
            },
        ];

        let name_pos = source.find("f(int x)").unwrap() as u32;
        let param_start = source.find("(int x)").unwrap() as u32;
        let sig = MethodSignature {
            file_id,
            language: SignatureLanguage::Java,
            fqn: "T.f".to_string(),
            name: "f".to_string(),
            return_type: "int".to_string(),
            return_type_range: None,
            parameters: vec![Parameter::new("x", "int")],
            throws: vec![],
            modifiers: vec![],
            type_parameters: vec![],
            declaration_range: TextRange::new(TextSize::new(10), TextSize::new(42)),
            parameter_list_range: Some(TextRange::new(
                TextSize::new(param_start),
                TextSize::new(param_start + 7),
            )),
            name_range: Some(TextRange::new(
                TextSize::new(name_pos),
                TextSize::new(name_pos + 1),
            )),
        };

        let change =
            SignatureChange::new()
                .with_name("g")
                .add_parameter(1, Parameter::new("y", "int"), "0");

        let mut edits = ChangeSignatureRefactoring::compute_declaration_edits(&sig, &change);
        edits.extend(ChangeSignatureRefactoring::compute_call_site_edits(
            &mut call_sites,
            &sig,
            &change,
            &|id| (id == file_id).then(|| Arc::clone(&source)),
        ));

        // Verify all edits in the file are strictly non-overlapping and rewrite cleanly.
        edits.sort_by_key(|e| e.range.start());
        for pair in edits.windows(2) {
            assert!(
                pair[0].range.end() <= pair[1].range.start(),
                "edits must not overlap: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }

        let mut updated = (*source).clone();
        for edit in edits.into_iter().rev() {
            updated.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        assert_eq!(
            updated,
            "class T { int g(int x, int y) { return g(g(1, 0), 0); } }"
        );
    }
}

#[cfg(test)]
mod kotlin_signature_tests {
    use super::*;
    use hyperion_workspace::TextRange as WsTextRange;

    fn apply_edits(source: &str, mut edits: Vec<SignatureEdit>) -> String {
        edits.sort_by_key(|e| std::cmp::Reverse(e.range.start()));
        let mut out = source.to_string();
        for edit in edits {
            out.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        out
    }

    fn first_kotlin_fn(source: &str) -> hyperion_kotlin::SyntaxNode {
        let root = hyperion_kotlin::SyntaxNode::new_root(hyperion_kotlin::parse(source).green_node);
        root.descendants()
            .find(|n| n.kind() == hyperion_kotlin::SyntaxKind::FUNCTION_DECL)
            .expect("expected Kotlin FUNCTION_DECL")
    }

    fn compute_edits_for_ranges<F>(
        sig: &MethodSignature,
        change: &SignatureChange,
        ranges: &[(FileId, WsTextRange)],
        get_source: F,
    ) -> Vec<SignatureEdit>
    where
        F: Fn(FileId) -> Option<Arc<String>>,
    {
        ChangeSignatureRefactoring::validate_change(sig, change).expect("valid change");
        let mut call_sites: Vec<CallSite> = ranges
            .iter()
            .map(|&(fid, range)| {
                let src = get_source(fid).expect("source for file");
                ChangeSignatureRefactoring::extract_call_site_from_range(fid, range, &src)
                    .expect("expected call site")
            })
            .collect();
        let mut edits = ChangeSignatureRefactoring::compute_declaration_edits(sig, change);
        edits.extend(ChangeSignatureRefactoring::compute_call_site_edits(
            &mut call_sites,
            sig,
            change,
            &get_source,
        ));
        edits
    }

    #[test]
    fn extracts_kotlin_signature_with_defaults_vararg_and_explicit_return_type() {
        let src = r#"
class Greeter {
    public suspend fun <T> format(name: String, count: Int = 1, vararg tags: String): String {
        return name
    }
}
"#;
        let fn_node = first_kotlin_fn(src);
        let sig = ChangeSignatureRefactoring::extract_kotlin_signature_from_node(
            FileId::new(1),
            &fn_node,
            Some("Greeter"),
            Some("demo"),
        )
        .expect("extract Kotlin signature");

        assert_eq!(sig.language, SignatureLanguage::Kotlin);
        assert_eq!(sig.name, "format");
        assert_eq!(sig.fqn, "demo.Greeter.format");
        assert_eq!(sig.return_type, "String");
        assert!(sig.return_type_range.is_some());
        assert_eq!(sig.type_parameters, vec!["T"]);
        assert_eq!(sig.parameters.len(), 3);
        assert_eq!(sig.parameters[0].name, "name");
        assert_eq!(sig.parameters[0].type_name, "String");
        assert_eq!(sig.parameters[1].default_expr.as_deref(), Some("1"));
        assert!(sig.parameters[2].is_varargs);
        assert_eq!(
            sig.format(),
            "fun <T> format(name: String, count: Int = 1, vararg tags: String): String"
        );
    }

    #[test]
    fn kotlin_implicit_unit_function_can_add_explicit_return_type() {
        let src = "fun greet(name: String) { println(name) }";
        let fn_node = first_kotlin_fn(src);
        let sig = ChangeSignatureRefactoring::extract_kotlin_signature_from_node(
            FileId::new(1),
            &fn_node,
            None,
            None,
        )
        .expect("extract");
        assert_eq!(sig.return_type, "Unit");
        assert!(sig.return_type_range.is_none());

        let mut change = SignatureChange::new().with_name("hello").add_parameter(
            1,
            Parameter::new("excited", "Boolean"),
            "true",
        );
        change.new_return_type = Some("String".to_string());

        ChangeSignatureRefactoring::validate_change(&sig, &change).expect("valid Kotlin change");
        let edits = ChangeSignatureRefactoring::compute_declaration_edits(&sig, &change);
        let updated = apply_edits(src, edits);
        assert_eq!(
            updated,
            "fun hello(name: String, excited: Boolean): String { println(name) }"
        );
    }

    #[test]
    fn kotlin_named_arguments_update_labels_drop_removed_and_keep_named_inserts() {
        let kt_src = r#"fun send(host: String, port: Int, tls: Boolean): Boolean = true
fun caller() {
    send(port = 443, host = "example.com", tls = true)
    send("localhost", tls = false, port = 80)
}"#;
        let java_src = r#"class J { void run() { KtFile.send("api.local", 8080, true); } }"#;

        let kt_id = FileId::new(1);
        let java_id = FileId::new(2);
        let fn_node = first_kotlin_fn(kt_src);
        let sig = ChangeSignatureRefactoring::extract_kotlin_signature_from_node(
            kt_id, &fn_node, None, None,
        )
        .expect("extract");

        let call1_pos = kt_src.find("send(port").unwrap() as u32;
        let call2_pos = kt_src.find("send(\"localhost\"").unwrap() as u32;
        let java_call_pos = java_src.find("send(\"api.local\"").unwrap() as u32;

        let usages = vec![
            (kt_id, WsTextRange::new(call1_pos, call1_pos + 4)),
            (kt_id, WsTextRange::new(call2_pos, call2_pos + 4)),
            (java_id, WsTextRange::new(java_call_pos, java_call_pos + 4)),
        ];

        // Rename `host` -> `endpoint`, remove `tls` (index 2), add `timeoutMs: Long` at index 2.
        let change = SignatureChange::new()
            .rename_parameter(0, "endpoint")
            .remove_parameter(2)
            .add_parameter(2, Parameter::new("timeoutMs", "Long"), "5000L");

        let edits = compute_edits_for_ranges(&sig, &change, &usages, |fid| {
            if fid == kt_id {
                Some(Arc::new(kt_src.to_string()))
            } else if fid == java_id {
                Some(Arc::new(java_src.to_string()))
            } else {
                None
            }
        });

        let kt_edits: Vec<_> = edits
            .iter()
            .filter(|e| e.file_id == kt_id)
            .cloned()
            .collect();
        let java_edits: Vec<_> = edits
            .iter()
            .filter(|e| e.file_id == java_id)
            .cloned()
            .collect();

        let updated_kt = apply_edits(kt_src, kt_edits);
        let updated_java = apply_edits(java_src, java_edits);

        assert!(
            updated_kt.contains("fun send(endpoint: String, port: Int, timeoutMs: Long): Boolean"),
            "decl updated: {updated_kt}"
        );
        assert!(
            updated_kt.contains(r#"send(port = 443, endpoint = "example.com", timeoutMs = 5000L)"#),
            "all-named call updated: {updated_kt}"
        );
        assert!(
            updated_kt.contains(r#"send("localhost", port = 80, timeoutMs = 5000L)"#),
            "mixed positional+named call updated: {updated_kt}"
        );
        assert_eq!(
            updated_java,
            r#"class J { void run() { KtFile.send("api.local", 8080, 5000L); } }"#
        );
    }

    #[test]
    fn kotlin_trailing_lambda_and_explicit_type_args_are_rewritten_cleanly() {
        let src = r#"fun <T> measure(block: () -> T): T = block()
fun demo() {
    measure { 42 }
    measure<Int> { 42 }
    measure<String>({ "ok" })
}"#;
        let fid = FileId::new(10);
        let fn_node = first_kotlin_fn(src);
        let sig = ChangeSignatureRefactoring::extract_kotlin_signature_from_node(
            fid, &fn_node, None, None,
        )
        .expect("extract");

        let c1 = src.find("measure { 42 }").unwrap() as u32;
        let c2 = src.find("measure<Int>").unwrap() as u32;
        let c3 = src.find("measure<String>").unwrap() as u32;
        let usages = vec![
            (fid, WsTextRange::new(c1, c1 + 7)),
            (fid, WsTextRange::new(c2, c2 + 7)),
            (fid, WsTextRange::new(c3, c3 + 7)),
        ];

        let change = SignatureChange::new().with_name("timed").add_parameter(
            0,
            Parameter::new("label", "String"),
            "\"op\"",
        );

        let edits =
            compute_edits_for_ranges(&sig, &change, &usages, |_| Some(Arc::new(src.to_string())));
        let updated = apply_edits(src, edits);

        assert!(updated.contains("fun <T> timed(label: String, block: () -> T): T"));
        assert!(
            updated.contains("timed(\"op\") { 42 }"),
            "updated: {updated}"
        );
        assert!(
            updated.contains("timed<Int>(\"op\") { 42 }"),
            "updated: {updated}"
        );
        assert!(
            updated.contains("timed<String>(\"op\", { \"ok\" })"),
            "updated: {updated}"
        );
    }
}
