// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! High-level formatting API

use crate::config::FormatConfig;
use crate::error::FormatError;
use crate::ir::DocumentBuilder;
use crate::printer::Printer;
use crate::visitors::{JavaFormatter, KotlinFormatter};
use hyperion_parser::syntax::SyntaxKind;
use hyperion_parser::{Lexer, Parser, SyntaxNode};
use rowan::TextRange;

/// A text edit representing a change to the source
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    /// Start offset in the original source (byte offset)
    pub start: usize,
    /// End offset in the original source (byte offset)
    pub end: usize,
    /// New text to replace the range
    pub new_text: String,
}

/// Format a complete Java source file
///
/// # Arguments
/// * `source` - The Java source code to format
/// * `config` - Formatting configuration
///
/// # Returns
/// The formatted source code, or an error if parsing fails
pub fn format_source(source: &str, config: &FormatConfig) -> Result<String, FormatError> {
    let root = parse_formatting_root(source)?;

    // Build the document IR from the syntax tree
    let mut builder = DocumentBuilder::new(config.clone());
    let formatter = JavaFormatter::new(&mut builder);
    formatter.format(&root);

    // Print the document IR to a string
    let printer = Printer::new(config.clone());
    let doc = builder.finish().with_word_separators();
    let output = printer.print(&doc);

    Ok(with_source_line_endings(source, &output))
}

/// Write `text`, which the formatter produced with `\n` line endings, with the line ending
/// the source uses: `\r\n` when most of its lines end that way. Text blocks keep the
/// source's own line endings in the formatted text, so they are normalised too: a file
/// must not end up with both.
fn with_source_line_endings(source: &str, text: &str) -> String {
    let unified = text.replace("\r\n", "\n");
    if line_ending(source) == "\r\n" {
        unified.replace('\n', "\r\n")
    } else {
        unified
    }
}

fn line_ending(source: &str) -> &'static str {
    let crlf = source.matches("\r\n").count();
    if crlf > source.matches('\n').count() - crlf {
        "\r\n"
    } else {
        "\n"
    }
}

fn base_indent(before: &str) -> &str {
    let line = before.rsplit('\n').next().unwrap_or_default();
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Format a range within the source
///
/// The range will be expanded to cover complete statements/declarations.
/// Only the expanded range is reformatted; the rest of the file is preserved.
///
/// # Arguments
/// * `source` - The Java source code
/// * `range` - The byte range to format
/// * `config` - Formatting configuration
///
/// # Returns
/// The formatted source code (complete file with range formatted), or an error
pub fn format_range(
    source: &str,
    range: std::ops::Range<usize>,
    config: &FormatConfig,
) -> Result<String, FormatError> {
    // Validate range
    if range.start > range.end
        || range.end > source.len()
        || !source.is_char_boundary(range.start)
        || !source.is_char_boundary(range.end)
    {
        return Err(FormatError::InvalidRange {
            start: range.start,
            end: range.end,
            source_len: source.len(),
        });
    }

    // Empty range or full file - just format everything
    if range.is_empty() || (range.start == 0 && range.end == source.len()) {
        return format_source(source, config);
    }

    // A selection often includes the whitespace around what the user meant: whole lines start
    // at column 0 and end after the line break. Only the code in it decides what to format.
    let selected = &source[range.clone()];
    let trimmed = selected.trim_start();
    let start = range.start + (selected.len() - trimmed.len());
    let end = start + trimmed.trim_end().len();
    if start >= end {
        return Ok(source.to_string());
    }

    let root = parse_formatting_root(source)?;

    // Convert byte offsets to TextRange
    let invalid_range = || FormatError::InvalidRange {
        start: range.start,
        end: range.end,
        source_len: source.len(),
    };
    let start = u32::try_from(start).map_err(|_| invalid_range())?;
    let end = u32::try_from(end).map_err(|_| invalid_range())?;
    let text_range = TextRange::new(start.into(), end.into());

    // Find the nodes to format: the members or statements the range touches
    let targets = find_formattable_nodes(&root, text_range);
    if targets.is_empty() {
        // No suitable node found, format the whole file
        return format_source(source, config);
    }

    // Splice from the back so that earlier offsets stay valid
    let mut result = source.to_string();
    for target_node in targets.iter().rev() {
        let node_range = target_node.text_range();
        let replacement = format_node_for_splicing(source, target_node, config);
        result.replace_range(
            usize::from(node_range.start())..usize::from(node_range.end()),
            &replacement,
        );
    }
    Ok(result)
}

/// Format one node as if it stood alone and indent the result to where it sits in `source`.
fn format_node_for_splicing(
    source: &str,
    target_node: &SyntaxNode,
    config: &FormatConfig,
) -> String {
    let node_range = target_node.text_range();

    // Format just this node
    let mut builder = DocumentBuilder::new(config.clone());
    let java_fmt = JavaFormatter::new(&mut builder);
    java_fmt.format(target_node);

    let printer = Printer::new(config.clone());
    let doc = builder.finish().with_word_separators();
    let before = &source[..usize::from(node_range.start())];
    let formatted = printer.print_at(&doc, base_indent(before), "\n");
    let replacement = if usize::from(node_range.end()) == source.len() {
        &formatted
    } else {
        formatted.trim_end_matches('\n')
    };
    with_source_line_endings(source, replacement)
}

/// Parse a source file only when it is safe to format.
///
/// The parser performs error recovery and can produce a tree for malformed
/// source. That tree is useful to editor features, but it is not safe input to
/// the formatter: visiting it can otherwise emit a partial or corrupted file.
fn parse_formatting_root(source: &str) -> Result<SyntaxNode, FormatError> {
    let tokens = Lexer::new(source).collect();
    let (green_node, errors) = Parser::parse(tokens);
    let root = SyntaxNode::new_root(green_node);

    if !errors.is_empty() {
        return Err(FormatError::ParseError(format!(
            "{} parser diagnostic(s); formatting skipped",
            errors.len()
        )));
    }

    if contains_error_nodes(&root) {
        return Err(FormatError::ParseError(
            "parse tree contains error nodes; formatting skipped".to_string(),
        ));
    }

    Ok(root)
}

fn contains_error_nodes(root: &SyntaxNode) -> bool {
    root.descendants_with_tokens()
        .any(|element| element.kind() == SyntaxKind::ERROR)
}

/// Find the nodes to format for a range: the members or statements it touches.
///
/// A range that spans several members (or starts in the blank space before one) is covered
/// by their parent, and formatting the parent would reformat everything in it. Those
/// members or statements are returned one by one instead.
fn find_formattable_nodes(root: &SyntaxNode, range: TextRange) -> Vec<SyntaxNode> {
    use rowan::SyntaxElement;

    let covering = match root.covering_element(range) {
        SyntaxElement::Node(n) => Some(n),
        SyntaxElement::Token(t) => t.parent(),
    };

    if let Some(container) = covering {
        let holds_members = matches!(
            container.kind(),
            SyntaxKind::SOURCE_FILE
                | SyntaxKind::CLASS_DECL
                | SyntaxKind::INTERFACE_DECL
                | SyntaxKind::ENUM_DECL
                | SyntaxKind::RECORD_DECL
                | SyntaxKind::ANNOTATION_DECL
                | SyntaxKind::BLOCK_STMT
        );
        if holds_members && container.text_range() != range {
            let touched: Vec<SyntaxNode> = container
                .children()
                .filter(|child| {
                    is_formattable_node(child)
                        && child
                            .text_range()
                            .intersect(range)
                            .is_some_and(|common| !common.is_empty())
                })
                .collect();
            if !touched.is_empty() {
                return touched;
            }
        }
    }

    find_formattable_node(root, range).into_iter().collect()
}

/// Find a formattable node that covers the given range
///
/// Walks up from the covering element to find a statement or declaration
/// that can be independently formatted.
fn find_formattable_node(root: &SyntaxNode, range: TextRange) -> Option<SyntaxNode> {
    use rowan::SyntaxElement;

    // Find the deepest element covering the range
    let covering = root.covering_element(range);

    // Get the node (if it's a token, get its parent)
    let mut node = match covering {
        SyntaxElement::Node(n) => n,
        SyntaxElement::Token(t) => t.parent()?,
    };

    // Walk up to find a formattable boundary
    loop {
        if is_formattable_node(&node) {
            return Some(node);
        }

        node = node.parent()?;

        // Don't go past the source file
        if node.kind() == SyntaxKind::SOURCE_FILE {
            return None;
        }
    }
}

/// Check if a node is suitable for independent formatting
fn is_formattable_node(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        // Declarations
        SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
            | SyntaxKind::ANNOTATION_DECL
            | SyntaxKind::METHOD_DECL
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::FIELD_DECL
            // Statements
            | SyntaxKind::LOCAL_VAR_DECL
            | SyntaxKind::BLOCK_STMT
            | SyntaxKind::IF_STMT
            | SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::FOREACH_STMT
            | SyntaxKind::TRY_STMT
            | SyntaxKind::SWITCH_STMT
            | SyntaxKind::RETURN_STMT
            | SyntaxKind::THROW_STMT
            | SyntaxKind::EXPR_STMT
    )
}

/// Compute text edits for formatting
///
/// This is useful for LSP integration where we need to return edits
/// rather than the complete formatted source.
///
/// # Arguments
/// * `source` - The Java source code to format
/// * `config` - Formatting configuration
///
/// # Returns
/// A list of text edits to apply, or an error
pub fn format_to_edits(source: &str, config: &FormatConfig) -> Result<Vec<TextEdit>, FormatError> {
    let formatted = format_source(source, config)?;

    if source == formatted {
        return Ok(vec![]);
    }

    Ok(compute_minimal_edits(source, &formatted))
}

/// Compute a compact text edit by trimming common line prefix/suffix.
///
/// This uses linear memory/time relative to line count and avoids quadratic
/// diff matrices on large files.
// `suspicious_operation_groupings` flags the suffix comparison
// `orig_lines[orig_suffix - 1] == fmt_lines[fmt_suffix - 1]` and suggests using
// `orig_suffix` on both sides. That "fix" is wrong: `orig_suffix` and `fmt_suffix`
// are independent cursors into two different arrays, so each side must use its own.
#[allow(clippy::suspicious_operation_groupings)]
fn compute_minimal_edits(original: &str, formatted: &str) -> Vec<TextEdit> {
    if original == formatted {
        return vec![];
    }

    let orig_lines: Vec<&str> = original.split_inclusive('\n').collect();
    let fmt_lines: Vec<&str> = formatted.split_inclusive('\n').collect();

    let mut prefix_lines = 0usize;
    while prefix_lines < orig_lines.len()
        && prefix_lines < fmt_lines.len()
        && orig_lines[prefix_lines] == fmt_lines[prefix_lines]
    {
        prefix_lines += 1;
    }

    let mut orig_suffix = orig_lines.len();
    let mut fmt_suffix = fmt_lines.len();
    while orig_suffix > prefix_lines
        && fmt_suffix > prefix_lines
        && orig_lines[orig_suffix - 1] == fmt_lines[fmt_suffix - 1]
    {
        orig_suffix -= 1;
        fmt_suffix -= 1;
    }

    let start: usize = orig_lines
        .iter()
        .take(prefix_lines)
        .map(|line| line.len())
        .sum();
    let end = start
        + orig_lines[prefix_lines..orig_suffix]
            .iter()
            .map(|line| line.len())
            .sum::<usize>();
    let new_text = fmt_lines[prefix_lines..fmt_suffix].concat();

    vec![TextEdit {
        start,
        end,
        new_text,
    }]
}

// A raw string can contain more newlines than the surrounding code. Only
// whitespace tokens describe the file's layout.
fn kotlin_line_ending(root: &hyperion_kotlin::SyntaxNode) -> &'static str {
    root.descendants_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|token| {
            token.kind() == hyperion_kotlin::SyntaxKind::WHITESPACE && token.text().contains('\n')
        })
        .map_or("\n", |token| line_ending(token.text()))
}

/// Format a complete Kotlin source file.
///
/// Parses the file with `hyperion-kotlin` and refuses to format when the tree
/// has parse errors or `ERROR` nodes so malformed input is never corrupted.
pub fn format_kotlin_source(source: &str, config: &FormatConfig) -> Result<String, FormatError> {
    let root = parse_kotlin_formatting_root(source)?;

    let mut builder = DocumentBuilder::new(config.clone());
    let formatter = KotlinFormatter::new(&mut builder);
    formatter.format(&root);

    let printer = Printer::new(config.clone());
    let doc = builder.finish();
    Ok(printer.print_at(&doc, "", kotlin_line_ending(&root)))
}

/// Format a byte range within a Kotlin source file.
///
/// Expands the range to the nearest formattable Kotlin declaration or statement
/// node and splices the formatted subtree back while preserving surrounding
/// lines and base indentation.
pub fn format_kotlin_range(
    source: &str,
    range: std::ops::Range<usize>,
    config: &FormatConfig,
) -> Result<String, FormatError> {
    if range.start > range.end
        || range.end > source.len()
        || !source.is_char_boundary(range.start)
        || !source.is_char_boundary(range.end)
    {
        return Err(FormatError::InvalidRange {
            start: range.start,
            end: range.end,
            source_len: source.len(),
        });
    }

    if range.is_empty() || (range.start == 0 && range.end == source.len()) {
        return format_kotlin_source(source, config);
    }

    let root = parse_kotlin_formatting_root(source)?;

    let start = u32::try_from(range.start).map_err(|_| FormatError::InvalidRange {
        start: range.start,
        end: range.end,
        source_len: source.len(),
    })?;
    let end = u32::try_from(range.end).map_err(|_| FormatError::InvalidRange {
        start: range.start,
        end: range.end,
        source_len: source.len(),
    })?;
    let text_range = TextRange::new(start.into(), end.into());

    let Some(target_node) = find_formattable_kotlin_node(&root, text_range) else {
        return format_kotlin_source(source, config);
    };

    let node_range = target_node.text_range();

    let mut builder = DocumentBuilder::new(config.clone());
    let kotlin_fmt = KotlinFormatter::new(&mut builder);
    kotlin_fmt.format(&target_node);

    let printer = Printer::new(config.clone());
    let doc = builder.finish();
    let before = &source[..usize::from(node_range.start())];
    let after = &source[usize::from(node_range.end())..];
    let newline = kotlin_line_ending(&root);
    let formatted = printer.print_at(&doc, base_indent(before), newline);
    let replacement = if after.is_empty() {
        &formatted
    } else {
        formatted.trim_end_matches(newline)
    };
    Ok(format!("{before}{replacement}{after}"))
}

/// Compute minimal text edits to format a Kotlin source file.
pub fn format_kotlin_to_edits(
    source: &str,
    config: &FormatConfig,
) -> Result<Vec<TextEdit>, FormatError> {
    let formatted = format_kotlin_source(source, config)?;

    if source == formatted {
        return Ok(vec![]);
    }

    Ok(compute_minimal_edits(source, &formatted))
}

fn parse_kotlin_formatting_root(source: &str) -> Result<hyperion_kotlin::SyntaxNode, FormatError> {
    let parsed = hyperion_kotlin::parse(source);
    let root = hyperion_kotlin::SyntaxNode::new_root(parsed.green_node);

    if !parsed.errors.is_empty() {
        return Err(FormatError::ParseError(format!(
            "{} Kotlin parser diagnostic(s); formatting skipped",
            parsed.errors.len()
        )));
    }

    if root
        .descendants_with_tokens()
        .any(|el| el.kind() == hyperion_kotlin::SyntaxKind::ERROR)
    {
        return Err(FormatError::ParseError(
            "Kotlin parse tree contains error nodes; formatting skipped".to_string(),
        ));
    }

    Ok(root)
}

fn find_formattable_kotlin_node(
    root: &hyperion_kotlin::SyntaxNode,
    range: TextRange,
) -> Option<hyperion_kotlin::SyntaxNode> {
    use hyperion_kotlin::SyntaxKind as K;
    use rowan::SyntaxElement;

    let covering = root.covering_element(range);
    let mut node = match covering {
        SyntaxElement::Node(n) => n,
        SyntaxElement::Token(t) => t.parent()?,
    };

    loop {
        if matches!(
            node.kind(),
            K::CLASS_DECL
                | K::INTERFACE_DECL
                | K::OBJECT_DECL
                | K::COMPANION_OBJECT
                | K::FUNCTION_DECL
                | K::CONSTRUCTOR_DECL
                | K::PROPERTY_DECL
                | K::INIT_BLOCK
                | K::TYPEALIAS_DECL
                | K::BLOCK
                | K::IF_EXPR
                | K::WHEN_EXPR
                | K::FOR_EXPR
                | K::WHILE_EXPR
                | K::DO_WHILE_EXPR
                | K::TRY_EXPR
                | K::RETURN_EXPR
                | K::THROW_EXPR
                | K::EXPR_STMT
        ) {
            return Some(node);
        }

        node = node.parent()?;
        if node.kind() == K::SOURCE_FILE {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn non_whitespace_kotlin_tokens(source: &str) -> Vec<(hyperion_kotlin::SyntaxKind, String)> {
        let parsed = hyperion_kotlin::parse(source);
        let root = hyperion_kotlin::SyntaxNode::new_root(parsed.green_node);
        root.descendants_with_tokens()
            .filter_map(|el| match el {
                rowan::SyntaxElement::Token(t)
                    if !matches!(
                        t.kind(),
                        hyperion_kotlin::SyntaxKind::WHITESPACE
                            | hyperion_kotlin::SyntaxKind::EOF
                            | hyperion_kotlin::SyntaxKind::BLOCK_COMMENT
                    ) =>
                {
                    Some((t.kind(), t.text().trim_end().to_string()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_format_empty_source() {
        let result = format_source("", &FormatConfig::default());
        assert!(result.is_ok());
    }

    #[test]
    fn test_format_simple_class() {
        let source = "class Foo {}";
        let result = format_source(source, &FormatConfig::default());
        assert!(result.is_ok());
    }

    #[test]
    fn formatting_bails_when_parse_tree_contains_error_nodes() {
        let source = "class Foo { @@@ }";
        let tokens = Lexer::new(source).collect();
        let (green_node, _errors) = Parser::parse(tokens);
        let root = SyntaxNode::new_root(green_node);

        assert!(
            contains_error_nodes(&root),
            "fixture must produce an error node in the parse tree"
        );
        assert!(matches!(
            format_source(source, &FormatConfig::default()),
            Err(FormatError::ParseError(_))
        ));
    }

    #[test]
    fn test_invalid_range() {
        let source = "class Foo {}";
        let result = format_range(source, 100..200, &FormatConfig::default());
        assert!(matches!(result, Err(FormatError::InvalidRange { .. })));
    }

    #[test]
    fn a_range_that_splits_a_character_is_invalid() {
        let source = "class Foo { String s = \"é\"; }";
        let inside = source.find('é').expect("fixture") + 1;
        let result = format_range(source, 0..inside, &FormatConfig::default());
        assert!(matches!(result, Err(FormatError::InvalidRange { .. })));
    }

    #[test]
    fn test_range_format_method() {
        let source = r"class Foo {
    void bar() {return;}
    void baz() { return; }
}";
        // Format just inside the bar method body (cursor on "return")
        let return_pos = source.find("return;").unwrap();

        let result = format_range(source, return_pos..return_pos + 7, &FormatConfig::default());
        assert!(result.is_ok());

        let formatted = result.unwrap();
        // The baz method should be unchanged (preserved from original)
        assert!(
            formatted.contains("void baz() { return; }"),
            "baz should be unchanged: {formatted}"
        );
    }

    #[test]
    fn test_range_format_empty_range_formats_all() {
        let source = "class Foo {}";
        let result = format_range(source, 0..0, &FormatConfig::default());
        assert!(result.is_ok());
    }

    #[test]
    fn test_range_format_full_file() {
        let source = "class Foo {}";
        let result = format_range(source, 0..source.len(), &FormatConfig::default());
        assert!(result.is_ok());
    }

    #[test]
    fn kotlin_formats_class_functions_control_flow_and_is_idempotent() {
        let source = r#"package demo
import java.util.UUID
import kotlin.math.max
/**
* Greeter service.
*/
@Suppress("UNUSED")
class Greeter(val prefix:String):Runnable{
override fun run(){
val x=max(1,2)+3
if(x>0){println("$prefix:$x")}else{println("zero")}
val label=when(x){
1->"one"
else->"many"
}
println(label)
}
fun helper(items:List<String?>):List<String>{
return items.filterNotNull().map{it.trim()}
}
}
"#;
        let config = FormatConfig::default();
        let formatted = format_kotlin_source(source, &config).expect("kotlin format succeeds");

        assert!(
            formatted
                .starts_with("package demo\n\nimport java.util.UUID\nimport kotlin.math.max\n\n"),
            "expected package/import blank lines:\n{formatted}"
        );
        assert!(
            formatted.contains("class Greeter(val prefix: String) : Runnable {"),
            "expected clean class header:\n{formatted}"
        );
        assert!(
            formatted.contains("    override fun run() {"),
            "expected 4-space indented method:\n{formatted}"
        );
        assert!(
            formatted.contains("        val x = max(1, 2) + 3"),
            "expected spaced operators:\n{formatted}"
        );
        assert!(
            formatted.contains("        if (x > 0) {"),
            "expected control-flow spacing:\n{formatted}"
        );
        assert!(
            formatted.contains("            1 -> \"one\""),
            "expected indented when branches:\n{formatted}"
        );
        assert!(
            formatted.contains("    fun helper(items: List<String?>): List<String> {"),
            "expected nullable generic signature:\n{formatted}"
        );

        // Lossless token preservation & strict idempotency.
        assert_eq!(
            non_whitespace_kotlin_tokens(source),
            non_whitespace_kotlin_tokens(&formatted),
            "formatting must never drop or alter Kotlin tokens"
        );
        let second_pass =
            format_kotlin_source(&formatted, &config).expect("second pass must succeed");
        assert_eq!(
            formatted, second_pass,
            "Kotlin formatting must be idempotent"
        );
    }

    #[test]
    fn kotlin_preserves_raw_strings_comments_and_wraps_long_params() {
        let source = r#"package demo

fun buildMessage(firstName:String,lastName:String,emailAddress:String,organizationName:String,departmentTitle:String):String{
// keep inline comment
val template="""
    Hello, $firstName
      raw indentation preserved
""".trimIndent()
return template // trailing comment
}
"#;
        let config = FormatConfig::default();
        let formatted = format_kotlin_source(source, &config).expect("kotlin format succeeds");

        assert!(
            formatted.contains("    Hello, $firstName\n      raw indentation preserved\n"),
            "raw string contents must remain verbatim:\n{formatted}"
        );
        assert!(
            formatted.contains("    // keep inline comment\n"),
            "standalone comment must be preserved:\n{formatted}"
        );
        assert!(
            formatted.contains("return template // trailing comment\n"),
            "trailing comment must stay on same line:\n{formatted}"
        );
        assert!(
            formatted.contains("fun buildMessage(\n    firstName: String,"),
            "long parameter list must wrap cleanly:\n{formatted}"
        );

        assert_eq!(
            non_whitespace_kotlin_tokens(source),
            non_whitespace_kotlin_tokens(&formatted)
        );
        assert_eq!(
            formatted,
            format_kotlin_source(&formatted, &config).expect("idempotent")
        );
    }

    #[test]
    fn kotlin_range_keeps_raw_string_bytes_and_surrounding_indent() {
        let literal = "\"\"\"é\n  keep  \n\tthis\n\"\"\"";
        let source =
            format!("class C {{\r\n\tfun f(){{return {literal}}}\r\n\tfun g(){{}}\r\n}}\r\n");
        let start = source.find("fun f").unwrap();
        let config = FormatConfig::default();
        let formatted = format_kotlin_range(&source, start..start + 5, &config).unwrap();
        assert!(
            formatted.contains(&format!(
                "\r\n\t    return {literal}\r\n\t}}\r\n\tfun g(){{}}"
            )),
            "{formatted:?}"
        );
        let whole = format_kotlin_source(&source, &config).unwrap();
        assert!(whole.contains(literal));
        assert!(!whole
            .replace(literal, "")
            .replace("\r\n", "")
            .contains('\n'));
        let split = source.find('é').unwrap() + 1;
        assert!(matches!(
            format_kotlin_range(&source, start..split, &config),
            Err(FormatError::InvalidRange { .. })
        ));
    }

    #[test]
    fn kotlin_range_formatting_preserves_other_members() {
        let source = "class Foo {\n    fun a(){val x=1+2}\n    fun b(){val y=3+4}\n}\n";
        let target = source.find("val x=1+2").expect("target stmt");
        let formatted = format_kotlin_range(source, target..target + 9, &FormatConfig::default())
            .expect("range format succeeds");

        assert!(
            formatted.contains("val x = 1 + 2"),
            "selected statement must be formatted:\n{formatted}"
        );
        assert!(
            formatted.contains("fun b(){val y=3+4}"),
            "unselected sibling must remain untouched:\n{formatted}"
        );
    }

    #[test]
    fn kotlin_formatting_skips_parse_errors() {
        let source = "class Broken { fun ( }";
        assert!(matches!(
            format_kotlin_source(source, &FormatConfig::default()),
            Err(FormatError::ParseError(_))
        ));
    }
}
