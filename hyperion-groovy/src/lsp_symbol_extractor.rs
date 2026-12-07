// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! AST-based symbol extractor for Groovy files
//!
//! Extracts:
//! - Package declarations
//! - Import statements
//! - Classes, interfaces, traits, enums
//! - Methods and fields
//! - Top-level functions and properties

use crate::tree_sitter_wrapper::GroovyParser;
pub use hyperion_types::{
    DeclarationImports as ImportMap, DeclarationModifiers as Modifiers, TextRange,
};
use lsp_types::SymbolKind;
use serde::{Deserialize, Serialize};
use tracing::debug;

/// A symbol extracted from Groovy source
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Symbol {
    /// Fully qualified name
    pub fqn: String,
    /// Simple name
    pub simple_name: String,
    /// Location in source
    pub range: TextRange,
    /// Kind of symbol
    pub kind: SymbolKind,
    /// Modifiers
    pub modifiers: Modifiers,
    /// Container FQN
    pub container: Option<String>,
    /// Return type for methods
    pub return_type: Option<String>,
    /// Parameter types for methods
    pub parameters: Vec<String>,
    /// Parent class FQN
    pub parent_class: Option<String>,
    /// Implemented interfaces
    pub interfaces: Vec<String>,
    /// Documentation
    pub documentation: Option<String>,
}

/// Result of symbol extraction
#[derive(Debug, Clone, Default)]
pub struct ExtractionResult {
    /// Package name
    pub package: Option<String>,
    /// Import map
    pub imports: ImportMap,
    /// Extracted symbols
    pub symbols: Vec<Symbol>,
}

/// Extracts LSP-compatible symbols from Groovy source
pub struct LspSymbolExtractor;

impl LspSymbolExtractor {
    /// Extract symbols from Groovy source code
    pub fn extract(source: &str) -> anyhow::Result<ExtractionResult> {
        let mut parser = GroovyParser::new().map_err(|e| anyhow::anyhow!("{}", e))?;
        let tree = parser
            .parse_tree(source)
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let root = tree.root_node();

        let mut result = ExtractionResult {
            imports: Self::default_imports(),
            ..ExtractionResult::default()
        };
        Self::extract_top_level_children(&root, source, &mut result);

        if result.symbols.is_empty() && root.has_error() {
            Self::extract_error_recovery_symbols(source, &result.package, &mut result.symbols);
        }

        debug!(
            "Groovy extraction complete: {} symbols, package={:?}",
            result.symbols.len(),
            result.package
        );
        Ok(result)
    }

    fn extract_top_level_children(
        parent: &tree_sitter::Node,
        source: &str,
        result: &mut ExtractionResult,
    ) {
        let mut cursor = parent.walk();
        for child in parent.children(&mut cursor) {
            match child.kind() {
                "package_declaration" => {
                    result.package = Self::extract_package(&child, source);
                    result.imports.current_package = result.package.clone();
                }
                "import_declaration" => {
                    Self::extract_import(&child, source, &mut result.imports);
                }
                "class_declaration" => {
                    Self::extract_class(&child, source, &result.package, &mut result.symbols);
                }
                "interface_declaration" => {
                    Self::extract_interface(&child, source, &result.package, &mut result.symbols);
                }
                "enum_declaration" => {
                    Self::extract_enum(&child, source, &result.package, &mut result.symbols);
                }
                "method_declaration" | "function_definition" => {
                    // Top-level function (Groovy script)
                    Self::extract_top_level_method(
                        &child,
                        source,
                        &result.package,
                        &mut result.symbols,
                    );
                }
                "ERROR" => {
                    Self::extract_top_level_children(&child, source, result);
                }
                _ => {}
            }
        }
    }

    /// Fallback extractor when tree-sitter-groovy fails to build a `class_declaration`
    /// node due to Groovy syntax quirks such as slashy regex literals (`/\d+\.\d+/`).
    fn extract_error_recovery_symbols(
        source: &str,
        package: &Option<String>,
        symbols: &mut Vec<Symbol>,
    ) {
        let bytes = source.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut brace_depth = 0usize;

        while i < len {
            let b = bytes[i];
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
                continue;
            }
            if b == b'"' || b == b'\'' {
                i = Self::skip_groovy_string(bytes, i, len);
                continue;
            }
            if b == b'{' {
                brace_depth += 1;
                i += 1;
                continue;
            }
            if b == b'}' {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }

            if brace_depth == 0 {
                let decl_kind = [
                    ("class", SymbolKind::CLASS),
                    ("interface", SymbolKind::INTERFACE),
                    ("trait", SymbolKind::INTERFACE),
                    ("enum", SymbolKind::ENUM),
                ]
                .into_iter()
                .find(|(kw, _)| {
                    let kw_len = kw.len();
                    let prev_ok =
                        i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    prev_ok
                        && i + kw_len < len
                        && &bytes[i..i + kw_len] == kw.as_bytes()
                        && bytes[i + kw_len].is_ascii_whitespace()
                });

                if let Some((kw, kind)) = decl_kind {
                    let decl_start = i;
                    let mut j = i + kw.len();
                    while j < len && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let name_start = j;
                    while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                        j += 1;
                    }
                    if j > name_start {
                        let name = &source[name_start..j];
                        let mut body_open = j;
                        while body_open < len
                            && bytes[body_open] != b'{'
                            && bytes[body_open] != b';'
                        {
                            body_open += 1;
                        }
                        if body_open < len && bytes[body_open] == b'{' {
                            let body_end =
                                Self::skip_balanced_delims(bytes, body_open, len, b'{', b'}')
                                    .unwrap_or(len);
                            let fqn = match package {
                                Some(pkg) => format!("{pkg}.{name}"),
                                None => name.to_string(),
                            };
                            symbols.push(Symbol {
                                fqn: fqn.clone(),
                                simple_name: name.to_string(),
                                range: TextRange::new(decl_start as u32, body_end as u32),
                                kind,
                                modifiers: Modifiers::default(),
                                container: package.clone(),
                                return_type: None,
                                parameters: vec![],
                                parent_class: None,
                                interfaces: vec![],
                                documentation: None,
                            });
                            Self::extract_spock_feature_methods_in_range(
                                source, body_open, body_end, &fqn, symbols,
                            );
                            Self::extract_fallback_body_methods(
                                source, body_open, body_end, &fqn, symbols,
                            );
                            i = body_end;
                            continue;
                        }
                    }
                }
            }
            i += 1;
        }
    }

    fn extract_fallback_body_methods(
        source: &str,
        body_open: usize,
        body_end: usize,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        let bytes = source.as_bytes();
        let limit = body_end.min(bytes.len());
        let mut i = body_open + 1;
        let mut depth = 1usize;

        while i < limit {
            let b = bytes[i];
            if b == b'/' && i + 1 < limit && bytes[i + 1] == b'/' {
                i += 2;
                while i < limit && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < limit && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < limit && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(limit);
                continue;
            }
            if b == b'"' || b == b'\'' {
                i = Self::skip_groovy_string(bytes, i, limit);
                continue;
            }
            if b == b'{' {
                depth += 1;
                i += 1;
                continue;
            }
            if b == b'}' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
                i += 1;
                continue;
            }

            if depth == 1 && (i == body_open + 1 || bytes[i - 1] == b'\n') {
                let mut line_start = i;
                while line_start < limit && matches!(bytes[line_start], b' ' | b'\t') {
                    line_start += 1;
                }
                let mut line_end = line_start;
                while line_end < limit && bytes[line_end] != b'\n' {
                    line_end += 1;
                }
                let line = source[line_start..line_end].trim();
                // Match method header like `static List<String> stable(Path docsDir) {`
                if !line.starts_with("//")
                    && !line.starts_with('*')
                    && !line.starts_with('@')
                    && line.ends_with('{')
                {
                    if let Some(paren_idx) = line.find('(') {
                        let before_paren = line[..paren_idx].trim_end();
                        let mut parts = before_paren.split_whitespace();
                        let first = parts.next().unwrap_or("");
                        if !matches!(
                            first,
                            "if" | "for" | "while" | "switch" | "catch" | "synchronized"
                        ) {
                            if let Some(name) = before_paren.split_whitespace().last() {
                                if !name.is_empty()
                                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                                    && !matches!(
                                        name,
                                        "if" | "for"
                                            | "while"
                                            | "switch"
                                            | "catch"
                                            | "class"
                                            | "interface"
                                            | "enum"
                                    )
                                {
                                    let open_brace_abs = line_start + (line_end - line_start - 1);
                                    let mut actual_brace = open_brace_abs;
                                    while actual_brace > line_start && bytes[actual_brace] != b'{' {
                                        actual_brace -= 1;
                                    }
                                    if bytes[actual_brace] == b'{' {
                                        let m_end = Self::skip_balanced_delims(
                                            bytes,
                                            actual_brace,
                                            limit,
                                            b'{',
                                            b'}',
                                        )
                                        .unwrap_or(line_end);
                                        let range = TextRange::new(line_start as u32, m_end as u32);
                                        let already = symbols.iter().any(|s| {
                                            s.container.as_deref() == Some(container_fqn)
                                                && s.simple_name == name
                                                && s.range.start == range.start
                                        });
                                        if !already {
                                            symbols.push(Symbol {
                                                fqn: format!("{container_fqn}.{name}"),
                                                simple_name: name.to_string(),
                                                range,
                                                kind: SymbolKind::METHOD,
                                                modifiers: Modifiers::default(),
                                                container: Some(container_fqn.to_string()),
                                                return_type: None,
                                                parameters: vec![],
                                                parent_class: None,
                                                interfaces: vec![],
                                                documentation: None,
                                            });
                                        }
                                        i = m_end;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }

    /// Groovy injects these imports into every compilation unit. Keeping them
    /// in the canonical import map makes hierarchy, navigation, dependency
    /// invalidation, and usage extraction agree on the same name-resolution
    /// environment.
    fn default_imports() -> ImportMap {
        let mut imports = ImportMap::default();
        for package in [
            "java.io",
            "java.lang",
            "java.net",
            "java.util",
            "groovy.lang",
            "groovy.util",
        ] {
            imports.add_wildcard(package.to_string());
        }
        imports.add_import("BigDecimal".to_string(), "java.math.BigDecimal".to_string());
        imports.add_import("BigInteger".to_string(), "java.math.BigInteger".to_string());
        imports
    }

    fn extract_package(node: &tree_sitter::Node, source: &str) -> Option<String> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "scoped_identifier" || child.kind() == "identifier" {
                return Some(Self::node_text(&child, source).to_string());
            }
        }
        None
    }

    fn extract_import(node: &tree_sitter::Node, source: &str, imports: &mut ImportMap) {
        let text = Self::node_text(node, source).trim();
        let Some(body) = text.strip_prefix("import") else {
            return;
        };
        let body = body.trim();
        let static_body = body
            .strip_prefix("static")
            .filter(|remainder| remainder.chars().next().is_some_and(char::is_whitespace));
        let (is_static, body) = static_body.map_or((false, body), |body| (true, body.trim()));
        let mut words = body.trim_end_matches(';').split_whitespace();
        let Some(written_path) = words.next() else {
            return;
        };
        let alias = (words.next() == Some("as"))
            .then(|| words.next().map(str::to_owned))
            .flatten();
        let is_wildcard = written_path.ends_with(".*");
        let path = written_path.trim_end_matches(".*").to_owned();
        if is_wildcard {
            if is_static {
                imports.add_static_wildcard(path);
            } else {
                imports.add_wildcard(path);
            }
        } else {
            let imported_name = alias
                .unwrap_or_else(|| path.rsplit('.').next().unwrap_or(path.as_str()).to_owned());
            if is_static {
                imports.add_static_import(imported_name, path);
            } else {
                imports.add_import(imported_name, path);
            }
        }
    }

    fn extract_class(
        node: &tree_sitter::Node,
        source: &str,
        package: &Option<String>,
        symbols: &mut Vec<Symbol>,
    ) {
        let name = Self::find_identifier(node, source);
        if name.is_none() {
            return;
        }
        let name = name.unwrap();

        let fqn = match package {
            Some(pkg) => format!("{}.{}", pkg, name),
            None => name.clone(),
        };

        let modifiers = Self::extract_modifiers(node, source);
        let (parent_class, interfaces) = Self::extract_superclass_and_interfaces(node, source);

        symbols.push(Symbol {
            fqn: fqn.clone(),
            simple_name: name.clone(),
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::CLASS,
            modifiers,
            container: package.clone(),
            return_type: None,
            parameters: vec![],
            parent_class,
            interfaces,
            documentation: None,
        });

        // Extract members from class_body
        Self::extract_class_members(node, source, &fqn, symbols);
    }

    fn extract_interface(
        node: &tree_sitter::Node,
        source: &str,
        package: &Option<String>,
        symbols: &mut Vec<Symbol>,
    ) {
        let name = Self::find_identifier(node, source);
        if name.is_none() {
            return;
        }
        let name = name.unwrap();

        let fqn = match package {
            Some(pkg) => format!("{}.{}", pkg, name),
            None => name.clone(),
        };

        let (_, interfaces) = Self::extract_superclass_and_interfaces(node, source);

        symbols.push(Symbol {
            fqn: fqn.clone(),
            simple_name: name.clone(),
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::INTERFACE,
            modifiers: Self::extract_modifiers(node, source),
            container: package.clone(),
            return_type: None,
            parameters: vec![],
            parent_class: None,
            interfaces,
            documentation: None,
        });

        // Extract members
        Self::extract_class_members(node, source, &fqn, symbols);
    }

    fn extract_enum(
        node: &tree_sitter::Node,
        source: &str,
        package: &Option<String>,
        symbols: &mut Vec<Symbol>,
    ) {
        let name = Self::find_identifier(node, source);
        if name.is_none() {
            return;
        }
        let name = name.unwrap();

        let fqn = match package {
            Some(pkg) => format!("{}.{}", pkg, name),
            None => name.clone(),
        };

        let (_, interfaces) = Self::extract_superclass_and_interfaces(node, source);

        symbols.push(Symbol {
            fqn: fqn.clone(),
            simple_name: name.clone(),
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::ENUM,
            modifiers: Self::extract_modifiers(node, source),
            container: package.clone(),
            return_type: None,
            parameters: vec![],
            parent_class: None,
            interfaces,
            documentation: None,
        });

        Self::extract_class_members(node, source, &fqn, symbols);
    }

    fn extract_class_members(
        node: &tree_sitter::Node,
        source: &str,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if matches!(child.kind(), "class_body" | "interface_body" | "enum_body") {
                let mut body_cursor = child.walk();
                for member in child.children(&mut body_cursor) {
                    match member.kind() {
                        "method_declaration" | "function_definition" | "method_definition" => {
                            Self::extract_method(&member, source, container_fqn, symbols);
                        }
                        "constructor_declaration" => {
                            Self::extract_constructor(&member, source, container_fqn, symbols);
                        }
                        "field_declaration" | "declaration" => {
                            Self::extract_field(&member, source, container_fqn, symbols);
                        }
                        "class_declaration" => {
                            // Nested class
                            Self::extract_class(
                                &member,
                                source,
                                &Some(container_fqn.to_string()),
                                symbols,
                            );
                        }
                        "interface_declaration" => {
                            Self::extract_interface(
                                &member,
                                source,
                                &Some(container_fqn.to_string()),
                                symbols,
                            );
                        }
                        "enum_declaration" => {
                            Self::extract_enum(
                                &member,
                                source,
                                &Some(container_fqn.to_string()),
                                symbols,
                            );
                        }
                        _ => {}
                    }
                }
                if child.kind() == "class_body" {
                    Self::extract_spock_feature_methods(&child, source, container_fqn, symbols);
                    if child.has_error() {
                        Self::extract_fallback_body_methods(
                            source,
                            child.start_byte(),
                            child.end_byte(),
                            container_fqn,
                            symbols,
                        );
                    }
                }
            }
        }
    }

    /// Recover Spock quoted feature methods (`def "feature name"() { ... }` or
    /// `void 'feature name'(...) { ... }`) at direct member depth inside a
    /// `class_body`, since `tree-sitter-groovy` parses string-named methods as
    /// `ERROR` nodes.
    fn extract_spock_feature_methods(
        class_body: &tree_sitter::Node,
        source: &str,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        Self::extract_spock_feature_methods_in_range(
            source,
            class_body.start_byte(),
            class_body.end_byte(),
            container_fqn,
            symbols,
        );
    }

    fn extract_spock_feature_methods_in_range(
        source: &str,
        body_start: usize,
        body_end: usize,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        let body_end = body_end.min(source.len());
        if body_start >= body_end
            || !source.is_char_boundary(body_start)
            || !source.is_char_boundary(body_end)
        {
            return;
        }
        let bytes = source.as_bytes();
        let mut i = body_start;
        let mut depth: usize = 0;

        while i < body_end {
            let b = bytes[i];
            // Skip line comments
            if b == b'/' && i + 1 < body_end && bytes[i + 1] == b'/' {
                i += 2;
                while i < body_end && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            // Skip block comments
            if b == b'/' && i + 1 < body_end && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < body_end && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(body_end);
                continue;
            }
            // Skip triple-quoted or regular strings at any depth (quoted method
            // names are consumed explicitly when matching `def`/`void` at depth 1).
            if b == b'"' || b == b'\'' {
                i = Self::skip_groovy_string(bytes, i, body_end);
                continue;
            }
            if b == b'{' {
                depth += 1;
                i += 1;
                continue;
            }
            if b == b'}' {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }

            if depth == 1 && (b == b'd' || b == b'v') {
                let is_ident_boundary = i == body_start
                    || !(bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'$');
                if is_ident_boundary {
                    let kw_len = if source[i..body_end].starts_with("def")
                        && bytes.get(i + 3).is_some_and(u8::is_ascii_whitespace)
                    {
                        Some(3)
                    } else if source[i..body_end].starts_with("void")
                        && bytes.get(i + 4).is_some_and(u8::is_ascii_whitespace)
                    {
                        Some(4)
                    } else {
                        None
                    };

                    if let Some(kw_len) = kw_len {
                        let decl_start = i;
                        let mut j = i + kw_len;
                        while j < body_end && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < body_end && (bytes[j] == b'"' || bytes[j] == b'\'') {
                            let quote = bytes[j];
                            // Only single-line quoted feature names (not triple-quoted)
                            let is_triple =
                                j + 2 < body_end && bytes[j + 1] == quote && bytes[j + 2] == quote;
                            if !is_triple {
                                let name_start = j + 1;
                                let str_end = Self::skip_groovy_string(bytes, j, body_end);
                                if str_end > name_start + 1 && bytes[str_end - 1] == quote {
                                    let name_end = str_end - 1;
                                    let mut k = str_end;
                                    while k < body_end && bytes[k].is_ascii_whitespace() {
                                        k += 1;
                                    }
                                    if k < body_end && bytes[k] == b'(' {
                                        if let Some(after_params) = Self::skip_balanced_delims(
                                            bytes, k, body_end, b'(', b')',
                                        ) {
                                            let mut m = after_params;
                                            while m < body_end && bytes[m].is_ascii_whitespace() {
                                                m += 1;
                                            }
                                            if m < body_end && bytes[m] == b'{' {
                                                let decl_end = Self::skip_balanced_delims(
                                                    bytes, m, body_end, b'{', b'}',
                                                )
                                                .unwrap_or(m + 1);
                                                if let Some(name) = source.get(name_start..name_end)
                                                {
                                                    let name = name.trim();
                                                    if !name.is_empty() {
                                                        let range = TextRange::new(
                                                            decl_start as u32,
                                                            decl_end as u32,
                                                        );
                                                        let already_present =
                                                            symbols.iter().any(|s| {
                                                                s.kind == SymbolKind::METHOD
                                                                    && s.container.as_deref()
                                                                        == Some(container_fqn)
                                                                    && s.simple_name == name
                                                                    && s.range.start == range.start
                                                            });
                                                        if !already_present {
                                                            symbols.push(Symbol {
                                                                fqn: format!(
                                                                    "{container_fqn}.{name}"
                                                                ),
                                                                simple_name: name.to_string(),
                                                                range,
                                                                kind: SymbolKind::METHOD,
                                                                modifiers: Modifiers::default(),
                                                                container: Some(
                                                                    container_fqn.to_string(),
                                                                ),
                                                                return_type: None,
                                                                parameters: vec![],
                                                                parent_class: None,
                                                                interfaces: vec![],
                                                                documentation: None,
                                                            });
                                                        }
                                                    }
                                                }
                                                i = decl_end;
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            i += 1;
        }
    }

    fn skip_groovy_string(bytes: &[u8], start: usize, limit: usize) -> usize {
        let quote = bytes[start];
        if start + 2 < limit && bytes[start + 1] == quote && bytes[start + 2] == quote {
            let mut i = start + 3;
            while i + 2 < limit {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote && bytes[i + 1] == quote && bytes[i + 2] == quote {
                    return i + 3;
                }
                i += 1;
            }
            return limit;
        }
        let mut i = start + 1;
        while i < limit {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                return i + 1;
            }
            if bytes[i] == b'\n' {
                return i + 1;
            }
            i += 1;
        }
        limit
    }

    fn skip_balanced_delims(
        bytes: &[u8],
        start: usize,
        limit: usize,
        open: u8,
        close: u8,
    ) -> Option<usize> {
        if start >= limit || bytes[start] != open {
            return None;
        }
        let mut i = start + 1;
        let mut depth = 1usize;
        while i < limit {
            let b = bytes[i];
            if b == b'/' && i + 1 < limit && bytes[i + 1] == b'/' {
                i += 2;
                while i < limit && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < limit && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < limit && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(limit);
                continue;
            }
            if b == b'"' || b == b'\'' {
                i = Self::skip_groovy_string(bytes, i, limit);
                continue;
            }
            if b == open {
                depth += 1;
            } else if b == close {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            i += 1;
        }
        None
    }

    fn extract_method(
        node: &tree_sitter::Node,
        source: &str,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        let Some(name) = Self::find_method_name(node, source) else {
            return;
        };

        let return_type = Self::find_type(node, source);
        let parameters = Self::extract_parameters(node, source);

        symbols.push(Symbol {
            fqn: format!("{}.{}", container_fqn, name),
            simple_name: name,
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::METHOD,
            modifiers: Self::extract_modifiers(node, source),
            container: Some(container_fqn.to_string()),
            return_type,
            parameters,
            parent_class: None,
            interfaces: vec![],
            documentation: None,
        });
    }

    fn find_method_name(node: &tree_sitter::Node, source: &str) -> Option<String> {
        if let Some(name) = Self::find_identifier(node, source) {
            return Some(name);
        }
        // Spock feature methods use string literals as method names:
        // `def "configure top-level property"() { ... }`
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if matches!(
                child.kind(),
                "string" | "string_literal" | "gstring" | "gstring_literal"
            ) {
                let raw = Self::node_text(&child, source).trim();
                let unquoted = raw
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                    .unwrap_or(raw);
                if !unquoted.is_empty() {
                    return Some(unquoted.to_string());
                }
            }
        }
        None
    }

    fn extract_constructor(
        node: &tree_sitter::Node,
        source: &str,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        let simple_name = container_fqn.rsplit('.').next().unwrap_or(container_fqn);
        let parameters = Self::extract_parameters(node, source);

        symbols.push(Symbol {
            fqn: format!("{}.<init>", container_fqn),
            simple_name: simple_name.to_string(),
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::CONSTRUCTOR,
            modifiers: Self::extract_modifiers(node, source),
            container: Some(container_fqn.to_string()),
            return_type: None,
            parameters,
            parent_class: None,
            interfaces: vec![],
            documentation: None,
        });
    }

    fn extract_field(
        node: &tree_sitter::Node,
        source: &str,
        container_fqn: &str,
        symbols: &mut Vec<Symbol>,
    ) {
        // Find variable_declarator for the field name
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "variable_declarator" {
                if let Some(name) = Self::find_identifier(&child, source) {
                    let field_type = Self::find_type(node, source);

                    symbols.push(Symbol {
                        fqn: format!("{}.{}", container_fqn, name),
                        simple_name: name,
                        range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
                        kind: SymbolKind::FIELD,
                        modifiers: Self::extract_modifiers(node, source),
                        container: Some(container_fqn.to_string()),
                        return_type: field_type,
                        parameters: vec![],
                        parent_class: None,
                        interfaces: vec![],
                        documentation: None,
                    });
                }
            }
        }
    }

    fn extract_top_level_method(
        node: &tree_sitter::Node,
        source: &str,
        package: &Option<String>,
        symbols: &mut Vec<Symbol>,
    ) {
        let name = Self::find_identifier(node, source);
        if name.is_none() {
            return;
        }
        let name = name.unwrap();

        let fqn = match package {
            Some(pkg) => format!("{}.{}", pkg, name),
            None => name.clone(),
        };

        symbols.push(Symbol {
            fqn,
            simple_name: name,
            range: TextRange::new(node.start_byte() as u32, node.end_byte() as u32),
            kind: SymbolKind::FUNCTION,
            modifiers: Self::extract_modifiers(node, source),
            container: package.clone(),
            return_type: Self::find_type(node, source),
            parameters: Self::extract_parameters(node, source),
            parent_class: None,
            interfaces: vec![],
            documentation: None,
        });
    }

    fn find_identifier(node: &tree_sitter::Node, source: &str) -> Option<String> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "identifier" {
                return Some(Self::node_text(&child, source).to_string());
            }
        }
        None
    }

    fn find_type(node: &tree_sitter::Node, source: &str) -> Option<String> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "type_identifier"
                | "scoped_type_identifier"
                | "integral_type"
                | "floating_point_type"
                | "boolean_type"
                | "void_type"
                | "generic_type"
                | "array_type" => {
                    return Some(Self::node_text(&child, source).to_string());
                }
                _ => {}
            }
        }
        None
    }

    fn extract_parameters(node: &tree_sitter::Node, source: &str) -> Vec<String> {
        let mut params = vec![];
        let mut cursor = node.walk();

        for child in node.children(&mut cursor) {
            if child.kind() == "formal_parameters" {
                let mut params_cursor = child.walk();
                for param in child.children(&mut params_cursor) {
                    if param.kind() == "formal_parameter" {
                        if let Some(param_type) = Self::find_type(&param, source) {
                            params.push(param_type);
                        }
                    }
                }
            }
        }

        params
    }

    fn extract_modifiers(node: &tree_sitter::Node, source: &str) -> Modifiers {
        let mut modifiers = Modifiers::default();
        let mut cursor = node.walk();

        for child in node.children(&mut cursor) {
            if child.kind() == "modifiers" {
                let text = Self::node_text(&child, source);
                modifiers.is_public = text.contains("public");
                modifiers.is_private = text.contains("private");
                modifiers.is_protected = text.contains("protected");
                modifiers.is_static = text.contains("static");
                modifiers.is_final = text.contains("final");
                modifiers.is_abstract = text.contains("abstract");
            }
        }

        modifiers
    }

    fn extract_superclass_and_interfaces(
        node: &tree_sitter::Node,
        source: &str,
    ) -> (Option<String>, Vec<String>) {
        let mut parent_class = None;
        let mut interfaces = vec![];
        let mut cursor = node.walk();

        for child in node.children(&mut cursor) {
            match child.kind() {
                "superclass" => {
                    if let Some(type_id) = Self::find_type(&child, source) {
                        parent_class = Some(Self::erase_type_arguments(&type_id));
                    }
                }
                "super_interfaces" | "interfaces" | "extends_interfaces" => {
                    Self::collect_declared_types(&child, source, &mut interfaces);
                }
                _ => {}
            }
        }

        (parent_class, interfaces)
    }

    /// Collect the direct types in an `implements`/interface `extends` list.
    ///
    /// Tree-sitter nests the actual entries below a `type_list`; walking only
    /// the clause's immediate children therefore sees no interfaces at all.
    /// Stop at each complete type node so generic arguments are not mistaken
    /// for additional implemented interfaces.
    fn collect_declared_types(node: &tree_sitter::Node, source: &str, result: &mut Vec<String>) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "type_identifier" | "scoped_type_identifier" | "generic_type" => {
                    result.push(Self::erase_type_arguments(Self::node_text(&child, source)));
                }
                _ => Self::collect_declared_types(&child, source, result),
            }
        }
    }

    fn erase_type_arguments(type_name: &str) -> String {
        let mut depth = 0_u32;
        type_name
            .chars()
            .filter(|ch| match ch {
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
            .collect::<String>()
            .trim()
            .to_string()
    }

    fn node_text<'a>(node: &tree_sitter::Node, source: &'a str) -> &'a str {
        &source[node.start_byte()..node.end_byte()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_class_with_methods() {
        let source = r#"
package com.example

class User {
    String name
    int age

    String getName() {
        return name
    }

    void setName(String name) {
        this.name = name
    }
}
"#;

        let result = LspSymbolExtractor::extract(source).unwrap();

        assert_eq!(result.package.as_deref(), Some("com.example"));
        assert!(result
            .symbols
            .iter()
            .any(|s| s.fqn == "com.example.User" && s.kind == SymbolKind::CLASS));
        assert!(result
            .symbols
            .iter()
            .any(|s| s.fqn == "com.example.User.getName" && s.kind == SymbolKind::METHOD));
        assert!(result
            .symbols
            .iter()
            .any(|s| s.fqn == "com.example.User.setName" && s.kind == SymbolKind::METHOD));
        assert!(result
            .symbols
            .iter()
            .any(|s| s.fqn == "com.example.User.name" && s.kind == SymbolKind::FIELD));
    }

    #[test]
    fn test_extract_imports() {
        let source = r#"
package com.example

import java.util.List
import java.util.Map
import java.time.*
import static java.lang.Math.PI
import static java.lang.Math.max as maximum
import static java.util.Collections.*

class Test {}
"#;

        let result = LspSymbolExtractor::extract(source).unwrap();

        assert_eq!(
            result.imports.explicit.get("List"),
            Some(&"java.util.List".to_string())
        );
        assert_eq!(
            result.imports.explicit.get("Map"),
            Some(&"java.util.Map".to_string())
        );
        assert_eq!(
            result.imports.static_imports_named("PI").next(),
            Some("java.lang.Math.PI")
        );
        assert_eq!(
            result.imports.static_imports_named("maximum").next(),
            Some("java.lang.Math.max")
        );
        assert!(result.imports.wildcards.contains(&"java.time".to_string()));
        for implicit in [
            "java.io",
            "java.lang",
            "java.net",
            "java.util",
            "groovy.lang",
            "groovy.util",
        ] {
            assert!(
                result.imports.wildcards.contains(&implicit.to_string()),
                "missing Groovy default import {implicit}"
            );
        }
        assert_eq!(
            result.imports.explicit.get("BigDecimal"),
            Some(&"java.math.BigDecimal".to_string())
        );
        assert_eq!(
            result.imports.explicit.get("BigInteger"),
            Some(&"java.math.BigInteger".to_string())
        );
        assert_eq!(result.imports.static_wildcards, ["java.util.Collections"]);
    }

    #[test]
    fn explicit_import_overrides_groovy_default_type_import() {
        let result = LspSymbolExtractor::extract(
            "import custom.BigDecimal\nclass UsesCustom { BigDecimal value }",
        )
        .unwrap();

        assert_eq!(
            result.imports.explicit.get("BigDecimal"),
            Some(&"custom.BigDecimal".to_string())
        );
    }

    #[test]
    fn static_prefix_requires_a_token_boundary() {
        let result = LspSymbolExtractor::extract(
            "import staticfoo.Bar\nimport static java.lang.Math.PI\nclass UsesImports {}",
        )
        .unwrap();

        assert_eq!(
            result.imports.explicit.get("Bar").map(String::as_str),
            Some("staticfoo.Bar")
        );
        assert_eq!(
            result.imports.static_imports_named("PI").next(),
            Some("java.lang.Math.PI")
        );
    }

    #[test]
    fn test_extract_gradle_style() {
        let source = r#"
plugins {
    id 'java'
}

dependencies {
    implementation 'junit:junit:4.13'
}
"#;

        // Gradle DSL is script-style, no classes - should extract without errors
        let result = LspSymbolExtractor::extract(source).unwrap();
        assert!(result.package.is_none());
    }

    #[test]
    fn test_extracts_class_interface_and_enum_inheritance() {
        let source = r#"
package app

abstract class Child<T> extends Base<T> implements Api, local.Other {}
class Qualified extends local.Base {}
interface Combined extends Api, local.Other {}
enum Mode implements Api { ON }
"#;

        let result = LspSymbolExtractor::extract(source).unwrap();
        let symbol = |name: &str| {
            result
                .symbols
                .iter()
                .find(|symbol| symbol.simple_name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };

        let child = symbol("Child");
        assert_eq!(child.parent_class.as_deref(), Some("Base"));
        assert_eq!(child.interfaces, ["Api", "local.Other"]);

        let qualified = symbol("Qualified");
        assert_eq!(qualified.parent_class.as_deref(), Some("local.Base"));

        let combined = symbol("Combined");
        assert_eq!(combined.interfaces, ["Api", "local.Other"]);

        let mode = symbol("Mode");
        assert_eq!(mode.interfaces, ["Api"]);
    }

    #[test]
    fn test_extracts_spock_specification_and_feature_methods() {
        let source = r#"
package org.spockframework.builder

import spock.lang.Specification

class PojoBuilderSpec extends Specification {
    Person person = new Person()

    def "configure top-level property"() {
        when:
        person.name = "fred"

        then:
        person.name == "fred"
    }

    def helperMethod() {
        return true
    }
}
"#;
        let result = LspSymbolExtractor::extract(source).unwrap();
        let names: Vec<_> = result
            .symbols
            .iter()
            .map(|s| s.simple_name.as_str())
            .collect();
        assert!(
            names.contains(&"PojoBuilderSpec"),
            "expected PojoBuilderSpec in {names:?}"
        );
        assert!(
            names.contains(&"configure top-level property"),
            "expected quoted Spock feature method in {names:?}"
        );
        assert!(
            names.contains(&"helperMethod"),
            "expected helperMethod in {names:?}"
        );
    }

    #[test]
    fn test_extracts_compile_static_class_with_slashy_regex() {
        let source = r#"
package org.spockframework.gradle

import groovy.transform.CompileStatic
import java.nio.file.Path

@CompileStatic
class DocVersions {
  private static final String STABLE_REGEX = /\d+\.\d+(\.\d+)?/
  private static final String SNAPSHOT_REGEX = /\d+\.\d+(\.\d+)?-SNAPSHOT/

  static List<String> stable(Path docsDir) {
    versionDirs(docsDir)
      .findAll { it ==~ STABLE_REGEX }
  }

  static String latestStable(Path docsDir) {
    stable(docsDir)[0]
  }

  private static List<String> versionDirs(Path docsDir) {
    return []
  }
}
"#;
        let result = LspSymbolExtractor::extract(source).unwrap();
        let names: Vec<_> = result
            .symbols
            .iter()
            .map(|s| s.simple_name.as_str())
            .collect();
        assert!(
            names.contains(&"DocVersions"),
            "expected DocVersions in {names:?}"
        );
        assert!(names.contains(&"stable"), "expected stable in {names:?}");
        assert!(
            names.contains(&"latestStable"),
            "expected latestStable in {names:?}"
        );
        assert!(
            names.contains(&"versionDirs"),
            "expected versionDirs in {names:?}"
        );
    }
}
