// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Module import declarations, `import module java.base;` (JLS §7.5.5, final
//! in Java 25). `module` is a contextual keyword, so a package of that name
//! must keep working.

use hyperion_parser::syntax::{AstNode, ImportDecl};
use hyperion_parser::{Lexer, Parser, SyntaxKind, SyntaxNode};

fn parse(source: &str) -> (SyntaxNode, Vec<String>) {
    let tokens = Lexer::new(source).collect();
    let (green, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green);
    assert_eq!(root.text().to_string(), source, "tree must stay lossless");
    (root, errors.iter().map(|e| format!("{e:?}")).collect())
}

fn imports(root: &SyntaxNode) -> Vec<ImportDecl> {
    root.descendants().filter_map(ImportDecl::cast).collect()
}

#[test]
fn module_import_parses_without_errors() {
    let (root, errors) =
        parse("import module java.base;\n\nclass A { java.util.List<String> xs; }\n");
    assert!(errors.is_empty(), "{errors:?}");
    let imports = imports(&root);
    assert_eq!(imports.len(), 1);
    assert!(imports[0].is_module());
    assert!(!imports[0].is_static());
    assert!(!imports[0].is_wildcard());
    assert_eq!(
        imports[0].path().unwrap().syntax().text().to_string(),
        "java.base"
    );
}

#[test]
fn module_import_with_a_longer_module_name_and_other_imports() {
    let source = "package p;\nimport module java.base;\nimport module  jdk.httpserver ;\nimport java.util.List;\nimport static java.lang.Math.abs;\nclass A {}\n";
    let (root, errors) = parse(source);
    assert!(errors.is_empty(), "{errors:?}");
    let kinds: Vec<_> = imports(&root).iter().map(ImportDecl::is_module).collect();
    assert_eq!(kinds, [true, true, false, false]);
}

#[test]
fn package_named_module_is_still_an_ordinary_import() {
    let source =
        "import module.Foo;\nimport module.sub.*;\nimport static module.Util.helper;\nclass A {}\n";
    let (root, errors) = parse(source);
    assert!(errors.is_empty(), "{errors:?}");
    let imports = imports(&root);
    assert_eq!(imports.len(), 3);
    assert!(imports.iter().all(|import| !import.is_module()));
    assert!(root.descendants().all(|n| n.kind() != SyntaxKind::ERROR));
}

#[test]
fn malformed_module_imports_report_errors() {
    for source in [
        "import module java.base\nclass A {}\n",
        "import module java.base.*;\nclass A {}\n",
        "import module java.;\nclass A {}\n",
    ] {
        let (_, errors) = parse(source);
        assert!(!errors.is_empty(), "{source} should be an error");
    }
}
