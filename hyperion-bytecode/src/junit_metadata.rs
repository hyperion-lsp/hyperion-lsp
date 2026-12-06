// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Bytecode-level JUnit 5, JUnit 4, and `kotlin.test` annotation metadata parser.
//!
//! Reads `RuntimeVisibleAnnotations`, `InnerClasses`, and enum constant fields
//! directly from compiled `.class` bytes so Hyperion's in-process test runner
//! can execute `@ParameterizedTest` (`@ValueSource`, `@CsvSource`, `@EnumSource`,
//! `@NullSource`, `@EmptySource`, `@NullAndEmptySource`), `@Nested`,
//! `@DisplayName`, and `@Disabled`/`@Ignore` without reflection or a JVM.

use cafebabe::attributes::{
    Annotation, AnnotationElementValue, AttributeData, InnerClassAccessFlags,
};
use cafebabe::{FieldAccessFlags, MethodAccessFlags};

/// Mode of `@EnumSource(mode = ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnumSourceMode {
    #[default]
    Include,
    Exclude,
    MatchAll,
    MatchAny,
}

/// One typed literal extracted from `@ValueSource`.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamLiteral {
    String(String),
    Int(i32),
    Long(i64),
    Double(f64),
    Float(f32),
    Boolean(bool),
    Char(u16),
    Short(i16),
    Byte(i8),
    Class(String),
}

/// One argument source attached to a `@ParameterizedTest` method.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamArgSource {
    Null,
    Empty,
    NullAndEmpty,
    Values(Vec<ParamLiteral>),
    Csv {
        lines: Vec<String>,
        delimiter: char,
        null_values: Vec<String>,
    },
    Enum {
        enum_class: Option<String>,
        names: Vec<String>,
        mode: EnumSourceMode,
    },
}

/// JUnit / `kotlin.test` metadata for one method in a `.class` file.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodJUnitMetadata {
    pub name: String,
    pub descriptor: String,
    pub is_static: bool,
    pub is_test: bool,
    pub is_parameterized: bool,
    pub parameterized_name_pattern: Option<String>,
    pub display_name: Option<String>,
    pub disabled: Option<String>,
    pub is_before_all: bool,
    pub is_before_each: bool,
    pub is_after_each: bool,
    pub is_after_all: bool,
    pub arg_sources: Vec<ParamArgSource>,
}

/// JUnit / `kotlin.test` metadata for one `.class` file.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassJUnitMetadata {
    pub internal_name: String,
    pub display_name: Option<String>,
    pub disabled: Option<String>,
    pub is_nested: bool,
    pub is_static_inner: bool,
    pub outer_class: Option<String>,
    pub enum_constants: Vec<String>,
    pub methods: Vec<MethodJUnitMetadata>,
}

/// Parse JUnit / `kotlin.test` metadata from compiled `.class` bytes.
pub fn parse_class_junit_metadata(bytes: &[u8]) -> Option<ClassJUnitMetadata> {
    let cf = cafebabe::parse_class(bytes).ok()?;
    let internal_name = cf.this_class.to_string();

    let mut display_name = None;
    let mut disabled = None;
    let mut is_nested = false;
    let mut is_static_inner = false;
    let mut outer_class = None;

    for attr in &cf.attributes {
        match &attr.data {
            AttributeData::RuntimeVisibleAnnotations(anns)
            | AttributeData::RuntimeInvisibleAnnotations(anns) => {
                for ann in anns {
                    let desc = ann.type_descriptor.to_string();
                    let simple = descriptor_simple_name(&desc);
                    match simple {
                        "DisplayName" => {
                            if let Some(val) = first_string_element(ann, "value") {
                                display_name = Some(val);
                            }
                        }
                        "Disabled" | "Ignore" => {
                            let reason = first_string_element(ann, "value").unwrap_or_default();
                            disabled = Some(reason);
                        }
                        "Nested" => is_nested = true,
                        _ => {}
                    }
                }
            }
            AttributeData::InnerClasses(entries) => {
                for entry in entries {
                    if entry.inner_class_info.as_ref() == internal_name.as_str() {
                        is_static_inner = entry
                            .access_flags
                            .contains(InnerClassAccessFlags::STATIC);
                        outer_class = entry
                            .outer_class_info
                            .as_ref()
                            .map(std::string::ToString::to_string);
                    }
                }
            }
            _ => {}
        }
    }

    let self_descriptor = format!("L{internal_name};");
    let enum_constants: Vec<String> = cf
        .fields
        .iter()
        .filter(|f| {
            f.access_flags.contains(FieldAccessFlags::ENUM)
                || (f.access_flags.contains(FieldAccessFlags::STATIC)
                    && f.access_flags.contains(FieldAccessFlags::FINAL)
                    && f.descriptor.to_string() == self_descriptor)
        })
        .map(|f| f.name.to_string())
        .collect();

    let mut methods = Vec::with_capacity(cf.methods.len());
    for method in &cf.methods {
        let mut meta = MethodJUnitMetadata {
            name: method.name.to_string(),
            descriptor: method.descriptor.to_string(),
            is_static: method.access_flags.contains(MethodAccessFlags::STATIC),
            is_test: false,
            is_parameterized: false,
            parameterized_name_pattern: None,
            display_name: None,
            disabled: None,
            is_before_all: false,
            is_before_each: false,
            is_after_each: false,
            is_after_all: false,
            arg_sources: Vec::new(),
        };

        for attr in &method.attributes {
            let (AttributeData::RuntimeVisibleAnnotations(anns)
            | AttributeData::RuntimeInvisibleAnnotations(anns)) = &attr.data
            else {
                continue;
            };
            for ann in anns {
                let desc = ann.type_descriptor.to_string();
                let simple = descriptor_simple_name(&desc);
                match simple {
                    "Test" => meta.is_test = true,
                    "ParameterizedTest" => {
                        meta.is_parameterized = true;
                        meta.parameterized_name_pattern = first_string_element(ann, "name");
                    }
                    "DisplayName" => {
                        meta.display_name = first_string_element(ann, "value");
                    }
                    "Disabled" | "Ignore" => {
                        let reason = first_string_element(ann, "value").unwrap_or_default();
                        meta.disabled = Some(reason);
                    }
                    "BeforeAll" | "BeforeClass" => meta.is_before_all = true,
                    "BeforeEach" | "Before" | "BeforeTest" => meta.is_before_each = true,
                    "AfterEach" | "After" | "AfterTest" => meta.is_after_each = true,
                    "AfterAll" | "AfterClass" => meta.is_after_all = true,
                    "NullSource" => meta.arg_sources.push(ParamArgSource::Null),
                    "EmptySource" => meta.arg_sources.push(ParamArgSource::Empty),
                    "NullAndEmptySource" => meta.arg_sources.push(ParamArgSource::NullAndEmpty),
                    "ValueSource" => {
                        if let Some(src) = parse_value_source(ann) {
                            meta.arg_sources.push(src);
                        }
                    }
                    "CsvSource" => {
                        if let Some(src) = parse_csv_source(ann) {
                            meta.arg_sources.push(src);
                        }
                    }
                    "EnumSource" => {
                        meta.arg_sources.push(parse_enum_source(ann));
                    }
                    _ => {}
                }
            }
        }

        methods.push(meta);
    }

    Some(ClassJUnitMetadata {
        internal_name,
        display_name,
        disabled,
        is_nested,
        is_static_inner,
        outer_class,
        enum_constants,
        methods,
    })
}

fn descriptor_simple_name(desc: &str) -> &str {
    let trimmed = desc
        .strip_prefix('L')
        .unwrap_or(desc)
        .strip_suffix(';')
        .unwrap_or(desc);
    let after_slash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    after_slash.rsplit('$').next().unwrap_or(after_slash)
}

fn first_string_element(ann: &Annotation<'_>, name: &str) -> Option<String> {
    ann.elements.iter().find_map(|el| {
        if el.name.as_ref() != name {
            return None;
        }
        match &el.value {
            AnnotationElementValue::StringConstant(s) => Some(s.to_string()),
            _ => None,
        }
    })
}

fn extract_string_array(value: &AnnotationElementValue<'_>) -> Vec<String> {
    match value {
        AnnotationElementValue::ArrayValue(items) => items
            .iter()
            .filter_map(|item| match item {
                AnnotationElementValue::StringConstant(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        AnnotationElementValue::StringConstant(s) => vec![s.to_string()],
        _ => Vec::new(),
    }
}

fn parse_value_source(ann: &Annotation<'_>) -> Option<ParamArgSource> {
    let mut values = Vec::new();
    for el in &ann.elements {
        let AnnotationElementValue::ArrayValue(items) = &el.value else {
            continue;
        };
        for item in items {
            match item {
                AnnotationElementValue::StringConstant(s) => {
                    values.push(ParamLiteral::String(s.to_string()));
                }
                AnnotationElementValue::IntConstant(v) => values.push(ParamLiteral::Int(*v)),
                AnnotationElementValue::LongConstant(v) => values.push(ParamLiteral::Long(*v)),
                AnnotationElementValue::DoubleConstant(v) => values.push(ParamLiteral::Double(*v)),
                AnnotationElementValue::FloatConstant(v) => values.push(ParamLiteral::Float(*v)),
                AnnotationElementValue::BooleanConstant(v) => {
                    values.push(ParamLiteral::Boolean(*v != 0));
                }
                AnnotationElementValue::CharConstant(v) => {
                    values.push(ParamLiteral::Char(u16::try_from(*v).unwrap_or_default()));
                }
                AnnotationElementValue::ShortConstant(v) => {
                    values.push(ParamLiteral::Short(i16::try_from(*v).unwrap_or_default()));
                }
                AnnotationElementValue::ByteConstant(v) => {
                    values.push(ParamLiteral::Byte(i8::try_from(*v).unwrap_or_default()));
                }
                AnnotationElementValue::ClassLiteral { class_name } => {
                    let s = class_name.to_string();
                    let internal = s
                        .strip_prefix('L')
                        .and_then(|r| r.strip_suffix(';'))
                        .unwrap_or(&s)
                        .to_owned();
                    values.push(ParamLiteral::Class(internal));
                }
                _ => {}
            }
        }
    }
    (!values.is_empty()).then_some(ParamArgSource::Values(values))
}

fn parse_csv_source(ann: &Annotation<'_>) -> Option<ParamArgSource> {
    let mut lines = Vec::new();
    let mut delimiter = ',';
    let mut null_values = Vec::new();

    for el in &ann.elements {
        match el.name.as_ref() {
            "value" => lines.extend(extract_string_array(&el.value)),
            "textBlock" => {
                if let AnnotationElementValue::StringConstant(block) = &el.value {
                    for line in block.lines() {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            lines.push(trimmed.to_owned());
                        }
                    }
                }
            }
            "delimiter" => {
                if let AnnotationElementValue::CharConstant(c) = &el.value {
                    if let Some(ch) = u32::try_from(*c).ok().and_then(char::from_u32) {
                        delimiter = ch;
                    }
                }
            }
            "delimiterString" => {
                if let AnnotationElementValue::StringConstant(s) = &el.value {
                    if let Some(ch) = s.chars().next() {
                        delimiter = ch;
                    }
                }
            }
            "nullValues" => null_values.extend(extract_string_array(&el.value)),
            _ => {}
        }
    }

    (!lines.is_empty()).then_some(ParamArgSource::Csv {
        lines,
        delimiter,
        null_values,
    })
}

fn parse_enum_source(ann: &Annotation<'_>) -> ParamArgSource {
    let mut enum_class = None;
    let mut names = Vec::new();
    let mut mode = EnumSourceMode::Include;

    for el in &ann.elements {
        match el.name.as_ref() {
            "value" => {
                if let AnnotationElementValue::ClassLiteral { class_name } = &el.value {
                    let s = class_name.to_string();
                    let internal = s
                        .strip_prefix('L')
                        .and_then(|r| r.strip_suffix(';'))
                        .unwrap_or(&s)
                        .to_owned();
                    enum_class = Some(internal);
                }
            }
            "names" => names.extend(extract_string_array(&el.value)),
            "mode" => {
                if let AnnotationElementValue::EnumConstant { const_name, .. } = &el.value {
                    mode = match const_name.as_ref() {
                        "EXCLUDE" => EnumSourceMode::Exclude,
                        "MATCH_ALL" => EnumSourceMode::MatchAll,
                        "MATCH_ANY" => EnumSourceMode::MatchAny,
                        _ => EnumSourceMode::Include,
                    };
                }
            }
            _ => {}
        }
    }

    ParamArgSource::Enum {
        enum_class,
        names,
        mode,
    }
}

/// Split one `@CsvSource` row respecting single-quoted values (`'a, b'`) and
/// escaped quotes (`''`).
pub fn split_csv_row(row: &str, delimiter: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut was_quoted = false;
    let mut chars = row.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    current.push('\'');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '\'' && current.trim().is_empty() {
            current.clear();
            in_quotes = true;
            was_quoted = true;
        } else if ch == delimiter {
            out.push(if was_quoted {
                current.clone()
            } else {
                current.trim().to_owned()
            });
            current.clear();
            was_quoted = false;
        } else if was_quoted && ch.is_whitespace() {
            // Ignore unquoted padding between a closing quote and the delimiter.
        } else {
            current.push(ch);
        }
    }

    out.push(if was_quoted {
        current
    } else {
        current.trim().to_owned()
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_csv_rows_with_quotes_and_custom_delimiters() {
        assert_eq!(split_csv_row("1, 2, 3", ','), vec!["1", "2", "3"]);
        assert_eq!(
            split_csv_row("'hello, world', 42, ''", ','),
            vec!["hello, world", "42", ""]
        );
        assert_eq!(
            split_csv_row("'it''s ok' | true", '|'),
            vec!["it's ok", "true"]
        );
    }

    #[test]
    fn extracts_simple_annotation_names_from_descriptors() {
        assert_eq!(
            descriptor_simple_name("Lorg/junit/jupiter/params/ParameterizedTest;"),
            "ParameterizedTest"
        );
        assert_eq!(
            descriptor_simple_name("Lorg/junit/jupiter/api/DisplayName;"),
            "DisplayName"
        );
    }
}
