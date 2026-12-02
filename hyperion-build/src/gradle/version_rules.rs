// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Build script rules that change versions or remove modules without adding
//! dependencies: dependency constraints, `resolutionStrategy.force` and
//! excludes on a whole configuration.

use super::syntax::{closing_delimiter, find_blocks};
use regex::Regex;
use std::sync::LazyLock;

/// `implementation("g:a:v")` or `api 'g:a:v'` inside a `constraints { }` block.
static CONSTRAINT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b(\w+)\s*\(?\s*['"]([^'"$\s]+:[^'"$\s]+)['"]"#).unwrap());
/// The string arguments of `force 'g:a:v', 'g:b:v'` or `force("g:a:v")`.
static FORCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bforce\s*\(?\s*((?:['"][^'"\n]+['"]\s*,?\s*)+)"#).unwrap());
static STRING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"['"]([^'"\n]+)['"]"#).unwrap());
/// `configurations.all {`, `configurations.implementation {` or
/// `configurations.named("implementation") {`.
static DOTTED_CONFIGURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bconfigurations\s*\.\s*(\w+)\s*(?:\(\s*['"](\w+)['"]\s*\))?\s*\{"#).unwrap()
});
/// A block inside `configurations { }`: `implementation {`, `all {` or
/// `named("implementation") {`.
static NESTED_CONFIGURATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b(\w+)\s*(?:\(\s*['"](\w+)['"]\s*\))?\s*\{"#).unwrap());

/// The `(configuration, coordinates)` of each constraint in `content`.
pub(crate) fn constraints(content: &str) -> Vec<(String, String)> {
    find_blocks(content, "constraints")
        .flat_map(|block| {
            CONSTRAINT_RE
                .captures_iter(block.body)
                .map(|cap| (cap[1].to_string(), cap[2].to_string()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The coordinates passed to `force` in `resolutionStrategy` blocks.
pub(crate) fn forced_modules(content: &str) -> Vec<String> {
    let mut forced = Vec::new();
    let mut strategies: Vec<&str> = find_blocks(content, "resolutionStrategy")
        .map(|block| block.body)
        .collect();
    // `resolutionStrategy.force 'g:a:v'` names no block.
    strategies.extend(
        content
            .match_indices("resolutionStrategy.")
            .map(|(start, _)| {
                &content[start
                    ..content[start..]
                        .find('\n')
                        .map_or(content.len(), |end| start + end)]
            }),
    );
    for strategy in strategies {
        for cap in FORCE_RE.captures_iter(strategy) {
            for literal in STRING_RE.captures_iter(&cap[1]) {
                if literal[1].matches(':').count() >= 2 {
                    forced.push(literal[1].to_string());
                }
            }
        }
    }
    forced
}

/// The `(configuration, group, module)` excludes declared on configurations.
/// `all` and `configureEach` apply to every configuration and come back as
/// `all`. A missing group or module is `*`.
pub(crate) fn configuration_exclusions(content: &str) -> Vec<(String, String, String)> {
    let mut rules = Vec::new();
    let mut add = |configuration: &str, body: &str| {
        let configuration = match configuration {
            "configureEach" | "each" => "all",
            other => other,
        };
        for (group, module) in super::parser::exclusion_rules(body) {
            rules.push((configuration.to_string(), group, module));
        }
    };
    for cap in DOTTED_CONFIGURATION_RE.captures_iter(content) {
        let open = cap.get(0).unwrap().end() - 1;
        if let Some(close) = closing_delimiter(content, open) {
            let name = cap.get(2).map_or(&cap[1], |named| named.as_str());
            add(name, &content[open + 1..close]);
        }
    }
    for block in find_blocks(content, "configurations").filter(|block| block.argument.is_none()) {
        let body = block.body;
        let mut from = 0;
        while let Some(cap) = NESTED_CONFIGURATION_RE.captures_at(body, from) {
            let open = cap.get(0).unwrap().end() - 1;
            let Some(close) = closing_delimiter(body, open) else {
                break;
            };
            let name = cap.get(2).map_or(&cap[1], |named| named.as_str());
            add(name, &body[open + 1..close]);
            from = close + 1;
        }
    }
    rules
}

/// Whether an exclude declared on `configuration` applies to a dependency
/// declared in `declared_in`. Excludes on `implementation`, `api` or a main
/// classpath reach every classpath, because the test ones extend them.
pub(crate) fn exclusion_applies(configuration: &str, declared_in_test: bool) -> bool {
    let configuration = configuration.to_ascii_lowercase();
    !configuration.starts_with("test") || declared_in_test
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constraints_are_read_from_their_block_only() {
        let content = r#"dependencies {
            implementation("x:direct:1")
            constraints {
                implementation("com.example:beta:1.5")
                api 'com.example:gamma:1.0'
            }
        }"#;
        assert_eq!(
            constraints(content),
            [
                (
                    "implementation".to_string(),
                    "com.example:beta:1.5".to_string()
                ),
                ("api".to_string(), "com.example:gamma:1.0".to_string()),
            ]
        );
    }

    #[test]
    fn forced_modules_are_read_in_every_form() {
        let content = r#"
            configurations.all { resolutionStrategy { force 'g:a:1', 'g:b:2' } }
            configurations.all { resolutionStrategy.force("g:c:3") }
        "#;
        assert_eq!(forced_modules(content), ["g:a:1", "g:b:2", "g:c:3"]);
    }

    #[test]
    fn configuration_excludes_are_read_in_every_form() {
        let content = r#"
            configurations {
                implementation { exclude group: 'g', module: 'a' }
                all { exclude(group = "h") }
            }
            configurations.testImplementation { exclude module: 'b' }
            configurations.named("runtimeOnly") { exclude(module = "c") }
        "#;
        let mut rules = configuration_exclusions(content);
        rules.sort();
        assert_eq!(
            rules,
            [
                ("all".into(), "h".into(), "*".into()),
                ("implementation".into(), "g".into(), "a".into()),
                ("runtimeOnly".into(), "*".into(), "c".into()),
                ("testImplementation".into(), "*".into(), "b".into()),
            ]
        );
    }
}
