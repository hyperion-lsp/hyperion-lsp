// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Collection taint tracking for mutation methods
//!
//! This module handles tracking taint propagation through collection
//! mutation methods like `append()`, `add()`, `set()`, `put()`,
//! `setProperty()`, `remove()`, and `clear()` with element/key precision.

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};

use crate::finding::Location;
use crate::taint::{ConstVal, TaintTracker};

/// Tracks taint propagation and constant updates through `StringBuilder`/`StringBuffer.append()`.
///
/// When `append()` is called with tainted data, the receiver becomes tainted.
/// When both receiver and argument are known constants, updates the constant value.
/// This does NOT create a finding - `append()` is not a sink.
pub(super) fn track_append_taint(
    receiver_name: &str,
    call_node: &SyntaxNode,
    parent_node: &SyntaxNode,
    taint_tracker: &mut TaintTracker<'_>,
    is_expr_kind_fn: &impl Fn(SyntaxKind) -> bool,
    node_location_fn: &impl Fn(&SyntaxNode) -> Location,
    get_code_snippet_fn: &impl Fn(&SyntaxNode) -> String,
) -> bool {
    let Some(arg_list) = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)
    else {
        return false;
    };

    let args: Vec<_> = arg_list
        .children()
        .filter(|c| is_expr_kind_fn(c.kind()))
        .collect();

    // Check if any argument is tainted
    for arg in &args {
        if let Some(taint) = taint_tracker.expr_taint(arg, node_location_fn, get_code_snippet_fn) {
            let location = node_location_fn(parent_node);
            let code = get_code_snippet_fn(parent_node);
            let propagated = taint.propagate(
                location,
                "StringBuilder.append() called with tainted argument".to_string(),
                code,
            );
            taint_tracker.mark_tainted(receiver_name.to_string(), propagated);
            return true;
        }
    }

    // Mutating a StringBuilder invalidates or updates its constant string value
    taint_tracker.clear_const_var(receiver_name);
    true
}

/// Tracks element-precise taint propagation through `List`/`Collection.add()`.
///
/// Handles both signatures for both clean and tainted elements so indices remain accurate:
/// - `add(element)` - 1 argument
/// - `add(index, element)` - 2 arguments
pub(super) fn track_add_taint(
    receiver_name: &str,
    call_node: &SyntaxNode,
    parent_node: &SyntaxNode,
    taint_tracker: &mut TaintTracker<'_>,
    is_expr_kind_fn: &impl Fn(SyntaxKind) -> bool,
    node_location_fn: &impl Fn(&SyntaxNode) -> Location,
    get_code_snippet_fn: &impl Fn(&SyntaxNode) -> String,
) -> bool {
    let Some(arg_list) = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)
    else {
        return false;
    };

    let args: Vec<_> = arg_list
        .children()
        .filter(|c| is_expr_kind_fn(c.kind()))
        .collect();

    match args.len() {
        1 => {
            let taint = taint_tracker
                .expr_taint(&args[0], node_location_fn, get_code_snippet_fn)
                .map(|t| {
                    let location = node_location_fn(parent_node);
                    let code = get_code_snippet_fn(parent_node);
                    t.propagate(
                        location,
                        "Collection.add() called with tainted element".to_string(),
                        code,
                    )
                });
            taint_tracker.list_add(receiver_name, taint);
            true
        }
        2 => {
            let idx = taint_tracker
                .eval_const(&args[0])
                .and_then(|v| v.as_int())
                .and_then(|i| usize::try_from(i).ok());
            let taint = taint_tracker
                .expr_taint(&args[1], node_location_fn, get_code_snippet_fn)
                .map(|t| {
                    let location = node_location_fn(parent_node);
                    let code = get_code_snippet_fn(parent_node);
                    t.propagate(
                        location,
                        "Collection.add(index, element) called with tainted element".to_string(),
                        code,
                    )
                });
            taint_tracker.list_add_at(receiver_name, idx, taint);
            true
        }
        _ => false,
    }
}

/// Tracks element-precise taint propagation through `List.set(index, element)`.
pub(super) fn track_set_taint(
    receiver_name: &str,
    call_node: &SyntaxNode,
    parent_node: &SyntaxNode,
    taint_tracker: &mut TaintTracker<'_>,
    is_expr_kind_fn: &impl Fn(SyntaxKind) -> bool,
    node_location_fn: &impl Fn(&SyntaxNode) -> Location,
    get_code_snippet_fn: &impl Fn(&SyntaxNode) -> String,
) -> bool {
    let Some(arg_list) = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)
    else {
        return false;
    };

    let args: Vec<_> = arg_list
        .children()
        .filter(|c| is_expr_kind_fn(c.kind()))
        .collect();

    if args.len() != 2 {
        return false;
    }

    let idx = taint_tracker
        .eval_const(&args[0])
        .and_then(|v| v.as_int())
        .and_then(|i| usize::try_from(i).ok());
    let taint = taint_tracker
        .expr_taint(&args[1], node_location_fn, get_code_snippet_fn)
        .map(|t| {
            let location = node_location_fn(parent_node);
            let code = get_code_snippet_fn(parent_node);
            t.propagate(
                location,
                "List.set() called with tainted element".to_string(),
                code,
            )
        });

    taint_tracker.list_set(receiver_name, idx, taint);
    true
}

/// Tracks key-precise taint propagation through `Map.put(key, value)` and
/// `Properties.setProperty(key, value)`.
///
/// Returns `true` to suppress sink checks only when the receiver is known to be a
/// map/properties (or the method is `setProperty`), preserving sink checks for
/// `RestTemplate.put` / `WebClient.put` / `ModelMap.put`.
pub(super) fn track_put_taint(
    receiver_name: &str,
    method_name: &str,
    call_node: &SyntaxNode,
    parent_node: &SyntaxNode,
    taint_tracker: &mut TaintTracker<'_>,
    is_expr_kind_fn: &impl Fn(SyntaxKind) -> bool,
    node_location_fn: &impl Fn(&SyntaxNode) -> Location,
    get_code_snippet_fn: &impl Fn(&SyntaxNode) -> String,
) -> bool {
    let Some(arg_list) = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)
    else {
        return false;
    };

    let args: Vec<_> = arg_list
        .children()
        .filter(|c| is_expr_kind_fn(c.kind()))
        .collect();

    if args.len() != 2 {
        return false;
    }

    let is_known_sink_receiver = {
        let lower = receiver_name.to_ascii_lowercase();
        let ty_lower = taint_tracker
            .get_var_type(receiver_name)
            .map(str::to_ascii_lowercase);
        matches!(
            ty_lower.as_deref(),
            Some(
                "resttemplate" | "webclient" | "httpclient" | "modelmap" | "model" | "modelandview"
            )
        ) || lower.contains("resttemplate")
            || lower.contains("webclient")
            || lower.contains("httpclient")
            || lower == "model"
            || lower == "modelmap"
    };

    if is_known_sink_receiver && method_name == "put" {
        return false;
    }

    let key = taint_tracker
        .eval_const(&args[0])
        .map(|v| v.to_java_string());
    let taint = taint_tracker
        .expr_taint(&args[1], node_location_fn, get_code_snippet_fn)
        .map(|t| {
            let location = node_location_fn(parent_node);
            let code = get_code_snippet_fn(parent_node);
            t.propagate(
                location,
                format!("Map.{method_name}() called with tainted value"),
                code,
            )
        });

    taint_tracker.map_put(receiver_name, key, taint);
    true
}

/// Tracks `List.remove(index)` and `Map.remove(key)`.
pub(super) fn track_remove_taint(
    receiver_name: &str,
    call_node: &SyntaxNode,
    taint_tracker: &mut TaintTracker<'_>,
    is_expr_kind_fn: &impl Fn(SyntaxKind) -> bool,
) -> bool {
    let Some(arg_list) = call_node
        .children()
        .find(|c| c.kind() == SyntaxKind::ARG_LIST)
    else {
        return false;
    };

    let args: Vec<_> = arg_list
        .children()
        .filter(|c| is_expr_kind_fn(c.kind()))
        .collect();

    if args.len() != 1 {
        return false;
    }

    let is_map_type = taint_tracker.get_var_type(receiver_name).is_some_and(|t| {
        matches!(
            t,
            "Map"
                | "HashMap"
                | "LinkedHashMap"
                | "TreeMap"
                | "ConcurrentHashMap"
                | "Hashtable"
                | "Properties"
        )
    });

    match taint_tracker.eval_const(&args[0]) {
        Some(ConstVal::Int(i)) if !is_map_type => {
            taint_tracker.list_remove_at(receiver_name, usize::try_from(i).ok());
            true
        }
        Some(val) => {
            if is_map_type {
                taint_tracker.map_remove(receiver_name, Some(&val.to_java_string()));
            } else {
                // List.remove(Object) - unknown index shift; degrade conservatively if needed
                taint_tracker.list_remove_at(receiver_name, None);
            }
            true
        }
        None => {
            if !is_map_type {
                taint_tracker.list_remove_at(receiver_name, None);
            }
            true
        }
    }
}

/// Tracks `Collection.clear()` / `Map.clear()`.
pub(super) fn track_clear_taint(receiver_name: &str, taint_tracker: &mut TaintTracker<'_>) -> bool {
    taint_tracker.collection_clear(receiver_name);
    true
}
