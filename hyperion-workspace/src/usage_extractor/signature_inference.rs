// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Shared signature inference for argument type deduction from AST nodes.
//!
//! This module provides the string-based signature inference used at **index time**
//! (workspace extractor) and **query time** (find-references). It infers simple type
//! strings (`"String"`, `"int"`, `"_"`) from argument expressions in call sites.
//!
//! # Relationship to `argument_inference.rs`
//!
//! The navigation layer has a separate, richer inference system in
//! `hyperion-lsp::navigation::argument_inference` that produces `InferredType` values
//! with confidence levels and full semantic integration. That system is used for
//! goto-definition overload resolution and operates at a different abstraction level.
//!
//! Unifying the two would require the workspace indexer to depend on
//! `hyperion-semantics::symbol::Type`, risking circular dependencies. The current
//! split is intentional: this module is fast, string-based, and dependency-free.

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use rowan::NodeOrToken;

/// Build argument descriptor by finding the ARG_LIST descendant of a node.
///
/// Convenience wrapper used by constructor call extraction. Searches descendants
/// for an ARG_LIST and delegates to [`build_type_signature_from_arg_list`].
pub fn build_argument_descriptor_with_types(node: &SyntaxNode) -> String {
    for child in node.descendants() {
        if child.kind() == SyntaxKind::ARG_LIST {
            return build_type_signature_from_arg_list(&child);
        }
    }
    String::new()
}

/// Build a comma-separated type signature from an ARG_LIST node.
///
/// Each direct child node of the ARG_LIST is classified by [`infer_argument_type`].
/// Unresolvable expressions produce `"_"` (wildcard).
///
/// # Examples
///
/// - `(42, "hello")` → `"int,String"`
/// - `(x, y)` → `"_,_"`
/// - `()` → `""`
pub fn build_type_signature_from_arg_list(arg_list: &SyntaxNode) -> String {
    build_type_signature_from_arg_list_with_resolver(arg_list, |_| None)
}

/// Build type signature with a custom fallback for NAME_EXPR nodes.
///
/// The `resolve_name` closure is called for NAME_EXPR nodes before falling back
/// to `"_"`. This allows callers to inject scope-aware variable type resolution:
///
/// - **Workspace extractor** resolves parameters, locals, and fields from its
///   extraction context.
/// - **LSP find-references** passes a closure that walks the enclosing method scope
///   to resolve parameter and local variable types.
pub fn build_type_signature_from_arg_list_with_resolver<F>(
    arg_list: &SyntaxNode,
    resolve_name: F,
) -> String
where
    F: Fn(&SyntaxNode) -> Option<String>,
{
    argument_expressions(arg_list)
        .iter()
        .map(|argument| infer_argument_type_with_resolver(argument, &resolve_name))
        .collect::<Vec<_>>()
        .join(",")
}

/// Return one value-producing expression head per Java argument.
///
/// The parser represents precedence continuations as siblings of their left
/// operand. For example, `value = null` is a `NAME_EXPR` followed by an
/// `ASSIGNMENT_EXPR` within the same comma-delimited argument. Consumers must
/// therefore select the last expression before each comma rather than treating
/// every direct child as a separate argument.
#[must_use]
pub fn argument_expressions(arg_list: &SyntaxNode) -> Vec<SyntaxNode> {
    if arg_list.kind() != SyntaxKind::ARG_LIST {
        return Vec::new();
    }

    let mut arguments = Vec::new();
    let mut current_head = None;
    for element in arg_list.children_with_tokens() {
        match element {
            NodeOrToken::Node(child) => current_head = Some(child),
            NodeOrToken::Token(token) if token.kind() == SyntaxKind::COMMA => {
                if let Some(argument) = current_head.take() {
                    arguments.push(argument);
                }
            }
            _ => {}
        }
    }
    if let Some(argument) = current_head {
        arguments.push(argument);
    }
    arguments
}

/// Infer the type of an argument expression.
///
/// Returns:
/// - `"String"` for string literals
/// - `"int"` for integer literals (without L suffix)
/// - `"long"` for long literals (with L suffix)
/// - `"float"` for float literals (with f suffix)
/// - `"double"` for double literals (with d suffix or decimal point)
/// - `"boolean"` for boolean literals
/// - `"char"` for character literals
/// - `"null"` for null literal
/// - Simple class name for `new ClassName()`
/// - Array type for `new Type[]`
/// - Cast target type for `(Type) expr`
/// - `"_"` for all other expressions (variables, method calls, etc.)
pub fn infer_argument_type(arg_node: &SyntaxNode) -> String {
    infer_argument_type_with_resolver(arg_node, &|_| None)
}

fn infer_argument_type_with_resolver<F>(arg_node: &SyntaxNode, resolve_name: &F) -> String
where
    F: Fn(&SyntaxNode) -> Option<String>,
{
    // Assignment expressions have the declared type of their left operand.
    // In the precede-style tree the left operand is the preceding sibling and
    // the ASSIGNMENT_EXPR node contains the operator and right operand.
    if arg_node.kind() == SyntaxKind::ASSIGNMENT_EXPR {
        return arg_node.prev_sibling().map_or_else(
            || "_".to_string(),
            |left| infer_argument_type_with_resolver(&left, resolve_name),
        );
    }

    // Check for literal expressions
    if arg_node.kind() == SyntaxKind::LITERAL_EXPR {
        for child in arg_node.children_with_tokens() {
            if let rowan::NodeOrToken::Token(token) = child {
                return match token.kind() {
                    SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK_LITERAL => {
                        "String".to_string()
                    }
                    SyntaxKind::INT_LITERAL => "int".to_string(),
                    SyntaxKind::LONG_LITERAL => "long".to_string(),
                    SyntaxKind::FLOAT_LITERAL => "float".to_string(),
                    SyntaxKind::DOUBLE_LITERAL => "double".to_string(),
                    SyntaxKind::BOOLEAN_LITERAL => "boolean".to_string(),
                    SyntaxKind::CHAR_LITERAL => "char".to_string(),
                    SyntaxKind::NULL_LITERAL => "null".to_string(),
                    _ => "_".to_string(),
                };
            }
        }
    }

    // Check for variable references — delegate to caller-supplied resolver
    if arg_node.kind() == SyntaxKind::NAME_EXPR {
        if let Some(ty) = resolve_name(arg_node) {
            return ty;
        }
    }

    // An array creation is typed by its element type and the number of
    // dimensions it creates: `new int[0]`, `new String[2][3]`, `new int[]{1}`.
    if arg_node.kind() == SyntaxKind::NEW_EXPR {
        if let Some(array_type) = array_creation_type(arg_node) {
            return array_type;
        }
    }

    // Check for new expressions: `new Foo()` or `new int[]`
    if arg_node.kind() == SyntaxKind::NEW_EXPR {
        for child in arg_node.children() {
            if child.kind() == SyntaxKind::CLASS_TYPE {
                let mut name_parts = Vec::new();

                for elem in child.children() {
                    if elem.kind() == SyntaxKind::QUALIFIED_NAME {
                        for token in elem.children_with_tokens() {
                            if let rowan::NodeOrToken::Token(t) = token {
                                if t.kind().is_identifier() {
                                    name_parts.push(t.text().to_string());
                                }
                            }
                        }
                    }
                }

                if name_parts.is_empty() {
                    for elem in child.children_with_tokens() {
                        if let rowan::NodeOrToken::Token(token) = elem {
                            if token.kind().is_identifier() {
                                name_parts.push(token.text().to_string());
                            }
                        }
                    }
                }

                if !name_parts.is_empty() {
                    return name_parts.last().unwrap().clone();
                }
            }

            // Check for array types: new int[], new String[][]
            if child.kind() == SyntaxKind::ARRAY_TYPE {
                let mut element_type = None;
                let mut dimension_count = 0;

                for descendant in child.descendants_with_tokens() {
                    match descendant {
                        rowan::NodeOrToken::Node(n) => {
                            if n.kind() == SyntaxKind::PRIMITIVE_TYPE {
                                for token in n.children_with_tokens() {
                                    if let rowan::NodeOrToken::Token(t) = token {
                                        if t.kind().is_identifier()
                                            || matches!(
                                                t.kind(),
                                                SyntaxKind::INT_KW
                                                    | SyntaxKind::LONG_KW
                                                    | SyntaxKind::FLOAT_KW
                                                    | SyntaxKind::DOUBLE_KW
                                                    | SyntaxKind::BOOLEAN_KW
                                                    | SyntaxKind::CHAR_KW
                                                    | SyntaxKind::BYTE_KW
                                                    | SyntaxKind::SHORT_KW
                                            )
                                        {
                                            element_type = Some(t.text().to_string());
                                        }
                                    }
                                }
                            }
                        }
                        rowan::NodeOrToken::Token(t) => {
                            if t.kind() == SyntaxKind::L_BRACKET {
                                dimension_count += 1;
                            }
                        }
                    }
                }

                if let Some(elem_type) = element_type {
                    return format!("{}{}", elem_type, "[]".repeat(dimension_count));
                }
            }
        }
    }

    // Check for cast expressions: `(String) obj` -> "String"
    if arg_node.kind() == SyntaxKind::CAST_EXPR {
        if let Some(type_name) = extract_class_name_from_type_child(arg_node) {
            return type_name;
        }
    }

    // `(expr)` has the type of the expression inside the parentheses.
    if arg_node.kind() == SyntaxKind::PAREN_EXPR {
        if let Some(inner) = arg_node.children().last() {
            return infer_argument_type_with_resolver(&inner, resolve_name);
        }
    }

    if arg_node.kind() == SyntaxKind::UNARY_EXPR {
        if let Some(ty) = unary_expression_type(arg_node, resolve_name) {
            return ty;
        }
    }

    if arg_node.kind() == SyntaxKind::BINARY_EXPR {
        if let Some(ty) = binary_expression_type(arg_node, resolve_name) {
            return ty;
        }
    }

    // For all other expressions (method calls, field accesses, ...), use placeholder
    "_".to_string()
}

/// The array type created by `new T[n]..`, `new T[]..{..}`, or `None` when the
/// `new` expression creates something else (JLS 15.10.1).
fn array_creation_type(node: &SyntaxNode) -> Option<String> {
    let dimension_expressions = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .filter(|token| token.kind() == SyntaxKind::L_BRACKET)
        .count();
    let empty_dimensions: usize = node
        .children()
        .filter(|child| child.kind() == SyntaxKind::ARRAY_TYPE)
        .map(|array| {
            array
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .filter(|token| token.kind() == SyntaxKind::L_BRACKET)
                .count()
        })
        .sum();
    let dimensions = dimension_expressions + empty_dimensions;
    if dimensions == 0 {
        return None;
    }
    let element = node.children().find_map(|child| match child.kind() {
        SyntaxKind::PRIMITIVE_TYPE => child
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .find(|token| !token.kind().is_trivia())
            .map(|token| token.text().to_owned()),
        SyntaxKind::CLASS_TYPE => child
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|token| token.kind().is_identifier())
            .last()
            .map(|token| token.text().to_owned()),
        _ => None,
    })?;
    Some(format!("{element}{}", "[]".repeat(dimensions)))
}

/// Type of `-x`, `+x`, `~x` and `!x`, when the operand type is known.
fn unary_expression_type<F>(node: &SyntaxNode, resolve_name: &F) -> Option<String>
where
    F: Fn(&SyntaxNode) -> Option<String>,
{
    let operator = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .map(|token| token.kind())
        .find(|kind| {
            matches!(
                kind,
                SyntaxKind::BANG | SyntaxKind::MINUS | SyntaxKind::PLUS | SyntaxKind::TILDE
            )
        })?;
    if operator == SyntaxKind::BANG {
        return Some("boolean".to_string());
    }
    let operand = infer_argument_type_with_resolver(&node.children().last()?, resolve_name);
    promoted_numeric_type(&operand, &operand).map(str::to_owned)
}

/// Type of `left <operator> right`, when the operand types settle it.
///
/// A left-associative chain such as `1 + 2 + 3` is parsed as `1 + 2` followed
/// by a sibling node holding `+ 3`. For that sibling, the left operand is the
/// node before it.
fn binary_expression_type<F>(node: &SyntaxNode, resolve_name: &F) -> Option<String>
where
    F: Fn(&SyntaxNode) -> Option<String>,
{
    let operator = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .map(|token| token.kind())
        .find(|kind| !kind.is_trivia())?;
    if matches!(
        operator,
        SyntaxKind::EQ_EQ
            | SyntaxKind::BANG_EQ
            | SyntaxKind::LT
            | SyntaxKind::GT
            | SyntaxKind::LT_EQ
            | SyntaxKind::GT_EQ
            | SyntaxKind::AMP_AMP
            | SyntaxKind::PIPE_PIPE
    ) {
        return Some("boolean".to_string());
    }

    let operands: Vec<SyntaxNode> = node.children().collect();
    let (left, right) = match operands.as_slice() {
        [left, right] => (left.clone(), right.clone()),
        [right] => (node.prev_sibling()?, right.clone()),
        _ => return None,
    };
    let left = infer_argument_type_with_resolver(&left, resolve_name);
    let right = infer_argument_type_with_resolver(&right, resolve_name);

    match operator {
        SyntaxKind::PLUS if is_string_type(&left) || is_string_type(&right) => {
            Some("String".to_string())
        }
        SyntaxKind::PLUS
        | SyntaxKind::MINUS
        | SyntaxKind::STAR
        | SyntaxKind::SLASH
        | SyntaxKind::PERCENT => promoted_numeric_type(&left, &right).map(str::to_owned),
        SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR => {
            unboxed_numeric_type(&right)?;
            promoted_numeric_type(&left, &left).map(str::to_owned)
        }
        SyntaxKind::AMP | SyntaxKind::PIPE | SyntaxKind::CARET => {
            if is_boolean_type(&left) && is_boolean_type(&right) {
                Some("boolean".to_string())
            } else {
                promoted_numeric_type(&left, &right).map(str::to_owned)
            }
        }
        _ => None,
    }
}

fn is_string_type(ty: &str) -> bool {
    matches!(ty, "String" | "java.lang.String")
}

fn is_boolean_type(ty: &str) -> bool {
    matches!(ty, "boolean" | "Boolean" | "java.lang.Boolean")
}

/// The primitive numeric type of `ty`, after unboxing.
fn unboxed_numeric_type(ty: &str) -> Option<&'static str> {
    match ty.strip_prefix("java.lang.").unwrap_or(ty) {
        "byte" | "Byte" => Some("byte"),
        "short" | "Short" => Some("short"),
        "char" | "Character" => Some("char"),
        "int" | "Integer" => Some("int"),
        "long" | "Long" => Some("long"),
        "float" | "Float" => Some("float"),
        "double" | "Double" => Some("double"),
        _ => None,
    }
}

/// Java's binary numeric promotion: the wider of the two operand types, and
/// at least `int`. `None` when an operand is not a known numeric type.
fn promoted_numeric_type(left: &str, right: &str) -> Option<&'static str> {
    let left = unboxed_numeric_type(left)?;
    let right = unboxed_numeric_type(right)?;
    ["double", "float", "long"]
        .into_iter()
        .find(|wide| left == *wide || right == *wide)
        .or(Some("int"))
}

/// Extract simple class name from the first CLASS_TYPE or PRIMITIVE_TYPE child of a node.
///
/// Used by both NEW_EXPR and CAST_EXPR handling in argument type inference.
pub fn extract_class_name_from_type_child(node: &SyntaxNode) -> Option<String> {
    for child in node.children() {
        if child.kind() == SyntaxKind::CLASS_TYPE {
            let mut name_parts = Vec::new();
            for elem in child.children() {
                if elem.kind() == SyntaxKind::QUALIFIED_NAME {
                    for token in elem.children_with_tokens() {
                        if let rowan::NodeOrToken::Token(t) = token {
                            if t.kind().is_identifier() {
                                name_parts.push(t.text().to_string());
                            }
                        }
                    }
                }
            }
            if name_parts.is_empty() {
                for elem in child.children_with_tokens() {
                    if let rowan::NodeOrToken::Token(token) = elem {
                        if token.kind().is_identifier() {
                            name_parts.push(token.text().to_string());
                        }
                    }
                }
            }
            if !name_parts.is_empty() {
                return Some(name_parts.last().unwrap().clone());
            }
        }
        if child.kind() == SyntaxKind::PRIMITIVE_TYPE {
            for token in child.children_with_tokens() {
                if let rowan::NodeOrToken::Token(t) = token {
                    if t.kind().is_keyword() || t.kind().is_identifier() {
                        return Some(t.text().to_string());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{argument_expressions, build_type_signature_from_arg_list_with_resolver};
    use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

    #[test]
    fn assignment_continuations_form_one_argument_and_keep_lhs_type() {
        let source = r#"
            class Test {
                void test() { consume(value, state = null); }
            }
        "#;
        let (green, errors) = Parser::parse(Lexer::new(source).collect());
        assert!(errors.is_empty(), "fixture parse errors: {errors:?}");
        let root = SyntaxNode::new_root(green);
        let arguments = root
            .descendants()
            .find(|node| {
                node.kind() == SyntaxKind::ARG_LIST && node.text().to_string().contains("value")
            })
            .expect("call arguments");

        let heads = argument_expressions(&arguments);
        assert_eq!(heads.len(), 2);
        assert_eq!(heads[0].kind(), SyntaxKind::NAME_EXPR);
        assert_eq!(heads[1].kind(), SyntaxKind::ASSIGNMENT_EXPR);
        assert_eq!(
            build_type_signature_from_arg_list_with_resolver(&arguments, |name| {
                match name.text().to_string().trim() {
                    "value" => Some("Integer".to_string()),
                    "state" => Some("Object".to_string()),
                    _ => None,
                }
            }),
            "Integer,Object"
        );
    }

    #[test]
    fn arithmetic_arguments_get_the_promoted_operand_type() {
        let source = r#"
            class Test {
                void test() {
                    consume(10 * round, -round, (unit + 1L), label + 1, 1 + 2 + 3.0, unit < round, helper() * 2);
                }
            }
        "#;
        let (green, errors) = Parser::parse(Lexer::new(source).collect());
        assert!(errors.is_empty(), "fixture parse errors: {errors:?}");
        let root = SyntaxNode::new_root(green);
        let arguments = root
            .descendants()
            .find(|node| {
                node.kind() == SyntaxKind::ARG_LIST && node.text().to_string().contains("round")
            })
            .expect("call arguments");

        assert_eq!(
            build_type_signature_from_arg_list_with_resolver(&arguments, |name| {
                match name.text().to_string().trim() {
                    "round" | "unit" => Some("int".to_string()),
                    "label" => Some("String".to_string()),
                    _ => None,
                }
            }),
            "int,int,long,String,double,boolean,_"
        );
    }

    #[test]
    fn array_creations_are_typed_by_element_and_dimensions() {
        let source = "class T { void f() { o.over(new int[0], new int[]{1}, new String[2][3], \
                      new String[1][], new java.util.List[2], new Foo()); } }";
        let (green, errors) = Parser::parse(Lexer::new(source).collect());
        assert!(errors.is_empty(), "{errors:?}");
        let root = SyntaxNode::new_root(green);
        let arguments = root
            .descendants()
            .find(|node| node.kind() == SyntaxKind::ARG_LIST)
            .expect("call arguments");
        assert_eq!(
            build_type_signature_from_arg_list_with_resolver(&arguments, |_| None),
            "int[],int[],String[][],String[][],List[],Foo"
        );
    }
}
