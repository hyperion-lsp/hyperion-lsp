// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Lightweight intraprocedural constant evaluator for Java expressions.
//!
//! Evaluates compile-time / locally-known constant expressions (literals, arithmetic,
//! comparisons, boolean logic, casts, ternary expressions, and pure `String` / `Math` /
//! `Integer` / `StringBuilder` operations) against a map of known local variable values.
//!
//! Used by taint analysis to:
//! - prune provably dead branches in `if`, `switch`, and ternary expressions (`?:`)
//! - resolve constant indices/keys for `List`, `Map`, `Properties`, and array accesses

use hyperion_parser::syntax::{AstNode, MethodCallExpr, SyntaxKind, SyntaxNode};
use std::collections::HashMap;

/// A statically known constant value for a local variable or expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstVal {
    Int(i64),
    Bool(bool),
    Char(char),
    Str(String),
}

impl ConstVal {
    #[must_use]
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Char(c) => Some(i64::from(*c as u32)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn to_java_string(&self) -> String {
        match self {
            Self::Int(v) => v.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Char(c) => c.to_string(),
            Self::Str(s) => s.clone(),
        }
    }
}

/// Evaluate a Java expression AST node against known constant local variable bindings.
/// Returns `None` if the expression depends on unknown/runtime values or unsupported constructs.
#[must_use]
pub fn eval_const_expr(node: &SyntaxNode, vars: &HashMap<String, ConstVal>) -> Option<ConstVal> {
    eval_const_expr_depth(node, vars, 0)
}

const MAX_EVAL_DEPTH: usize = 32;

fn eval_const_expr_depth(
    node: &SyntaxNode,
    vars: &HashMap<String, ConstVal>,
    depth: usize,
) -> Option<ConstVal> {
    if depth > MAX_EVAL_DEPTH {
        return None;
    }

    match node.kind() {
        SyntaxKind::LITERAL_EXPR => eval_literal(node),
        SyntaxKind::NAME_EXPR => {
            let ident = node
                .children_with_tokens()
                .filter_map(rowan::NodeOrToken::into_token)
                .find(|t| t.kind() == SyntaxKind::IDENT || t.kind() == SyntaxKind::TO_KW)?;
            vars.get(ident.text()).cloned()
        }
        SyntaxKind::PAREN_EXPR => {
            let inner = node.children().find(|c| is_expr(c.kind()))?;
            eval_const_expr_depth(&inner, vars, depth + 1)
        }
        SyntaxKind::CAST_EXPR => {
            // Structure: L_PAREN <Type> R_PAREN <expr>
            let target_type = node
                .children()
                .find(|c| {
                    matches!(
                        c.kind(),
                        SyntaxKind::PRIMITIVE_TYPE | SyntaxKind::CLASS_TYPE
                    )
                })
                .map(|t| t.text().to_string());
            let inner = node.children().find(|c| is_expr(c.kind()))?;
            let val = eval_const_expr_depth(&inner, vars, depth + 1)?;
            match target_type.as_deref().map(str::trim) {
                Some("char") => val
                    .as_int()
                    .and_then(|n| u32::try_from(n).ok())
                    .and_then(char::from_u32)
                    .map(ConstVal::Char),
                Some("int" | "long" | "short" | "byte") => val.as_int().map(ConstVal::Int),
                Some("boolean") => val.as_bool().map(ConstVal::Bool),
                Some("String") => Some(val),
                _ => Some(val),
            }
        }
        SyntaxKind::UNARY_EXPR => eval_unary(node, vars, depth + 1),
        SyntaxKind::BINARY_EXPR => eval_binary(node, vars, depth + 1),
        SyntaxKind::TERNARY_EXPR => {
            let exprs: Vec<_> = node.children().filter(|c| is_expr(c.kind())).collect();
            if exprs.len() < 3 {
                return None;
            }
            let cond = eval_const_expr_depth(&exprs[0], vars, depth + 1)?.as_bool()?;
            if cond {
                eval_const_expr_depth(&exprs[1], vars, depth + 1)
            } else {
                eval_const_expr_depth(&exprs[2], vars, depth + 1)
            }
        }
        SyntaxKind::NEW_EXPR => eval_new_expr(node, vars, depth + 1),
        SyntaxKind::METHOD_CALL_EXPR => eval_method_call(node, vars, depth + 1),
        _ => None,
    }
}

fn eval_literal(node: &SyntaxNode) -> Option<ConstVal> {
    for elem in node.children_with_tokens() {
        let Some(tok) = elem.into_token() else {
            continue;
        };
        match tok.kind() {
            SyntaxKind::INT_LITERAL | SyntaxKind::LONG_LITERAL => {
                return parse_java_int(tok.text()).map(ConstVal::Int);
            }
            SyntaxKind::BOOLEAN_LITERAL => match tok.text() {
                "true" => return Some(ConstVal::Bool(true)),
                "false" => return Some(ConstVal::Bool(false)),
                _ => return None,
            },
            SyntaxKind::CHAR_LITERAL => {
                return parse_java_char(tok.text()).map(ConstVal::Char);
            }
            SyntaxKind::STRING_LITERAL => {
                return parse_java_string(tok.text()).map(ConstVal::Str);
            }
            _ => {}
        }
    }
    None
}

fn eval_unary(
    node: &SyntaxNode,
    vars: &HashMap<String, ConstVal>,
    depth: usize,
) -> Option<ConstVal> {
    let op = node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|t| {
            matches!(
                t.kind(),
                SyntaxKind::MINUS | SyntaxKind::PLUS | SyntaxKind::BANG | SyntaxKind::TILDE
            )
        })?
        .kind();
    let operand = node.children().find(|c| is_expr(c.kind()))?;
    let val = eval_const_expr_depth(&operand, vars, depth)?;
    match op {
        SyntaxKind::MINUS => val.as_int().and_then(i64::checked_neg).map(ConstVal::Int),
        SyntaxKind::PLUS => val.as_int().map(ConstVal::Int),
        SyntaxKind::BANG => val.as_bool().map(|b| ConstVal::Bool(!b)),
        SyntaxKind::TILDE => val.as_int().map(|n| ConstVal::Int(!n)),
        _ => None,
    }
}

fn eval_binary(
    node: &SyntaxNode,
    vars: &HashMap<String, ConstVal>,
    depth: usize,
) -> Option<ConstVal> {
    let mut exprs = node.children().filter(|c| is_expr(c.kind()));
    let lhs_node = exprs.next()?;
    let rhs_node = exprs.next()?;

    let op = node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|t| {
            matches!(
                t.kind(),
                SyntaxKind::PLUS
                    | SyntaxKind::MINUS
                    | SyntaxKind::STAR
                    | SyntaxKind::SLASH
                    | SyntaxKind::PERCENT
                    | SyntaxKind::EQ_EQ
                    | SyntaxKind::BANG_EQ
                    | SyntaxKind::LT
                    | SyntaxKind::LT_EQ
                    | SyntaxKind::GT
                    | SyntaxKind::GT_EQ
                    | SyntaxKind::AMP_AMP
                    | SyntaxKind::PIPE_PIPE
                    | SyntaxKind::AMP
                    | SyntaxKind::PIPE
                    | SyntaxKind::CARET
                    | SyntaxKind::SHL
                    | SyntaxKind::SHR
                    | SyntaxKind::USHR
            )
        })?
        .kind();

    // Short-circuit boolean operators even when the other side is unknown
    if op == SyntaxKind::AMP_AMP {
        let lhs = eval_const_expr_depth(&lhs_node, vars, depth).and_then(|v| v.as_bool());
        if lhs == Some(false) {
            return Some(ConstVal::Bool(false));
        }
        let rhs = eval_const_expr_depth(&rhs_node, vars, depth).and_then(|v| v.as_bool());
        if rhs == Some(false) {
            return Some(ConstVal::Bool(false));
        }
        return match (lhs, rhs) {
            (Some(a), Some(b)) => Some(ConstVal::Bool(a && b)),
            _ => None,
        };
    }
    if op == SyntaxKind::PIPE_PIPE {
        let lhs = eval_const_expr_depth(&lhs_node, vars, depth).and_then(|v| v.as_bool());
        if lhs == Some(true) {
            return Some(ConstVal::Bool(true));
        }
        let rhs = eval_const_expr_depth(&rhs_node, vars, depth).and_then(|v| v.as_bool());
        if rhs == Some(true) {
            return Some(ConstVal::Bool(true));
        }
        return match (lhs, rhs) {
            (Some(a), Some(b)) => Some(ConstVal::Bool(a || b)),
            _ => None,
        };
    }

    let lhs = eval_const_expr_depth(&lhs_node, vars, depth)?;
    let rhs = eval_const_expr_depth(&rhs_node, vars, depth)?;

    // String concatenation with `+`
    if op == SyntaxKind::PLUS
        && (matches!(lhs, ConstVal::Str(_)) || matches!(rhs, ConstVal::Str(_)))
    {
        return Some(ConstVal::Str(format!(
            "{}{}",
            lhs.to_java_string(),
            rhs.to_java_string()
        )));
    }

    // Equality on booleans / strings
    if matches!(op, SyntaxKind::EQ_EQ | SyntaxKind::BANG_EQ) {
        if let (Some(a), Some(b)) = (lhs.as_bool(), rhs.as_bool()) {
            let eq = a == b;
            return Some(ConstVal::Bool(if op == SyntaxKind::EQ_EQ {
                eq
            } else {
                !eq
            }));
        }
    }

    // Integer / char arithmetic and relational comparisons
    let a = lhs.as_int()?;
    let b = rhs.as_int()?;
    match op {
        SyntaxKind::PLUS => a.checked_add(b).map(ConstVal::Int),
        SyntaxKind::MINUS => a.checked_sub(b).map(ConstVal::Int),
        SyntaxKind::STAR => a.checked_mul(b).map(ConstVal::Int),
        SyntaxKind::SLASH => {
            if b == 0 {
                None
            } else {
                a.checked_div(b).map(ConstVal::Int)
            }
        }
        SyntaxKind::PERCENT => {
            if b == 0 {
                None
            } else {
                a.checked_rem(b).map(ConstVal::Int)
            }
        }
        SyntaxKind::LT => Some(ConstVal::Bool(a < b)),
        SyntaxKind::LT_EQ => Some(ConstVal::Bool(a <= b)),
        SyntaxKind::GT => Some(ConstVal::Bool(a > b)),
        SyntaxKind::GT_EQ => Some(ConstVal::Bool(a >= b)),
        SyntaxKind::EQ_EQ => Some(ConstVal::Bool(a == b)),
        SyntaxKind::BANG_EQ => Some(ConstVal::Bool(a != b)),
        SyntaxKind::AMP => Some(ConstVal::Int(a & b)),
        SyntaxKind::PIPE => Some(ConstVal::Int(a | b)),
        SyntaxKind::CARET => Some(ConstVal::Int(a ^ b)),
        SyntaxKind::SHL => u32::try_from(b & 63)
            .ok()
            .map(|s| ConstVal::Int(a.wrapping_shl(s))),
        SyntaxKind::SHR => u32::try_from(b & 63)
            .ok()
            .map(|s| ConstVal::Int(a.wrapping_shr(s))),
        SyntaxKind::USHR => u32::try_from(b & 63)
            .ok()
            .map(|s| ConstVal::Int(((a as u64).wrapping_shr(s)) as i64)),
        _ => None,
    }
}

fn eval_new_expr(
    node: &SyntaxNode,
    vars: &HashMap<String, ConstVal>,
    depth: usize,
) -> Option<ConstVal> {
    let class_name = node
        .children()
        .find(|c| c.kind() == SyntaxKind::CLASS_TYPE)
        .and_then(|ct| crate::scanner::utilities::simple_class_type_name(&ct))?;

    if !matches!(
        class_name.as_str(),
        "String" | "StringBuilder" | "StringBuffer"
    ) {
        return None;
    }

    let arg_list = node.children().find(|c| c.kind() == SyntaxKind::ARG_LIST)?;
    let args: Vec<_> = arg_list.children().filter(|c| is_expr(c.kind())).collect();
    if args.is_empty() {
        return Some(ConstVal::Str(String::new()));
    }
    if args.len() == 1 {
        let val = eval_const_expr_depth(&args[0], vars, depth)?;
        if let ConstVal::Str(s) = val {
            return Some(ConstVal::Str(s));
        }
    }
    None
}

fn eval_method_call(
    node: &SyntaxNode,
    vars: &HashMap<String, ConstVal>,
    depth: usize,
) -> Option<ConstVal> {
    let call = MethodCallExpr::cast(node.clone())?;
    let method_name = call.name().map(|t| t.text().to_string())?;
    let receiver = call.receiver()?;
    let args: Vec<SyntaxNode> = call
        .args()
        .map(|al| {
            al.syntax()
                .children()
                .filter(|c| is_expr(c.kind()))
                .collect()
        })
        .unwrap_or_default();

    // Static utility methods (String.valueOf, Integer.parseInt, Math.*, Objects.equals)
    if receiver.syntax().kind() == SyntaxKind::NAME_EXPR {
        let recv_text = receiver.syntax().text().to_string();
        match (recv_text.trim(), method_name.as_str()) {
            ("String", "valueOf") if args.len() == 1 => {
                let v = eval_const_expr_depth(&args[0], vars, depth)?;
                return Some(ConstVal::Str(v.to_java_string()));
            }
            ("Integer" | "Long" | "Short" | "Byte", "parseInt" | "parseLong" | "valueOf")
                if args.len() == 1 =>
            {
                let v = eval_const_expr_depth(&args[0], vars, depth)?;
                return match v {
                    ConstVal::Int(n) => Some(ConstVal::Int(n)),
                    ConstVal::Str(s) => s.trim().parse::<i64>().ok().map(ConstVal::Int),
                    _ => None,
                };
            }
            ("Boolean", "parseBoolean" | "valueOf") if args.len() == 1 => {
                let v = eval_const_expr_depth(&args[0], vars, depth)?;
                return match v {
                    ConstVal::Bool(b) => Some(ConstVal::Bool(b)),
                    ConstVal::Str(s) => Some(ConstVal::Bool(s.eq_ignore_ascii_case("true"))),
                    _ => None,
                };
            }
            ("Math", "abs") if args.len() == 1 => {
                let n = eval_const_expr_depth(&args[0], vars, depth)?.as_int()?;
                return n.checked_abs().map(ConstVal::Int);
            }
            ("Math", "min") if args.len() == 2 => {
                let a = eval_const_expr_depth(&args[0], vars, depth)?.as_int()?;
                let b = eval_const_expr_depth(&args[1], vars, depth)?.as_int()?;
                return Some(ConstVal::Int(a.min(b)));
            }
            ("Math", "max") if args.len() == 2 => {
                let a = eval_const_expr_depth(&args[0], vars, depth)?.as_int()?;
                let b = eval_const_expr_depth(&args[1], vars, depth)?.as_int()?;
                return Some(ConstVal::Int(a.max(b)));
            }
            ("Objects", "equals") if args.len() == 2 => {
                let a = eval_const_expr_depth(&args[0], vars, depth)?;
                let b = eval_const_expr_depth(&args[1], vars, depth)?;
                return Some(ConstVal::Bool(a == b));
            }
            _ => {}
        }
    }

    // Instance methods on constant Strings / StringBuilders
    let recv_val = eval_const_expr_depth(receiver.syntax(), vars, depth)?;
    let s = recv_val.as_str()?;

    match method_name.as_str() {
        "charAt" if args.len() == 1 => {
            let idx = eval_const_expr_depth(&args[0], vars, depth)?.as_int()?;
            let idx = usize::try_from(idx).ok()?;
            s.chars().nth(idx).map(ConstVal::Char)
        }
        "length" if args.is_empty() => i64::try_from(s.chars().count()).ok().map(ConstVal::Int),
        "isEmpty" if args.is_empty() => Some(ConstVal::Bool(s.is_empty())),
        "toString" if args.is_empty() => Some(ConstVal::Str(s.to_string())),
        "toLowerCase" if args.is_empty() => Some(ConstVal::Str(s.to_lowercase())),
        "toUpperCase" if args.is_empty() => Some(ConstVal::Str(s.to_uppercase())),
        "trim" if args.is_empty() => Some(ConstVal::Str(s.trim().to_string())),
        "equals" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Bool(other.as_str() == Some(s)))
        }
        "equalsIgnoreCase" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Bool(
                other.as_str().is_some_and(|o| s.eq_ignore_ascii_case(o)),
            ))
        }
        "contains" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Bool(s.contains(other.as_str()?)))
        }
        "startsWith" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Bool(s.starts_with(other.as_str()?)))
        }
        "endsWith" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Bool(s.ends_with(other.as_str()?)))
        }
        "concat" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Str(format!("{s}{}", other.as_str()?)))
        }
        "append" if args.len() == 1 => {
            let other = eval_const_expr_depth(&args[0], vars, depth)?;
            Some(ConstVal::Str(format!("{s}{}", other.to_java_string())))
        }
        "substring" if args.len() == 1 => {
            let start =
                usize::try_from(eval_const_expr_depth(&args[0], vars, depth)?.as_int()?).ok()?;
            let chars: Vec<char> = s.chars().collect();
            if start <= chars.len() {
                Some(ConstVal::Str(chars[start..].iter().collect()))
            } else {
                None
            }
        }
        "substring" if args.len() == 2 => {
            let start =
                usize::try_from(eval_const_expr_depth(&args[0], vars, depth)?.as_int()?).ok()?;
            let end =
                usize::try_from(eval_const_expr_depth(&args[1], vars, depth)?.as_int()?).ok()?;
            let chars: Vec<char> = s.chars().collect();
            if start <= end && end <= chars.len() {
                Some(ConstVal::Str(chars[start..end].iter().collect()))
            } else {
                None
            }
        }
        "indexOf" if args.len() == 1 => {
            let needle = eval_const_expr_depth(&args[0], vars, depth)?;
            let pos = match needle {
                ConstVal::Str(ref sub) => s
                    .find(sub.as_str())
                    .map(|byte_idx| s[..byte_idx].chars().count()),
                ConstVal::Char(ch) => s.chars().position(|c| c == ch),
                ConstVal::Int(code) => u32::try_from(code)
                    .ok()
                    .and_then(char::from_u32)
                    .and_then(|ch| s.chars().position(|c| c == ch)),
                ConstVal::Bool(_) => return None,
            };
            Some(ConstVal::Int(pos.map_or(-1, |i| i as i64)))
        }
        "replace" if args.len() == 2 => {
            let from = eval_const_expr_depth(&args[0], vars, depth)?;
            let to = eval_const_expr_depth(&args[1], vars, depth)?;
            match (from, to) {
                (ConstVal::Str(f), ConstVal::Str(t)) => Some(ConstVal::Str(s.replace(&f, &t))),
                (ConstVal::Char(f), ConstVal::Char(t)) => {
                    Some(ConstVal::Str(s.replace(f, &t.to_string())))
                }
                _ => None,
            }
        }
        "replace" if args.len() == 3 => {
            // StringBuilder.replace(int start, int end, String str)
            let start =
                usize::try_from(eval_const_expr_depth(&args[0], vars, depth)?.as_int()?).ok()?;
            let end =
                usize::try_from(eval_const_expr_depth(&args[1], vars, depth)?.as_int()?).ok()?;
            let repl = eval_const_expr_depth(&args[2], vars, depth)?;
            let repl_str = repl.as_str()?;
            let chars: Vec<char> = s.chars().collect();
            if start <= end && start <= chars.len() {
                let clamped_end = end.min(chars.len());
                let mut out: String = chars[..start].iter().collect();
                out.push_str(repl_str);
                out.extend(&chars[clamped_end..]);
                Some(ConstVal::Str(out))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_java_int(raw: &str) -> Option<i64> {
    let cleaned = raw.trim().trim_end_matches(['l', 'L']).replace('_', "");
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        i64::from_str_radix(bin, 2).ok()
    } else if cleaned.len() > 1 && cleaned.starts_with('0') {
        i64::from_str_radix(&cleaned[1..], 8).ok()
    } else {
        cleaned.parse::<i64>().ok()
    }
}

fn parse_java_char(raw: &str) -> Option<char> {
    let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut chars = inner.chars();
    let first = chars.next()?;
    if first != '\\' {
        return (chars.next().is_none()).then_some(first);
    }
    let esc = chars.next()?;
    match esc {
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'b' => Some('\u{0008}'),
        'f' => Some('\u{000C}'),
        '\\' => Some('\\'),
        '\'' => Some('\''),
        '"' => Some('"'),
        '0' => Some('\0'),
        'u' => {
            let hex: String = chars.collect();
            u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
        }
        _ => None,
    }
}

fn parse_java_string(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '0' => out.push('\0'),
                other => out.push(other),
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

const fn is_expr(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::LITERAL_EXPR
            | SyntaxKind::NAME_EXPR
            | SyntaxKind::BINARY_EXPR
            | SyntaxKind::UNARY_EXPR
            | SyntaxKind::PAREN_EXPR
            | SyntaxKind::TERNARY_EXPR
            | SyntaxKind::METHOD_CALL_EXPR
            | SyntaxKind::FIELD_ACCESS_EXPR
            | SyntaxKind::ARRAY_ACCESS_EXPR
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::CAST_EXPR
            | SyntaxKind::ASSIGNMENT_EXPR
            | SyntaxKind::INSTANCEOF_EXPR
            | SyntaxKind::SWITCH_EXPR
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_parser::{Lexer, Parser};

    fn parse_expr_from_var_init(java_stmt: &str) -> SyntaxNode {
        let code = format!("class T {{ void f() {{ {java_stmt} }} }}");
        let tokens: Vec<_> = Lexer::new(&code).collect();
        let (green, _errors) = Parser::parse(tokens);
        let root = SyntaxNode::new_root(green);
        root.descendants()
            .find(|n| n.kind() == SyntaxKind::LOCAL_VAR_DECL)
            .expect("LOCAL_VAR_DECL")
            .children()
            .find(|c| is_expr(c.kind()))
            .expect("initializer expression")
    }

    #[test]
    fn evaluates_arithmetic_and_comparisons() {
        let mut vars = HashMap::new();
        vars.insert("num".to_string(), ConstVal::Int(86));
        let expr = parse_expr_from_var_init("boolean b = (7 * 42) - num > 200;");
        assert_eq!(eval_const_expr(&expr, &vars), Some(ConstVal::Bool(true)));
    }

    #[test]
    fn evaluates_string_char_at_and_builder() {
        let mut vars = HashMap::new();
        vars.insert("guess".to_string(), ConstVal::Str("ABC".to_string()));
        let expr = parse_expr_from_var_init("char c = guess.charAt(1);");
        assert_eq!(eval_const_expr(&expr, &vars), Some(ConstVal::Char('B')));

        let sb_expr = parse_expr_from_var_init(
            r#"String s = new StringBuilder("Hello").replace(1, 4, "i").toString();"#,
        );
        assert_eq!(
            eval_const_expr(&sb_expr, &vars),
            Some(ConstVal::Str("Hio".to_string()))
        );
    }

    #[test]
    fn evaluates_ternary_and_short_circuit_logic() {
        let vars = HashMap::new();
        let expr = parse_expr_from_var_init(r#"String s = (10 + 5 > 20) ? unknownVar : "safe";"#);
        assert_eq!(
            eval_const_expr(&expr, &vars),
            Some(ConstVal::Str("safe".to_string()))
        );

        let sc = parse_expr_from_var_init("boolean b = false && unknownMethod();");
        assert_eq!(eval_const_expr(&sc, &vars), Some(ConstVal::Bool(false)));
    }
}
