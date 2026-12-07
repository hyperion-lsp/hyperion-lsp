// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Code Lens Provider
//!
//! Provides inline actionable information above code elements:
//! - "Run" buttons above executable Java entry points
//!
//! Implementation counts are deliberately not emitted until Hyperion has a
//! portable command that can present a list of locations to the client.

use std::path::Path;

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use hyperion_semantics::db::{FileId, Language, ParseDatabase, SourceDatabase};
use tower_lsp::lsp_types::{CodeLens, Command, Position, Range};
use tracing::debug;

use crate::commands::{RUN_COMMAND, RUN_TEST_COMMAND};
use crate::position_utils::offset_to_position;
use crate::semantic_host::ReadTxn;

/// Provides code lens functionality
#[derive(Default)]
pub struct CodeLensProvider;

impl CodeLensProvider {
    /// Creates a new CodeLensProvider
    pub const fn new() -> Self {
        Self
    }

    /// Get code lenses for a file
    pub fn code_lens(
        &self,
        txn: &ReadTxn,
        file_id: FileId,
        source_text: &str,
    ) -> Result<Vec<CodeLens>, String> {
        self.code_lens_for_file(txn, file_id, source_text, None)
    }

    /// Get code lenses for a file, using `file_path` to compute Kotlin file
    /// facade names (`<File>Kt`) when no `@file:JvmName` is present.
    pub fn code_lens_for_file(
        &self,
        txn: &ReadTxn,
        file_id: FileId,
        source_text: &str,
        file_path: Option<&Path>,
    ) -> Result<Vec<CodeLens>, String> {
        debug!("Computing code lenses for file {:?}", file_id);

        let language = txn.file_language(file_id);
        let mut lenses = Vec::new();

        match language {
            Language::Java => {
                let root = txn.parse_file(file_id).syntax();
                for node in root.descendants() {
                    if node.kind() == SyntaxKind::METHOD_DECL && self.is_main_method(&node) {
                        if let Some(lens) = self.create_run_lens(&node, source_text) {
                            lenses.push(lens);
                        }
                    }
                }
                let scanned = crate::launch::scan::scan_java(source_text);
                Self::push_test_lenses(&scanned, source_text, &mut lenses);
            }
            Language::Kotlin => {
                let file_stem = file_path
                    .and_then(|p| p.file_stem())
                    .and_then(|s| s.to_str())
                    .unwrap_or("Main");
                let scanned = crate::launch::scan::scan_kotlin(source_text, file_stem);
                for class in &scanned.classes {
                    for method in &class.methods {
                        if method.main.is_none() {
                            continue;
                        }
                        let binary_name =
                            method.launch_class.as_deref().unwrap_or(&class.binary_name);
                        let class_name = scanned.qualify(binary_name);
                        let position = offset_to_position(source_text, method.start);
                        let range = Range {
                            start: position,
                            end: Position {
                                line: position.line,
                                character: position.character
                                    + method.name.encode_utf16().count() as u32,
                            },
                        };
                        lenses.push(CodeLens {
                            range,
                            command: Some(Command {
                                title: "▶ Run".to_string(),
                                command: RUN_COMMAND.to_string(),
                                arguments: Some(vec![serde_json::json!({
                                    "className": class_name,
                                })]),
                            }),
                            data: None,
                        });
                    }
                }
                Self::push_test_lenses(&scanned, source_text, &mut lenses);
            }
            Language::Groovy => {
                Self::push_groovy_test_lenses(source_text, &mut lenses);
            }
            Language::Scala => {}
        }

        debug!("Generated {} code lenses", lenses.len());
        Ok(lenses)
    }

    fn push_groovy_test_lenses(source_text: &str, lenses: &mut Vec<CodeLens>) {
        let Ok(extracted) =
            hyperion_groovy::lsp_symbol_extractor::LspSymbolExtractor::extract(source_text)
        else {
            return;
        };

        let is_spock_spec = |sym: &hyperion_groovy::lsp_symbol_extractor::Symbol| -> bool {
            if sym.kind != tower_lsp::lsp_types::SymbolKind::CLASS {
                return false;
            }
            sym.parent_class.as_deref().is_some_and(|parent| {
                let simple = parent.rsplit('.').next().unwrap_or(parent);
                simple == "Specification"
                    || simple.ends_with("Spec")
                    || simple.ends_with("Specification")
            })
        };

        let is_spock_feature_method =
            |method: &hyperion_groovy::lsp_symbol_extractor::Symbol| -> bool {
                let start = (method.range.start as usize).min(source_text.len());
                let end = (method.range.end as usize).min(source_text.len());
                if start >= end
                    || !source_text.is_char_boundary(start)
                    || !source_text.is_char_boundary(end)
                {
                    return false;
                }
                let slice = &source_text[start..end];
                // Skip Spock lifecycle fixtures
                if matches!(
                    method.simple_name.as_str(),
                    "setup" | "cleanup" | "setupSpec" | "cleanupSpec"
                ) {
                    return false;
                }
                // Spock feature methods contain a Spock block label (`given:`, `when:`,
                // `then:`, `expect:`, `where:`) or JUnit `@Test`.
                slice.contains("when:")
                    || slice.contains("then:")
                    || slice.contains("expect:")
                    || slice.contains("given:")
                    || slice.contains("where:")
                    || slice.contains("@Test")
            };

        for class in extracted.symbols.iter().filter(|s| is_spock_spec(s)) {
            if class.modifiers.is_abstract {
                continue;
            }
            let feature_methods: Vec<_> = extracted
                .symbols
                .iter()
                .filter(|s| {
                    s.kind == tower_lsp::lsp_types::SymbolKind::METHOD
                        && s.container.as_deref() == Some(class.fqn.as_str())
                        && is_spock_feature_method(s)
                })
                .collect();
            if feature_methods.is_empty() {
                continue;
            }

            let class_pos = offset_to_position(source_text, class.range.start as usize);
            let class_range = Range {
                start: class_pos,
                end: Position {
                    line: class_pos.line,
                    character: class_pos.character
                        + class.simple_name.encode_utf16().count() as u32,
                },
            };
            lenses.push(CodeLens {
                range: class_range,
                command: Some(Command {
                    title: "▶ Run Tests".to_string(),
                    command: RUN_TEST_COMMAND.to_string(),
                    arguments: Some(vec![serde_json::json!({
                        "className": class.fqn,
                    })]),
                }),
                data: None,
            });

            for method in feature_methods {
                let pos = offset_to_position(source_text, method.range.start as usize);
                let range = Range {
                    start: pos,
                    end: Position {
                        line: pos.line,
                        character: pos.character + method.simple_name.encode_utf16().count() as u32,
                    },
                };
                lenses.push(CodeLens {
                    range,
                    command: Some(Command {
                        title: "▶ Run Test".to_string(),
                        command: RUN_TEST_COMMAND.to_string(),
                        arguments: Some(vec![serde_json::json!({
                            "className": class.fqn,
                            "methodName": method.simple_name,
                        })]),
                    }),
                    data: None,
                });
            }
        }
    }

    fn push_test_lenses(
        scanned: &crate::launch::scan::ScannedFile,
        source_text: &str,
        lenses: &mut Vec<CodeLens>,
    ) {
        for class in &scanned.classes {
            if class.is_facade {
                continue;
            }
            let test_methods: Vec<_> = class.methods.iter().filter(|m| m.is_test).collect();
            let nested_prefix = format!("{}$", class.binary_name);
            let has_nested_tests = scanned.classes.iter().any(|other| {
                other.binary_name.starts_with(&nested_prefix)
                    && other.methods.iter().any(|m| m.is_test)
            });
            if test_methods.is_empty() && !has_nested_tests {
                continue;
            }
            let class_name = scanned.qualify(&class.binary_name);
            let class_pos = offset_to_position(source_text, class.start);
            let simple_class = class
                .binary_name
                .rsplit('$')
                .next()
                .unwrap_or(&class.binary_name);
            lenses.push(CodeLens {
                range: Range {
                    start: class_pos,
                    end: Position {
                        line: class_pos.line,
                        character: class_pos.character + simple_class.encode_utf16().count() as u32,
                    },
                },
                command: Some(Command {
                    title: "▶ Run Tests".to_string(),
                    command: RUN_TEST_COMMAND.to_string(),
                    arguments: Some(vec![serde_json::json!({
                        "className": class_name,
                    })]),
                }),
                data: None,
            });
            for method in test_methods {
                let pos = offset_to_position(source_text, method.start);
                lenses.push(CodeLens {
                    range: Range {
                        start: pos,
                        end: Position {
                            line: pos.line,
                            character: pos.character + method.name.encode_utf16().count() as u32,
                        },
                    },
                    command: Some(Command {
                        title: "▶ Run Test".to_string(),
                        command: RUN_TEST_COMMAND.to_string(),
                        arguments: Some(vec![serde_json::json!({
                            "className": class_name,
                            "methodName": method.name,
                        })]),
                    }),
                    data: None,
                });
            }
        }
    }

    /// Check if a method is a valid Java entry point:
    /// `public static void main(String[] args)`.
    ///
    /// Deliberately does NOT require the enclosing class to be `public` --
    /// `java ClassName` happily launches a package-private top-level class,
    /// only the method's own modifiers/signature matter. Rejects the classic
    /// near-miss signatures: missing `static`, a non-array `String` param
    /// (`main(String args)`), and no-arg `main()`.
    fn is_main_method(&self, method_node: &SyntaxNode) -> bool {
        if self.get_method_name(method_node).as_deref() != Some("main") {
            return false;
        }

        // Modifiers live in the METHOD_DECL's preceding MODIFIER_LIST
        // sibling, wrapped one level deeper in MODIFIER nodes, so use
        // descendants_with_tokens to
        // see through that wrapper rather than children_with_tokens.
        let Some(prev_sibling) = method_node.prev_sibling() else {
            return false;
        };
        if prev_sibling.kind() != SyntaxKind::MODIFIER_LIST {
            return false;
        }
        let mut has_public = false;
        let mut has_static = false;
        for element in prev_sibling.descendants_with_tokens() {
            if let Some(token) = element.as_token() {
                match token.kind() {
                    SyntaxKind::PUBLIC_KW => has_public = true,
                    SyntaxKind::STATIC_KW => has_static = true,
                    _ => {}
                }
            }
        }
        if !has_public || !has_static {
            return false;
        }

        // Return type must be `void`. METHOD_DECL's first child node is
        // always the return type (PRIMITIVE_TYPE/CLASS_TYPE/...).
        let is_void_return = method_node.children().next().is_some_and(|first| {
            first.kind() == SyntaxKind::PRIMITIVE_TYPE
                && first
                    .children_with_tokens()
                    .filter_map(|el| el.into_token())
                    .any(|t| t.kind() == SyntaxKind::VOID_KW)
        });
        if !is_void_return {
            return false;
        }

        // Exactly one parameter, of type `String[]` (a CLASS_TYPE "String"
        // sibling plus an ARRAY_TYPE sibling within the same PARAM node --
        // this grammar represents `Type[] name` as trailing-bracket
        // siblings, not a nested array-of type).
        let Some(param_list) = method_node
            .children()
            .find(|c| c.kind() == SyntaxKind::PARAM_LIST)
        else {
            return false;
        };
        let params: Vec<_> = param_list
            .children()
            .filter(|c| c.kind() == SyntaxKind::PARAM)
            .collect();
        let [param] = params.as_slice() else {
            return false;
        };

        let has_string_type = param
            .children()
            .filter(|c| c.kind() == SyntaxKind::CLASS_TYPE)
            .any(|class_type| {
                class_type
                    .descendants_with_tokens()
                    .filter_map(|el| el.into_token())
                    .filter(|t| t.kind() == SyntaxKind::IDENT)
                    .last()
                    .is_some_and(|t| t.text() == "String")
            });
        let has_array = param.children().any(|c| c.kind() == SyntaxKind::ARRAY_TYPE);

        has_string_type && has_array
    }

    /// Get method name from method declaration node
    fn get_method_name(&self, method_node: &SyntaxNode) -> Option<String> {
        for child in method_node.children_with_tokens() {
            if let Some(token) = child.as_token() {
                if token.kind() == SyntaxKind::IDENT {
                    return Some(token.text().to_string());
                }
            }
        }
        None
    }

    /// Get class/interface name from declaration node
    fn get_class_name(&self, node: &SyntaxNode) -> Option<String> {
        for child in node.children_with_tokens() {
            if let Some(token) = child.as_token() {
                if token.kind() == SyntaxKind::IDENT {
                    return Some(token.text().to_string());
                }
            }
        }
        None
    }

    /// Fully qualified JVM binary name (`pkg.Outer$Inner`) of the class that
    /// declares `method_node`; this is what `java` and `hyperion.run` need.
    fn qualified_class_name(&self, method_node: &SyntaxNode) -> Option<String> {
        let mut names: Vec<String> = method_node
            .ancestors()
            .filter(|ancestor| ancestor.kind().is_type_declaration())
            .filter_map(|ancestor| self.get_class_name(&ancestor))
            .collect();
        if names.is_empty() {
            return None;
        }
        names.reverse();
        let binary = names.join("$");
        let package = method_node
            .ancestors()
            .last()?
            .children()
            .find(|child| child.kind() == SyntaxKind::PACKAGE_DECL)
            .and_then(|decl| {
                decl.children()
                    .find(|child| child.kind() == SyntaxKind::QUALIFIED_NAME)
                    .map(|name| {
                        name.text()
                            .to_string()
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect::<String>()
                    })
            });
        Some(match package {
            Some(package) if !package.is_empty() => format!("{package}.{binary}"),
            _ => binary,
        })
    }

    /// Create a code lens for a `public static void main(String[] args)` entry point.
    fn create_run_lens(&self, method_node: &SyntaxNode, source_text: &str) -> Option<CodeLens> {
        let method_name = self.get_method_name(method_node)?;
        let class_name = self.qualified_class_name(method_node)?;

        let start_offset = method_node.text_range().start();
        let position = offset_to_position(source_text, start_offset.into());

        // LSP positions use UTF-16 code units, not UTF-8 bytes.
        let range = Range {
            start: position,
            end: Position {
                line: position.line,
                character: position.character + method_name.encode_utf16().count() as u32,
            },
        };

        Some(CodeLens {
            range,
            command: Some(Command {
                title: "▶ Run".to_string(),
                command: RUN_COMMAND.to_string(),
                arguments: Some(vec![serde_json::json!({
                    "className": class_name,
                })]),
            }),
            data: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_parser::{lexer::Lexer, parser::Parser};

    // "▶ Run" lens / main-method detection ----------------

    fn make_provider() -> CodeLensProvider {
        CodeLensProvider::new()
    }

    fn parse(code: &str) -> SyntaxNode {
        let tokens: Vec<_> = Lexer::new(code).collect();
        let (green_node, _errors) = Parser::parse(tokens);
        SyntaxNode::new_root(green_node)
    }

    /// Find the METHOD_DECL named `name` anywhere in `node`'s subtree.
    fn find_method_named(
        node: &SyntaxNode,
        name: &str,
        provider: &CodeLensProvider,
    ) -> Option<SyntaxNode> {
        if node.kind() == SyntaxKind::METHOD_DECL
            && provider.get_method_name(node).as_deref() == Some(name)
        {
            return Some(node.clone());
        }
        for child in node.children() {
            if let Some(found) = find_method_named(&child, name, provider) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn test_is_main_method_accepts_valid_signature() {
        let provider = make_provider();
        let root = parse(
            r"
            public class Main {
                public static void main(String[] args) {
                }
            }
        ",
        );
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        assert!(provider.is_main_method(&method));
    }

    #[test]
    fn test_is_main_method_accepts_non_public_class() {
        // `java ClassName` doesn't require the class itself to be `public`,
        // only the method's own modifiers/signature matter.
        let provider = make_provider();
        let root = parse(
            r"
            class Launcher {
                public static void main(String[] args) {
                }
            }
        ",
        );
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        assert!(
            provider.is_main_method(&method),
            "main in a non-public top-level class must still be detected"
        );
    }

    #[test]
    fn test_is_main_method_rejects_non_array_string_param() {
        let provider = make_provider();
        let root = parse(
            r"
            public class Main {
                public static void main(String args) {
                }
            }
        ",
        );
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        assert!(
            !provider.is_main_method(&method),
            "main(String args) (no array) must be rejected"
        );
    }

    #[test]
    fn test_is_main_method_rejects_no_args_no_static() {
        let provider = make_provider();
        let root = parse(
            r"
            public class Main {
                static void main() {
                }
            }
        ",
        );
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        assert!(
            !provider.is_main_method(&method),
            "static void main() with no params (and no `public`) must be rejected"
        );
    }

    #[test]
    fn test_is_main_method_rejects_non_static() {
        let provider = make_provider();
        let root = parse(
            r"
            public class Main {
                public void main(String[] args) {
                }
            }
        ",
        );
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        assert!(
            !provider.is_main_method(&method),
            "non-static main must be rejected"
        );
    }

    #[test]
    fn test_is_main_method_rejects_wrong_name() {
        let provider = make_provider();
        let root = parse(
            r"
            public class Main {
                public static void notMain(String[] args) {
                }
            }
        ",
        );
        let method = find_method_named(&root, "notMain", &provider).expect("notMain not found");
        assert!(!provider.is_main_method(&method));
    }

    #[test]
    fn test_code_lens_emits_run_lens_for_main_method() {
        let provider = make_provider();
        let code = r"
            public class Main {
                public static void main(String[] args) {
                }
            }
        ";
        let root = parse(code);
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        let lens = provider
            .create_run_lens(&method, code)
            .expect("Should produce a Run lens");

        assert_eq!(lens.command.as_ref().unwrap().title, "▶ Run");
        assert_eq!(lens.command.as_ref().unwrap().command, RUN_COMMAND);
        let args = lens.command.unwrap().arguments.unwrap();
        assert_eq!(args[0]["className"], "Main");
    }

    #[test]
    fn test_run_lens_class_name_is_fully_qualified_binary_name() {
        let provider = make_provider();
        let code = r"
            package com.example.app;

            public class Outer {
                public static class Inner {
                    public static void main(String[] args) {
                    }
                }
            }
        ";
        let root = parse(code);
        let method = find_method_named(&root, "main", &provider).expect("main not found");
        let lens = provider
            .create_run_lens(&method, code)
            .expect("Should produce a Run lens");
        let args = lens.command.unwrap().arguments.unwrap();
        assert_eq!(args[0]["className"], "com.example.app.Outer$Inner");
    }

    #[test]
    fn test_kotlin_code_lens_for_top_level_and_companion_main() {
        let host = crate::semantic_host::SemanticHost::for_tests();
        let file_id = FileId::new(10);
        let source = r#"package demo.kt

fun main(args: Array<String>) {
    println(args.size)
}

class App {
    companion object {
        @JvmStatic
        fun main(args: Array<String>) {}
    }
}
"#;
        host.with_db(|db| {
            db.register_file(
                file_id,
                std::sync::Arc::new(source.to_string()),
                Language::Kotlin,
            );
        });

        let provider = make_provider();
        let lenses = provider
            .code_lens_for_file(
                &host.read_now(),
                file_id,
                source,
                Some(Path::new("/repo/src/main/kotlin/demo/kt/Launcher.kt")),
            )
            .expect("kotlin code lenses");

        let class_names: Vec<&str> = lenses
            .iter()
            .filter_map(|l| {
                l.command
                    .as_ref()?
                    .arguments
                    .as_ref()?
                    .first()?
                    .get("className")?
                    .as_str()
            })
            .collect();
        assert_eq!(class_names, vec!["demo.kt.LauncherKt", "demo.kt.App"]);
        assert!(lenses
            .iter()
            .all(|l| l.command.as_ref().unwrap().title == "▶ Run"));
    }

    #[test]
    fn test_code_lens_emits_run_test_lenses_for_java_and_kotlin() {
        let host = crate::semantic_host::SemanticHost::for_tests();
        let java_id = FileId::new(11);
        let java_source = r#"package demo.tests;

import org.junit.jupiter.api.Test;

public class CalculatorTest {
    @Test
    void adds() {}

    @Test
    void subtracts() {}
}
"#;
        let kt_id = FileId::new(12);
        let kt_source = r#"package demo.tests

import org.junit.jupiter.api.Test

class KotlinCalcTest {
    @Test
    fun multiplies() {}
}
"#;
        host.with_db(|db| {
            db.register_file(
                java_id,
                std::sync::Arc::new(java_source.to_string()),
                Language::Java,
            );
            db.register_file(
                kt_id,
                std::sync::Arc::new(kt_source.to_string()),
                Language::Kotlin,
            );
        });

        let provider = make_provider();
        let txn = host.read_now();
        let java_lenses = provider
            .code_lens_for_file(&txn, java_id, java_source, None)
            .expect("java test lenses");
        let java_titles: Vec<&str> = java_lenses
            .iter()
            .map(|l| l.command.as_ref().unwrap().title.as_str())
            .collect();
        assert_eq!(java_titles, vec!["▶ Run Tests", "▶ Run Test", "▶ Run Test"]);
        assert!(java_lenses
            .iter()
            .all(|l| l.command.as_ref().unwrap().command == RUN_TEST_COMMAND));

        let kt_lenses = provider
            .code_lens_for_file(
                &txn,
                kt_id,
                kt_source,
                Some(Path::new(
                    "/repo/src/test/kotlin/demo/tests/KotlinCalcTest.kt",
                )),
            )
            .expect("kotlin test lenses");
        let kt_titles: Vec<&str> = kt_lenses
            .iter()
            .map(|l| l.command.as_ref().unwrap().title.as_str())
            .collect();
        assert_eq!(kt_titles, vec!["▶ Run Tests", "▶ Run Test"]);
        let method_arg = kt_lenses[1]
            .command
            .as_ref()
            .unwrap()
            .arguments
            .as_ref()
            .unwrap()[0]
            .clone();
        assert_eq!(method_arg["className"], "demo.tests.KotlinCalcTest");
        assert_eq!(method_arg["methodName"], "multiplies");
    }

    #[test]
    fn generates_test_code_lenses_for_spock_specification() {
        let groovy_source = r#"package org.spockframework.builder
import spock.lang.Specification
class PojoBuilderSpec extends Specification {
    def setup() {}
    def "configure top-level property"() {
        when:
        def x = 1
        then:
        x == 1
    }
    def helperMethod() {
        return true
    }
}
"#;
        let host = crate::semantic_host::SemanticHost::new(std::sync::Arc::new(
            hyperion_workspace::WorkspaceIndex::new(std::path::PathBuf::from("/tmp")),
        ));
        let groovy_id = FileId::new(903);
        host.with_db(|db| {
            db.register_file(
                groovy_id,
                std::sync::Arc::new(groovy_source.to_string()),
                Language::Groovy,
            );
        });

        let provider = make_provider();
        let txn = host.read_now();
        let lenses = provider
            .code_lens_for_file(
                &txn,
                groovy_id,
                groovy_source,
                Some(Path::new(
                    "/repo/src/test/groovy/org/spockframework/builder/PojoBuilderSpec.groovy",
                )),
            )
            .expect("spock test lenses");
        let titles: Vec<&str> = lenses
            .iter()
            .map(|l| l.command.as_ref().unwrap().title.as_str())
            .collect();
        assert_eq!(titles, vec!["▶ Run Tests", "▶ Run Test"]);
        let method_arg = lenses[1]
            .command
            .as_ref()
            .unwrap()
            .arguments
            .as_ref()
            .unwrap()[0]
            .clone();
        assert_eq!(
            method_arg["className"],
            "org.spockframework.builder.PojoBuilderSpec"
        );
        assert_eq!(method_arg["methodName"], "configure top-level property");
    }
}
