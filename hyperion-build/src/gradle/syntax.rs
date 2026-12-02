// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Small lexical helpers shared by the static Gradle model extractors.

/// Strip line and block comments without treating comment markers inside quoted strings as syntax.
pub(crate) fn strip_comments(content: &str) -> String {
    let mut result = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    let mut quote = None;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if let Some(delimiter) = quote {
            result.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                quote = None;
            }
            continue;
        }

        if matches!(c, '\'' | '"') {
            quote = Some(c);
            result.push(c);
            continue;
        }

        if c != '/' {
            result.push(c);
            continue;
        }

        match chars.peek() {
            Some('/') => {
                chars.next();
                for next in chars.by_ref() {
                    if next == '\n' {
                        result.push('\n');
                        break;
                    }
                }
            }
            Some('*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => result.push(c),
        }
    }

    result
}

/// Split one script line at statement and block boundaries outside quoted text.
pub(crate) fn split_statements(line: &str) -> impl Iterator<Item = &str> {
    let mut quote = None;
    let mut escaped = false;
    line.split(move |c| {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                quote = None;
            }
            false
        } else if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
            false
        } else {
            matches!(c, '{' | '}' | ';')
        }
    })
}

/// A `name { body }` or `name(argument) { body }` block in a build script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block<'a> {
    /// From the first character of `name` to just after the closing brace.
    pub(crate) span: std::ops::Range<usize>,
    /// The text between the parentheses of `name(argument) { body }`.
    pub(crate) argument: Option<&'a str>,
    /// The text between the braces.
    pub(crate) body: &'a str,
}

/// The `name { ... }` and `name(...) { ... }` blocks of `content`, outside
/// quoted text. Blocks nested in a block that was found are skipped.
pub(crate) fn find_blocks<'a>(content: &'a str, name: &'a str) -> impl Iterator<Item = Block<'a>> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let block = next_block(content, from, name)?;
        from = block.span.end;
        Some(block)
    })
}

/// Return the contents of the first named brace block, accounting for nested braces and strings.
pub(crate) fn find_named_block<'a>(content: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(block) = next_block(content, from, name) {
        if block.argument.is_none() {
            return Some(block.body);
        }
        from = block.span.end;
    }
    None
}

/// `content` without its `name { ... }` and `name(...) { ... }` blocks.
pub(crate) fn without_blocks(content: &str, name: &str) -> String {
    let mut result = String::with_capacity(content.len());
    let mut kept_until = 0;
    for block in find_blocks(content, name) {
        result.push_str(&content[kept_until..block.span.start]);
        kept_until = block.span.end;
    }
    result.push_str(&content[kept_until..]);
    result
}

fn next_block<'a>(content: &'a str, from: usize, name: &str) -> Option<Block<'a>> {
    let mut quote = None;
    let mut escaped = false;
    for (name_start, c) in content[from..].char_indices() {
        let name_start = from + name_start;
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                quote = None;
            }
            continue;
        }
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
            continue;
        }
        if !content[name_start..].starts_with(name) {
            continue;
        }

        let name_end = name_start + name.len();
        let valid_start = content[..name_start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_identifier_char(c));
        let valid_end = content[name_end..]
            .chars()
            .next()
            .is_none_or(|c| !is_identifier_char(c));
        if !valid_start || !valid_end {
            continue;
        }

        let mut cursor = skip_whitespace(content, name_end);
        let mut argument = None;
        if content.as_bytes().get(cursor) == Some(&b'(') {
            let Some(close) = closing_delimiter(content, cursor) else {
                continue;
            };
            argument = Some(&content[cursor + 1..close]);
            cursor = skip_whitespace(content, close + 1);
        }
        if content.as_bytes().get(cursor) != Some(&b'{') {
            continue;
        }
        let close = closing_delimiter(content, cursor)?;
        return Some(Block {
            span: name_start..close + 1,
            argument,
            body: &content[cursor + 1..close],
        });
    }
    None
}

fn skip_whitespace(content: &str, from: usize) -> usize {
    let rest = &content[from..];
    from + rest.len() - rest.trim_start().len()
}

/// The index of the `)`, `]` or `}` that closes the bracket at `open`,
/// skipping brackets inside quoted text.
pub(crate) fn closing_delimiter(content: &str, open: usize) -> Option<usize> {
    let (opening, closing) = match content.as_bytes().get(open)? {
        b'(' => ('(', ')'),
        b'[' => ('[', ']'),
        b'{' => ('{', '}'),
        _ => return None,
    };
    let mut depth = 0_u32;
    let mut quote = None;
    let mut escaped = false;
    for (relative, c) in content[open..].char_indices() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                quote = None;
            }
            continue;
        }
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        } else if c == opening {
            depth += 1;
        } else if c == closing {
            depth -= 1;
            if depth == 0 {
                return Some(open + relative);
            }
        }
    }
    None
}

fn is_identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_boundaries_preserve_quoted_delimiters() {
        let statements: Vec<_> = split_statements(
            r#"dependencies { implementation "group:semi;brace{}:1"; runtimeOnly 'group:other:2' }"#,
        ).map(str::trim).filter(|part| !part.is_empty()).collect();
        assert_eq!(
            statements,
            vec![
                "dependencies",
                r#"implementation "group:semi;brace{}:1""#,
                "runtimeOnly 'group:other:2'"
            ]
        );
    }

    #[test]
    fn comments_preserve_markers_inside_escaped_strings() {
        assert_eq!(
            strip_comments("include 'a' // comment\ninclude \"https://repo/\\\"stable\""),
            "include 'a' \ninclude \"https://repo/\\\"stable\""
        );
        assert_eq!(
            strip_comments("include 'a' /* comment */ include 'b'"),
            "include 'a'  include 'b'"
        );
    }

    #[test]
    fn named_block_handles_nesting_strings_and_identifier_boundaries() {
        let source = r#"
            notplugins { ignored }
            val description = "plugins { alsoIgnored }"
            plugins {
                id("example.with.a.}")
                custom { nested() }
                `java-library`
            }
        "#;
        let block = find_named_block(source, "plugins").expect("plugins block");
        assert!(block.contains("example.with.a.}"));
        assert!(block.contains("custom { nested() }"));
        assert!(block.contains("`java-library`"));
        assert!(!block.contains("ignored"));
        assert!(!block.contains("alsoIgnored"));
    }

    #[test]
    fn blocks_with_an_argument_are_found_and_removed() {
        let source = r#"
            subprojects { dependencies { implementation 'a:b:1' } }
            project(':app') { dependencies { implementation 'c:d:1' } }
            dependencies { implementation "e:f:1" }
        "#;
        let projects: Vec<_> = find_blocks(source, "project").collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].argument, Some("':app'"));
        assert!(projects[0].body.contains("c:d:1"));

        let own = without_blocks(&without_blocks(source, "subprojects"), "project");
        assert!(!own.contains("a:b:1"));
        assert!(!own.contains("c:d:1"));
        assert!(own.contains("e:f:1"));
    }

    #[test]
    fn the_first_block_without_an_argument_is_the_named_block() {
        assert_eq!(
            find_named_block("dependencies(x) { a } dependencies { b }", "dependencies"),
            Some(" b ")
        );
    }
}
