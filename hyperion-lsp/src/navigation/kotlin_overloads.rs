// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Choosing between the overloads of a Kotlin function at a call site.
//!
//! The index and the scope graph know a function by name, so a call to an
//! overloaded function resolves to whichever declaration they happen to hold.
//! Given that declaration, this module finds its sibling overloads (same name,
//! same containing type) and keeps those the call can bind to (Kotlin spec,
//! "Overload resolution"): first by how the arguments fit the parameter list
//! (count, named arguments, defaults, `vararg`, trailing lambda), then by the
//! types of the arguments whose type is certain. Anything not certain stays
//! open, so the answer is either one declaration or every declaration that
//! could still be the one: it is never a guess.

use hyperion_kotlin::{SyntaxKind as K, SyntaxNode, SyntaxToken};
use hyperion_semantics::db::{FileId, SemanticDatabase};
use rowan::{TextRange, TextSize};
use tower_lsp::lsp_types::{Location, Url};

use super::kotlin::KotlinNavigationHelper;
use crate::kotlin_calls::{KotlinArgument, KotlinCall};
use crate::navigation_util::{byte_range_to_lsp_range, position_to_offset};

/// The types whose values are never subtypes of one another, so an argument of
/// one cannot bind to a parameter of another.
const VALUE_TYPES: [&str; 9] = [
    "Int", "Long", "Short", "Byte", "Double", "Float", "Boolean", "Char", "String",
];

#[derive(Debug, Clone)]
struct Parameter {
    name: String,
    ty: String,
    has_default: bool,
    vararg: bool,
}

#[derive(Debug, Clone)]
struct Overload {
    file_id: FileId,
    name_range: TextRange,
    parameters: Vec<Parameter>,
}

/// What is known about an argument's type.
struct ArgumentType {
    name: String,
    /// An integer literal also fits `Long`, `Short` and `Byte` parameters.
    integer_literal: bool,
}

#[derive(PartialEq, Eq)]
enum Fit {
    Exact,
    Compatible,
    Unknown,
    Clash,
}

impl KotlinNavigationHelper<'_> {
    /// The declarations the call whose callee name is `token` can bind to, when
    /// `base` (what the index or scope graph resolved) is one of several
    /// overloads. `None` when the callee is not an overloaded function.
    pub(crate) fn overload_candidates(
        &self,
        file_id: FileId,
        current_root: &SyntaxNode,
        current_source: &str,
        token: &SyntaxToken,
        base: &Location,
    ) -> Option<Vec<Location>> {
        let name = token.text().trim_matches('`').to_string();
        let call = crate::find_references_kotlin::containing_callee_call(token, &name)?;

        let base_path = base.uri.to_file_path().ok()?;
        let base_file = self.workspace_index.get_file_id(&base_path)?;
        let (base_root, base_source) =
            self.file_cst(file_id, current_root, current_source, base_file)?;
        let base_offset = position_to_offset(&base_source, base.range.start).ok()?;
        let base_decl = function_declared_at(&base_root, base_offset, &name)?;
        let container = container_of(&base_decl);

        // Overloads can live in other files of the same package, sharing one
        // qualified name.
        let mut files = vec![base_file];
        let package = self
            .workspace_index
            .get_imports(base_file)
            .and_then(|imports| imports.current_package.clone())
            .filter(|package| !package.is_empty());
        let qualified = package
            .iter()
            .cloned()
            .chain(container.iter().cloned())
            .chain(std::iter::once(name.clone()))
            .collect::<Vec<_>>()
            .join(".");
        for other in self.workspace_index.find_files_defining_symbol(&qualified) {
            if !files.contains(&other) {
                files.push(other);
            }
        }

        let mut overloads = Vec::new();
        for file in files {
            let Some((root, _)) = self.file_cst(file_id, current_root, current_source, file) else {
                continue;
            };
            overloads.extend(overloads_in(&root, file, &name, &container));
        }
        if overloads.len() < 2 {
            return None;
        }

        let chosen = self.narrow(file_id, &call, overloads.clone());
        let mut locations = Vec::new();
        for overload in chosen {
            let (_, source) =
                self.file_cst(file_id, current_root, current_source, overload.file_id)?;
            let path = self.workspace_index.get_file_path(overload.file_id)?;
            let range = byte_range_to_lsp_range(
                &source,
                u32::from(overload.name_range.start()),
                u32::from(overload.name_range.end()),
            )?;
            locations.push(Location {
                uri: Url::from_file_path(path).ok()?,
                range,
            });
        }
        Some(locations)
    }

    /// The parsed text of `file`: the open buffer for the file being asked about,
    /// the indexed revision for any other.
    fn file_cst(
        &self,
        request_file: FileId,
        current_root: &SyntaxNode,
        current_source: &str,
        file: FileId,
    ) -> Option<(SyntaxNode, String)> {
        if file == request_file {
            return Some((current_root.clone(), current_source.to_string()));
        }
        let revision = self.workspace_index.current_file_revision(file)?;
        let indexed = self
            .workspace_index
            .get_indexed_revision_content(revision)?;
        let tokens = hyperion_kotlin::Lexer::new(&indexed.content).collect();
        let (green, _) = hyperion_kotlin::Parser::parse(tokens);
        Some((SyntaxNode::new_root(green), indexed.content.to_string()))
    }

    fn narrow(
        &self,
        file_id: FileId,
        call: &KotlinCall,
        overloads: Vec<Overload>,
    ) -> Vec<Overload> {
        let applicable: Vec<_> = overloads
            .iter()
            .filter(|overload| binding(call, &overload.parameters).is_some())
            .cloned()
            .collect();
        if applicable.is_empty() {
            // The call fits no declaration (code being typed): nothing is excluded.
            return overloads;
        }

        let engine = hyperion_semantics::KotlinTypeInferenceEngine::new(
            self.workspace_index.clone(),
            file_id,
        );
        let symbol_table = self.txn.snapshot().file_symbol_table(file_id);
        let mut resolver = hyperion_semantics::SymbolResolver::with_cached_table(symbol_table);
        let argument_types: Vec<Option<ArgumentType>> = call
            .args
            .iter()
            .map(|argument| argument_type(argument, &engine, &mut resolver))
            .collect();

        let mut compatible = Vec::new();
        let mut exact = Vec::new();
        for overload in &applicable {
            let Some(bound) = binding(call, &overload.parameters) else {
                continue;
            };
            let mut fits = Vec::new();
            for (argument_index, parameter_index) in bound {
                let Some(argument_type) =
                    argument_types.get(argument_index).and_then(Option::as_ref)
                else {
                    continue;
                };
                fits.push(fit(argument_type, &overload.parameters[parameter_index].ty));
            }
            if fits.contains(&Fit::Clash) {
                continue;
            }
            compatible.push(overload.clone());
            if fits.iter().all(|fit| matches!(fit, Fit::Exact)) {
                exact.push(overload.clone());
            }
        }

        if !exact.is_empty() {
            exact
        } else if !compatible.is_empty() {
            compatible
        } else {
            applicable
        }
    }
}

/// The type of an argument when it is certain: a literal, or a value the
/// inference engine types as one of the value types.
fn argument_type(
    argument: &KotlinArgument,
    engine: &hyperion_semantics::KotlinTypeInferenceEngine,
    resolver: &mut hyperion_semantics::SymbolResolver,
) -> Option<ArgumentType> {
    let text = argument.value_text();
    if let Some(literal) = crate::find_references_kotlin::inferred_literal_type(&text) {
        return Some(ArgumentType {
            name: literal.to_string(),
            integer_literal: literal == "Int",
        });
    }
    let inferred = match argument.value.as_ref()? {
        rowan::NodeOrToken::Node(node) => engine.infer_expression(node, resolver),
        rowan::NodeOrToken::Token(token) => engine.infer_token_expression(token, resolver),
    };
    if matches!(inferred, hyperion_semantics::Type::Unknown) {
        return None;
    }
    let formatted = hyperion_semantics::semantics_type_to_kotlin(&inferred).format();
    // A nullable `Int?` argument fits neither a plain `Int` overload nor excludes
    // it with certainty; leave it open.
    if formatted.ends_with('?') {
        return None;
    }
    VALUE_TYPES
        .contains(&formatted.as_str())
        .then_some(ArgumentType {
            name: formatted,
            integer_literal: false,
        })
}

fn fit(argument: &ArgumentType, parameter_type: &str) -> Fit {
    let parameter = crate::find_references_kotlin::simple_type_name(parameter_type);
    if parameter == argument.name {
        Fit::Exact
    } else if !VALUE_TYPES.contains(&parameter) {
        Fit::Unknown
    } else if argument.integer_literal && matches!(parameter, "Long" | "Short" | "Byte") {
        Fit::Compatible
    } else {
        Fit::Clash
    }
}

/// How the call's arguments bind to `parameters`: `(argument index, parameter
/// index)` pairs, or `None` when no binding exists (wrong count, unknown name,
/// a parameter bound twice or left without a value).
fn binding(call: &KotlinCall, parameters: &[Parameter]) -> Option<Vec<(usize, usize)>> {
    let mut bound = vec![false; parameters.len()];
    let mut pairs = Vec::new();
    let mut next = 0;

    for (index, argument) in call.args.iter().enumerate() {
        if let Some(name) = &argument.name {
            let at = parameters
                .iter()
                .position(|parameter| &parameter.name == name)?;
            if bound[at] && !parameters[at].vararg {
                return None;
            }
            bound[at] = true;
            pairs.push((index, at));
        } else {
            let at = if next < parameters.len() {
                next
            } else if parameters.last().is_some_and(|parameter| parameter.vararg) {
                parameters.len() - 1
            } else {
                return None;
            };
            bound[at] = true;
            pairs.push((index, at));
            if !parameters[at].vararg {
                next += 1;
            }
        }
    }
    if call.trailing_lambda.is_some() {
        let at = parameters.len().checked_sub(1)?;
        if bound[at] && !parameters[at].vararg {
            return None;
        }
        bound[at] = true;
    }
    parameters
        .iter()
        .zip(&bound)
        .all(|(parameter, bound)| *bound || parameter.has_default || parameter.vararg)
        .then_some(pairs)
}

/// The `FUNCTION_DECL` named `name` whose name token starts at `offset`.
pub(super) fn function_declared_at(
    root: &SyntaxNode,
    offset: u32,
    name: &str,
) -> Option<SyntaxNode> {
    let token = root
        .token_at_offset(TextSize::from(offset))
        .right_biased()?;
    let declaration = token
        .parent_ancestors()
        .find(|node| node.kind() == K::FUNCTION_DECL)?;
    let name_token = function_name_token(&declaration)?;
    (name_token.text_range() == token.text_range() && name_token.text().trim_matches('`') == name)
        .then_some(declaration)
}

fn function_name_token(declaration: &SyntaxNode) -> Option<SyntaxToken> {
    declaration
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .skip_while(|token| token.kind() != K::FUN_KW)
        .find(|token| matches!(token.kind(), K::IDENT | K::BACKTICK_IDENT))
}

/// Names of the types a declaration is nested in, outermost first. Two
/// functions are overloads of each other only when these are equal.
fn container_of(declaration: &SyntaxNode) -> Vec<String> {
    let mut names: Vec<String> = declaration
        .ancestors()
        .skip(1)
        .filter_map(|node| match node.kind() {
            K::CLASS_DECL | K::OBJECT_DECL | K::INTERFACE_DECL => Some(
                node.children_with_tokens()
                    .filter_map(rowan::NodeOrToken::into_token)
                    .find(|token| matches!(token.kind(), K::IDENT | K::BACKTICK_IDENT))
                    .map_or_else(
                        || "Companion".to_string(),
                        |token| token.text().trim_matches('`').to_string(),
                    ),
            ),
            // A function nested in a function is not an overload of an outer one.
            K::FUNCTION_DECL => Some(String::from("()")),
            _ => None,
        })
        .collect();
    names.reverse();
    names
}

fn overloads_in(
    root: &SyntaxNode,
    file_id: FileId,
    name: &str,
    container: &[String],
) -> Vec<Overload> {
    root.descendants()
        .filter(|node| node.kind() == K::FUNCTION_DECL)
        .filter_map(|declaration| {
            let name_token = function_name_token(&declaration)?;
            if name_token.text().trim_matches('`') != name
                || container_of(&declaration) != container
            {
                return None;
            }
            let parameters = declaration
                .children()
                .find(|child| child.kind() == K::PARAMETER_LIST)
                .into_iter()
                .flat_map(|list| list.children())
                .filter(|parameter| parameter.kind() == K::PARAMETER)
                .map(|parameter| parameter_of(&parameter))
                .collect();
            Some(Overload {
                file_id,
                name_range: name_token.text_range(),
                parameters,
            })
        })
        .collect()
}

fn parameter_of(parameter: &SyntaxNode) -> Parameter {
    let mut name = String::new();
    let mut vararg = false;
    let mut has_default = false;
    let mut type_text = String::new();
    for element in parameter.children_with_tokens() {
        match element {
            rowan::NodeOrToken::Token(token) => match token.kind() {
                K::VARARG_KW => vararg = true,
                K::EQ => has_default = true,
                K::IDENT | K::BACKTICK_IDENT if name.is_empty() => {
                    name = token.text().trim_matches('`').to_string();
                }
                _ => {}
            },
            rowan::NodeOrToken::Node(node)
                if type_text.is_empty()
                    && matches!(node.kind(), K::TYPE_REF | K::FUNCTION_TYPE) =>
            {
                type_text = node.text().to_string().trim().to_string();
            }
            rowan::NodeOrToken::Node(_) => {}
        }
    }
    Parameter {
        name,
        ty: type_text,
        has_default,
        vararg,
    }
}
