// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Extract selectable call targets on a source line for DAP `stepInTargets`.

/// One method or constructor call found on a single source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedCallTarget {
    /// Display label shown to the user (e.g. `foo()`, `new Bar()`).
    pub label: String,
    /// JVM method name to match when stepping (`<init>` for constructors).
    pub method_name: String,
    pub is_constructor: bool,
    /// 1-based start column on the line.
    pub column: u64,
    /// 1-based end column on the line.
    pub end_column: u64,
}

const IGNORED_KEYWORDS: &[&str] = &[
    "if",
    "for",
    "while",
    "switch",
    "catch",
    "synchronized",
    "return",
    "throw",
    "assert",
    "when",
    "else",
    "try",
    "new",
    "super",
    "this",
    "typeof",
    "sizeof",
    "fun",
    "class",
    "interface",
    "enum",
    "record",
    "void",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "override",
];

/// Extract call targets (`foo(...)`, `obj.bar(...)`, `new Baz(...)`) from a
/// single Java/Kotlin source line in left-to-right source order.
pub(super) fn extract_call_targets(line: &str) -> Vec<ParsedCallTarget> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut prev_ident: Option<(usize, usize)> = None;
    let mut targets = Vec::new();

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        // Line comment: stop scanning.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            break;
        }
        // Block comment on same line.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if b == b'"' {
            in_string = true;
            prev_ident = None;
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_char = true;
            prev_ident = None;
            i += 1;
            continue;
        }

        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &line[start..i];

            // Skip optional whitespace and generic type args (`new ArrayList<>()`).
            let mut look = i;
            while look < len && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < len && bytes[look] == b'<' {
                let mut depth = 0i32;
                let mut scan = look;
                let mut closed = false;
                while scan < len {
                    match bytes[scan] {
                        b'<' => depth += 1,
                        b'>' => {
                            depth -= 1;
                            if depth == 0 {
                                scan += 1;
                                closed = true;
                                break;
                            }
                        }
                        b';' | b'{' | b'}' => break,
                        _ => {}
                    }
                    scan += 1;
                }
                if closed {
                    look = scan;
                    while look < len && bytes[look].is_ascii_whitespace() {
                        look += 1;
                    }
                }
            }

            if look < len && bytes[look] == b'(' {
                let preceded_by_new = prev_ident.is_some_and(|(ps, pe)| &line[ps..pe] == "new");
                if preceded_by_new {
                    let col = (start + 1) as u64;
                    let end_col = (i + 1) as u64;
                    targets.push(ParsedCallTarget {
                        label: format!("new {ident}()"),
                        method_name: "<init>".to_owned(),
                        is_constructor: true,
                        column: col,
                        end_column: end_col,
                    });
                } else if !IGNORED_KEYWORDS.contains(&ident) {
                    // Avoid mistaking method declarations (`int foo(int x) {`) for calls:
                    // if preceded directly by another identifier without `.` / `::` / `?.`
                    // (e.g. `int foo(` or `String bar(`), skip unless preceded by `return`/`throw`/`yield`/`await`.
                    let looks_like_decl = prev_ident.is_some_and(|(ps, pe)| {
                        let prev = &line[ps..pe];
                        let between = line[pe..start].trim();
                        between.is_empty()
                            && !matches!(prev, "return" | "throw" | "yield" | "case" | "else")
                    });
                    if !looks_like_decl {
                        let col = (start + 1) as u64;
                        let end_col = (i + 1) as u64;
                        targets.push(ParsedCallTarget {
                            label: format!("{ident}()"),
                            method_name: ident.to_owned(),
                            is_constructor: false,
                            column: col,
                            end_column: end_col,
                        });
                    }
                }
            }

            prev_ident = Some((start, i));
            continue;
        }

        if !b.is_ascii_whitespace() {
            // Keep `prev_ident` across `.` only if needed; resetting prevents `a.b()` from looking like `a b()`.
            prev_ident = None;
        }
        i += 1;
    }

    targets
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_chained_and_nested_calls() {
        let targets =
            extract_call_targets("int total = add(first(), second(x)) + helper.finish();");
        let names: Vec<&str> = targets.iter().map(|t| t.method_name.as_str()).collect();
        assert_eq!(names, vec!["add", "first", "second", "finish"]);
    }

    #[test]
    fn extracts_constructor_calls_and_ignores_strings_and_keywords() {
        let targets = extract_call_targets(
            "if (check(\"fake()\") && new ArrayList<String>().add(build())) { // comment()",
        );
        let labels: Vec<&str> = targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["check()", "new ArrayList()", "add()", "build()"]
        );
        assert!(targets[1].is_constructor);
        assert_eq!(targets[1].method_name, "<init>");
    }

    #[test]
    fn ignores_method_declarations() {
        let targets = extract_call_targets("public static int compute(int x) {");
        assert!(targets.is_empty());
    }
}
