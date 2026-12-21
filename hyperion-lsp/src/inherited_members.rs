// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! One entry point for every editor feature that offers a type's inherited
//! members.
//!
//! Two questions have to be answered before "implement interface methods",
//! "override methods", or their completion equivalents can produce anything,
//! and each feature used to answer both for itself:
//!
//! 1. *Which type is being edited?* Walking to the first `CLASS_DECL` picks
//!    the wrong declaration in a multi-type file and finds nothing at all in
//!    an interface, enum or record; using the written supertype spelling as an
//!    index key finds nothing for any packaged type.
//! 2. *What does that type inherit?* Reading the members of the directly named
//!    supertypes misses everything a grandparent or superinterface contributes.
//!
//! [`enclosing_type_fqn`] answers the first from the cursor's own ancestors,
//! and [`inherited_method_stubs`] answers the second by delegating to
//! `WorkspaceIndex::find_inherited_methods`, the canonical JLS
//! effective-method election. What lives here is only the *editor policy* that
//! the index deliberately has no opinion about: which inherited methods are
//! worth offering, and how to render one as compilable source.

use std::collections::HashSet;

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_workspace::{
    index::WorkspaceIndex, java_parameter_type_from_declaration, DeclarationNamespace,
    InheritedMethod, ProjectedCallableParameter, ProjectedVariadicStyle, SymbolTarget,
};
use rowan::SyntaxToken;

use crate::navigation::import_resolver::{extract_class_name, extract_package_from_root};

/// `java.lang.Object`'s methods are inherited by every reference type, but
/// offering them here would bury the interesting candidates and generate
/// `super.clone()`/`super.finalize()` stubs in every class. The three that
/// users actually want have purpose-built generators already
/// (`generate_equals_hashcode_action`, `generate_tostring_action`).
const UNIVERSAL_SUPERTYPE: &str = "java.lang.Object";

/// Types that are in scope without an import, and whose package prefix a
/// generated stub can therefore drop (JLS 7.3).
const IMPLICITLY_IMPORTED_PACKAGE: &str = "java.lang";

/// How a redeclaration reaches the inherited body (JLS 15.12.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SuperAccess {
    /// Not determined: `Owner.super` for an interface owner, else `super`.
    #[default]
    Unknown,
    /// A direct superclass provides the method: plain `super`.
    Superclass,
    /// A direct superinterface provides it: `Interface.super`. Only a direct
    /// superinterface may be named there.
    Interface(String),
}

/// One inherited method rendered as the source a generator can paste.
#[derive(Debug, Clone, Default)]
pub struct InheritedMethodStub {
    pub name: String,
    /// FQN of the type that declares the method being redeclared.
    pub declaring_owner: String,
    /// `true` when the declaration is abstract, so the stub must supply a body
    /// rather than delegating to the inherited one.
    pub requires_implementation: bool,
    /// `true` when the declaring owner is an interface.
    pub declaring_owner_is_interface: bool,
    pub return_type: String,
    /// Parameter types only, already receiver-projected and spelled so that
    /// they resolve from the editing file without a new import.
    pub parameter_types: Vec<String>,
    /// The method's own type parameters as written in a declaration, such as
    /// `T` or `T extends Comparable<T>` (JLS 8.4.4).
    pub type_parameters: Vec<String>,
    /// The exception types of the `throws` clause (JLS 8.4.6). A redeclaration
    /// may not throw more than the original, but a delegating body must be
    /// able to propagate what `super` throws.
    pub throws: Vec<String>,
    pub super_access: SuperAccess,
    /// `true` when a type in the signature could not be resolved to a known
    /// declaration, so the spelling would not compile.
    pub unresolved_types: bool,
}

impl InheritedMethodStub {
    /// Render everything between the modifiers and the body: type parameters,
    /// return type, name, parameters and `throws` clause.
    #[must_use]
    pub fn header(&self) -> String {
        let type_parameters = if self.type_parameters.is_empty() {
            String::new()
        } else {
            format!("<{}> ", self.type_parameters.join(", "))
        };
        let throws = if self.throws.is_empty() {
            String::new()
        } else {
            format!(" throws {}", self.throws.join(", "))
        };
        format!(
            "{type_parameters}{} {}({}){throws}",
            self.return_type,
            self.name,
            self.parameter_list()
        )
    }

    /// Render the parameter list of the redeclaration, naming the parameters
    /// positionally.
    #[must_use]
    pub fn parameter_list(&self) -> String {
        self.parameter_types
            .iter()
            .enumerate()
            .map(|(index, type_name)| format!("{type_name} arg{index}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Render the positional argument list for a delegation.
    #[must_use]
    pub fn argument_list(&self) -> String {
        (0..self.parameter_types.len())
            .map(|index| format!("arg{index}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Render the delegation to the inherited body, given the argument list.
    ///
    /// Plain `super` denotes the direct superclass (JLS 15.12.1), so it cannot
    /// reach an inherited interface `default` method: that needs the qualified
    /// `Owner.super.member(...)` form.
    #[must_use]
    pub fn super_call(&self, arguments: &str) -> String {
        let receiver = match &self.super_access {
            SuperAccess::Superclass => "super".to_owned(),
            SuperAccess::Interface(interface) => format!("{interface}.super"),
            SuperAccess::Unknown if self.declaring_owner_is_interface => {
                let owner = self
                    .declaring_owner
                    .rsplit('.')
                    .next()
                    .unwrap_or(&self.declaring_owner);
                format!("{owner}.super")
            }
            SuperAccess::Unknown => "super".to_owned(),
        };
        format!("{receiver}.{}({arguments})", self.name)
    }
}

/// The type declaration the cursor sits in.
///
/// Ancestor search alone is not enough. Hyperion's CST is precede-style: a
/// declaration's `MODIFIER_LIST` (and its annotations) are *siblings* of the
/// declaration they decorate, not children of it. A cursor on the `public` of
/// `public class Impl implements Derived {` therefore has ancestors
/// `MODIFIER -> MODIFIER_LIST -> SOURCE_FILE` and no type declaration among
/// them at all, which is why the generation actions were silently unavailable
/// from the most obvious place to invoke them.
#[must_use]
pub fn type_declaration_at(
    token: &SyntaxToken<hyperion_parser::JavaLanguage>,
) -> Option<SyntaxNode> {
    let mut current = token.parent()?;
    loop {
        if current.kind().is_type_declaration() {
            return Some(current);
        }
        if let Some(decorated) = current
            .next_sibling()
            .filter(|sibling| sibling.kind().is_type_declaration())
        {
            return Some(decorated);
        }
        current = current.parent()?;
    }
}

/// The fully qualified name of a type declaration node.
///
/// Nested declarations are joined outermost-first (`p.Outer.Inner`). Every
/// type declaration kind counts, so this works in interfaces, enums, records
/// and annotations rather than only in classes.
#[must_use]
pub fn type_declaration_fqn(type_node: &SyntaxNode) -> Option<String> {
    type_declaration_fqn_in(type_node, None)
}

/// [`type_declaration_fqn`] with a package to fall back on.
///
/// The file's own `PACKAGE_DECL` always wins; `fallback_package` covers the
/// callers that hold an indexed package for a file whose parsed range does not
/// contain one.
#[must_use]
pub fn type_declaration_fqn_in(
    type_node: &SyntaxNode,
    fallback_package: Option<&str>,
) -> Option<String> {
    let mut names = type_node
        .ancestors()
        .filter(|node| node.kind().is_type_declaration())
        .filter_map(|node| extract_class_name(&node))
        .collect::<Vec<_>>();
    if names.is_empty() {
        return None;
    }
    names.reverse();
    let joined = names.join(".");
    let root = type_node.ancestors().last()?;
    let package = extract_package_from_root(&root)
        .or_else(|| fallback_package.map(str::to_owned))
        .filter(|package| !package.is_empty());
    Some(package.map_or_else(|| joined.clone(), |package| format!("{package}.{joined}")))
}

/// The fully qualified name of the type declaration the cursor sits in.
///
/// The *cursor's* position decides, so a multi-type file resolves the type the
/// user is actually editing rather than the file's first `CLASS_DECL`.
#[must_use]
pub fn enclosing_type_fqn(token: &SyntaxToken<hyperion_parser::JavaLanguage>) -> Option<String> {
    type_declaration_fqn(&type_declaration_at(token)?)
}

/// The types whose members an unqualified name at the cursor can refer to,
/// nearest first: the type declaration the cursor sits in, then each type
/// enclosing it.
///
/// Java searches the whole membership of each, inherited members included,
/// before moving outward (JLS 6.4.1, 15.12.1). A lookup that stops at
/// [`enclosing_type_fqn`] cannot see what an enclosing class inherits, so a
/// nested class calling its outer class's inherited method resolved nowhere.
#[must_use]
pub fn lexical_type_fqns(token: &SyntaxToken<hyperion_parser::JavaLanguage>) -> Vec<String> {
    token
        .parent_ancestors()
        .filter(|node| node.kind().is_type_declaration())
        .filter_map(|node| type_declaration_fqn(&node))
        .collect()
}

/// Every method name written directly in `type_node`, including the ones a
/// pending edit has added since the last index publication.
#[must_use]
pub fn method_names_declared_in(type_node: &SyntaxNode) -> HashSet<String> {
    type_node
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::METHOD_DECL)
        .filter_map(|node| {
            node.children_with_tokens()
                .find_map(|element| match element {
                    rowan::NodeOrToken::Token(token) if token.kind() == SyntaxKind::IDENT => {
                        Some(token.text().to_owned())
                    }
                    _ => None,
                })
        })
        .collect()
}

/// Shorten a projected type to the spelling that resolves from `package`.
///
/// A generated stub has no import manager behind it, so the safe default is
/// the fully qualified name; only the two package prefixes that are in scope
/// unconditionally are dropped (JLS 6.3, 7.3).
fn spell_in_package(type_name: &str, package: Option<&str>) -> String {
    let Some((prefix, simple)) = type_name.rsplit_once('.') else {
        return type_name.to_owned();
    };
    if simple.is_empty() || simple.contains(['<', '>', '[', ' ']) {
        return type_name.to_owned();
    }
    if prefix == IMPLICITLY_IMPORTED_PACKAGE || Some(prefix) == package {
        return simple.to_owned();
    }
    type_name.to_owned()
}

fn projected_parameter_type(
    parameter: &ProjectedCallableParameter,
    package: Option<&str>,
) -> String {
    let spelled = spell_in_package(&parameter.type_name, package);
    match parameter.variadic_style {
        ProjectedVariadicStyle::JavaEllipsis => spelled.strip_suffix("[]").map_or_else(
            || format!("{spelled}..."),
            |element| format!("{element}..."),
        ),
        _ => spelled,
    }
}

fn stub_for(method: &InheritedMethod, package: Option<&str>) -> InheritedMethodStub {
    let symbol = &method.definition.symbol;
    // The projection is receiver-relative, so an inherited `Repo<T>.save(T)`
    // becomes `save(User)` on a `Repo<User>` implementor. Only when the
    // generic hierarchy cannot be projected does the written spelling remain
    // the best available evidence.
    let (return_type, parameter_types) = match method.projection.as_ref() {
        Some(projection) => (
            projection
                .return_type
                .as_deref()
                .map(|written| spell_in_package(written, package)),
            projection
                .parameters
                .iter()
                .map(|parameter| projected_parameter_type(parameter, package))
                .collect(),
        ),
        None => (
            symbol
                .return_type
                .as_deref()
                .map(|written| spell_in_package(written, package)),
            symbol
                .parameters
                .iter()
                // `Symbol::parameters` holds `"Type name"` declarations
                // Pasting the whole string where a type belongs
                // generates `void save(User user arg0)`.
                .map(|parameter| {
                    spell_in_package(java_parameter_type_from_declaration(parameter), package)
                })
                .collect(),
        ),
    };
    let type_parameters = method
        .projection
        .as_ref()
        .map_or(symbol.type_parameters.as_slice(), |projection| {
            projection.type_parameters.as_slice()
        })
        .iter()
        .map(|parameter| {
            let bounds = parameter
                .bounds
                .iter()
                .filter(|bound| !matches!(bound.as_ref(), "java.lang.Object" | "Object"))
                .map(|bound| spell_in_package(bound, package))
                .collect::<Vec<_>>();
            if bounds.is_empty() {
                parameter.name.to_string()
            } else {
                format!("{} extends {}", parameter.name, bounds.join(" & "))
            }
        })
        .collect();
    let throws = symbol
        .throws()
        .iter()
        .map(|exception| spell_in_package(exception, package))
        .collect();
    InheritedMethodStub {
        name: symbol.simple_name.to_string(),
        declaring_owner: method.declaring_owner.clone(),
        requires_implementation: method.requires_implementation,
        declaring_owner_is_interface: method.declaring_owner_is_interface,
        return_type: return_type.unwrap_or_else(|| "void".to_owned()),
        parameter_types,
        type_parameters,
        throws,
        ..InheritedMethodStub::default()
    }
}

/// A name in the declaring file can be absent or mean a different type in
/// the implementing file. Retain the short spelling only when it still binds
/// to the same declaration. Leave method type variables alone (JLS 6.4.1).
fn spell_signature(
    index: &WorkspaceIndex,
    method: &InheritedMethod,
    receiver: &hyperion_workspace::ResolvedDefinition,
    stub: &mut InheritedMethodStub,
) -> Option<()> {
    use hyperion_workspace::TypeNameResolution;
    let declaring_file = method.definition.location.file_id;
    let target_file = receiver.location.file_id;
    let is_type_variable = |name: &str| {
        method
            .definition
            .symbol
            .type_parameters
            .iter()
            .chain(&receiver.symbol.type_parameters)
            .any(|parameter| parameter.name.as_ref() == name)
    };
    for text in std::iter::once(&mut stub.return_type)
        .chain(&mut stub.parameter_types)
        .chain(&mut stub.type_parameters)
        .chain(&mut stub.throws)
    {
        let mut replacements = Vec::new();
        let is_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.');
        let mut start = 0;
        while start < text.len() {
            let rest = &text[start..];
            let Some(offset) = rest.find(is_name) else {
                break;
            };
            start += offset;
            let end = text[start..]
                .find(|c| !is_name(c))
                .map_or(text.len(), |n| start + n);
            let name = text[start..end].trim_end_matches('.');
            if name.contains('.') {
                if !index.has_class(name) {
                    return None;
                }
            } else if declaring_file != target_file
                && !name.is_empty()
                && !is_type_variable(name)
                && !matches!(
                    name,
                    "extends"
                        | "super"
                        | "void"
                        | "boolean"
                        | "byte"
                        | "short"
                        | "int"
                        | "long"
                        | "char"
                        | "float"
                        | "double"
                )
            {
                match index.resolve_type_name(
                    declaring_file,
                    std::slice::from_ref(&method.declaring_owner),
                    name,
                ) {
                    TypeNameResolution::Exact(fqn) => {
                        let visible = index.resolve_type_name(target_file, &[], name);
                        if !matches!(visible, TypeNameResolution::Exact(ref target) if target == &fqn)
                        {
                            replacements.push((start..start + name.len(), fqn));
                        }
                    }
                    TypeNameResolution::Ambiguous(_) => return None,
                    TypeNameResolution::Missing => {}
                }
            }
            start = end;
        }
        for (range, name) in replacements.into_iter().rev() {
            text.replace_range(range, &name);
        }
    }
    Some(())
}

/// A direct supertype of the receiver together with the methods it supplies.
struct DirectSupertype {
    fqn: String,
    is_interface: bool,
    /// `(declaring owner, name, parameters)` of every method it declares or
    /// inherits.
    provides: HashSet<(String, String, String)>,
}

fn provided_key(owner: &str, symbol: &hyperion_workspace::Symbol) -> (String, String, String) {
    (
        owner.to_owned(),
        symbol.simple_name.to_string(),
        symbol.parameters.join(","),
    )
}

fn direct_supertypes_of(
    workspace_index: &WorkspaceIndex,
    receiver_fqn: &str,
) -> Vec<DirectSupertype> {
    let mut supertypes = workspace_index
        .direct_supertypes(receiver_fqn)
        .into_iter()
        .filter(|fqn| fqn != UNIVERSAL_SUPERTYPE)
        .map(|fqn| {
            let is_interface = workspace_index
                .find_symbol_definition(&SymbolTarget::new(
                    fqn.as_str(),
                    DeclarationNamespace::Type,
                ))
                .is_some_and(|def| def.symbol.kind == tower_lsp::lsp_types::SymbolKind::INTERFACE);
            let provides = workspace_index
                .find_inherited_methods(&fqn, &[])
                .iter()
                .map(|method| provided_key(&method.declaring_owner, &method.definition.symbol))
                .collect();
            DirectSupertype {
                fqn,
                is_interface,
                provides,
            }
        })
        .collect::<Vec<_>>();
    // A superclass takes precedence over interfaces when both supply a method.
    supertypes.sort_by_key(|supertype| supertype.is_interface);
    supertypes
}

fn super_access_for(
    method: &InheritedMethod,
    supertypes: &[DirectSupertype],
    package: Option<&str>,
) -> SuperAccess {
    let key = provided_key(&method.declaring_owner, &method.definition.symbol);
    supertypes
        .iter()
        .find(|supertype| {
            supertype.fqn == method.declaring_owner || supertype.provides.contains(&key)
        })
        .map_or(SuperAccess::Unknown, |supertype| {
            if supertype.is_interface {
                SuperAccess::Interface(spell_in_package(&supertype.fqn, package))
            } else {
                SuperAccess::Superclass
            }
        })
}

/// Every method `receiver_fqn` inherits that is worth offering to redeclare.
///
/// The hierarchy walk itself is `WorkspaceIndex::find_inherited_methods`, so
/// this is transitive through superclasses and superinterfaces alike and
/// uniform across classes, interfaces, enums and records. `already_declared`
/// carries the names written in the buffer being edited, which the index
/// cannot know about until the edit is published.
#[must_use]
pub fn inherited_method_stubs(
    workspace_index: &WorkspaceIndex,
    receiver_fqn: &str,
    already_declared: &HashSet<String>,
) -> Vec<InheritedMethodStub> {
    let package = receiver_fqn.rsplit_once('.').map(|(package, _)| package);
    let mut seen = HashSet::new();
    let supertypes = direct_supertypes_of(workspace_index, receiver_fqn);
    let receiver = workspace_index
        .find_symbol_definition(&SymbolTarget::new(receiver_fqn, DeclarationNamespace::Type));
    workspace_index
        .find_inherited_methods(receiver_fqn, &[])
        .iter()
        .filter(|method| method.declaring_owner != UNIVERSAL_SUPERTYPE)
        .filter(|method| !already_declared.contains(method.definition.symbol.simple_name.as_ref()))
        .map(|method| {
            let mut stub = stub_for(method, package);
            stub.super_access = super_access_for(method, &supertypes, package);
            stub.unresolved_types = receiver.as_ref().is_none_or(|receiver| {
                spell_signature(workspace_index, method, receiver, &mut stub).is_none()
            });
            stub
        })
        .filter(|stub| seen.insert((stub.name.clone(), stub.parameter_types.clone())))
        .collect()
}

/// Returns overridable and abstract method stubs exposed by a resolved supertype.
///
/// Includes declared methods and transitive ancestors, projected with
/// `supertype_arguments` and spelled relative to `receiver_package`. Used when
/// a language frontend resolves CST supertype clauses through file imports
/// (e.g. Kotlin `import com.java.Greeter; class Impl : Greeter<String>` or
/// `object Impl : Greeter`) where the structural index may not yet carry the
/// cross-package edge.
#[must_use]
pub fn inherited_method_stubs_for_supertype(
    workspace_index: &WorkspaceIndex,
    supertype_fqn: &str,
    supertype_arguments: &[String],
    receiver_package: Option<&str>,
    already_declared: &HashSet<String>,
) -> Vec<InheritedMethodStub> {
    let mut seen = HashSet::new();
    let super_is_interface = workspace_index
        .find_symbol_definition(&SymbolTarget::new(
            supertype_fqn,
            DeclarationNamespace::Type,
        ))
        .is_some_and(|def| def.symbol.kind == tower_lsp::lsp_types::SymbolKind::INTERFACE);

    workspace_index
        .find_projected_effective_methods(supertype_fqn, supertype_arguments)
        .into_iter()
        .filter_map(|method| {
            let symbol = &method.definition.symbol;
            if symbol.kind == tower_lsp::lsp_types::SymbolKind::CONSTRUCTOR
                || symbol.modifiers.is_static
                || symbol.modifiers.is_final
                || symbol.modifiers.is_private
            {
                return None;
            }
            let declaring_owner = symbol
                .container
                .as_deref()
                .unwrap_or(supertype_fqn)
                .to_owned();
            if declaring_owner == UNIVERSAL_SUPERTYPE
                || already_declared.contains(symbol.simple_name.as_ref())
            {
                return None;
            }
            let declaring_owner_is_interface = if declaring_owner == supertype_fqn {
                super_is_interface
            } else {
                workspace_index
                    .find_symbol_definition(&SymbolTarget::new(
                        declaring_owner.as_str(),
                        DeclarationNamespace::Type,
                    ))
                    .is_some_and(|def| {
                        def.symbol.kind == tower_lsp::lsp_types::SymbolKind::INTERFACE
                    })
            };
            let (return_type, parameter_types) = match method.projection.as_ref() {
                Some(projection) => (
                    projection
                        .return_type
                        .as_deref()
                        .map(|written| spell_in_package(written, receiver_package)),
                    projection
                        .parameters
                        .iter()
                        .map(|parameter| projected_parameter_type(parameter, receiver_package))
                        .collect(),
                ),
                None => (
                    symbol
                        .return_type
                        .as_deref()
                        .map(|written| spell_in_package(written, receiver_package)),
                    symbol
                        .parameters
                        .iter()
                        .map(|parameter| {
                            spell_in_package(
                                java_parameter_type_from_declaration(parameter),
                                receiver_package,
                            )
                        })
                        .collect(),
                ),
            };
            let stub = InheritedMethodStub {
                name: symbol.simple_name.to_string(),
                declaring_owner,
                requires_implementation: symbol.modifiers.is_abstract,
                declaring_owner_is_interface,
                return_type: return_type.unwrap_or_else(|| "void".to_owned()),
                parameter_types,
                ..InheritedMethodStub::default()
            };
            seen.insert((stub.name.clone(), stub.parameter_types.clone()))
                .then_some(stub)
        })
        .collect()
}
