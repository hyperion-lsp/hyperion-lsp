// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Native Kotlin syntax tree visitor for formatting.
//!
//! Traverses the lossless Kotlin CST from `hyperion-kotlin` and builds a
//! [`DocumentBuilder`] IR following official Kotlin / `ktfmt --kotlinlang-style`
//! conventions (4-space indentation, clean import/declaration spacing,
//! KDoc/comment preservation, raw-string preservation, and width-aware wrapping
//! of long parameter and argument lists).
//!
//! Every non-whitespace token and comment in the CST is visited in exact source
//! order so formatting is guaranteed lossless.

use hyperion_kotlin::syntax::SyntaxElement;
use hyperion_kotlin::{SyntaxKind as K, SyntaxNode, SyntaxToken};

use crate::ir::DocumentBuilder;

/// Kotlin formatter that visits `hyperion-kotlin` syntax nodes and emits
/// Oppen-style document IR.
pub struct KotlinFormatter<'a> {
    builder: &'a mut DocumentBuilder,
    /// Last emitted non-whitespace, non-comment token kind on the current line.
    /// `None` when at the start of a fresh line (or beginning of output).
    last_token: Option<LastToken>,
    /// Whether any content has been emitted yet in the current formatting run.
    emitted_any: bool,
    /// Tracks whether the most recent output ended with a hardline/blank line.
    at_line_start: bool,
    /// True while the last thing emitted is a comment on its own line(s). The
    /// declaration or statement after it owns that comment, so no blank line is
    /// added between them. The CST often keeps such a comment inside the
    /// previous declaration, where the container loops cannot see it.
    after_standalone_comment: bool,
    /// True while the last thing emitted is a `//` comment, which has already
    /// ended its line.
    after_line_comment: bool,
}

#[derive(Debug, Clone, Copy)]
struct LastToken {
    kind: K,
    parent_kind: K,
    /// True when the token was a closing `)` of a control-flow header (`if`/`when`/`for`/`while`/`catch`).
    is_control_rparen: bool,
    /// True when the token was a prefix unary operator (`-`, `+`, `!`, `*` spread).
    is_unary_prefix: bool,
    /// True when the token was the `@` of a label definition (`outer@ for ...`).
    is_label_at: bool,
}

impl<'a> KotlinFormatter<'a> {
    /// Creates a new Kotlin formatter backed by `builder`.
    pub const fn new(builder: &'a mut DocumentBuilder) -> Self {
        Self {
            builder,
            last_token: None,
            emitted_any: false,
            at_line_start: true,
            after_standalone_comment: false,
            after_line_comment: false,
        }
    }

    /// Formats a Kotlin syntax node (typically `SOURCE_FILE`, or any standalone
    /// declaration/statement for range formatting).
    pub fn format(mut self, root: &SyntaxNode) {
        self.visit_node(root);
    }

    /// Pushes one indentation level onto the DocumentBuilder group stack.
    fn push_indent(&mut self) {
        let indent = i32::try_from(self.builder.config().indent_size).unwrap_or(4);
        self.builder.begin_consistent(indent);
    }

    /// Pops one indentation level from the DocumentBuilder group stack.
    fn pop_indent(&mut self) {
        self.builder.end();
    }

    /// Ends the indented body of a block and moves to the line of its closing
    /// brace, which sits at the outer indentation. A `//` comment that ended
    /// the body has already broken the line at the inner indentation, so that
    /// break is taken back first.
    fn close_indented_block(&mut self) {
        if self.after_line_comment && self.builder.retract_line_comment_break() {
            self.at_line_start = false;
            self.after_line_comment = false;
        }
        self.pop_indent();
        if !self.at_line_start {
            self.hardline();
        }
    }

    /// Emits a forced line break and resets line-local spacing state.
    fn hardline(&mut self) {
        self.builder.hardline();
        self.last_token = None;
        self.at_line_start = true;
        self.after_line_comment = false;
    }

    /// Emits a blank line (one empty line between two content lines) and
    /// schedules the current indentation for the following line.
    fn blank_line(&mut self) {
        if self.after_line_comment {
            // The comment ended its line; one more line break leaves the blank line.
            self.builder.blank_line_after_line_comment();
        } else {
            if !self.at_line_start {
                self.builder.hardline();
            }
            self.builder.hardline();
        }
        self.last_token = None;
        self.at_line_start = true;
        self.after_line_comment = false;
    }

    /// Emits a breakable space (` ` when flat, newline + indent when broken).
    fn breakable_space(&mut self) {
        self.builder.space();
    }

    /// Returns the token that precedes `token` in the source. Unlike
    /// `SyntaxToken::prev_token` this looks through the empty `MODIFIERS`
    /// nodes the parser puts in front of declarations, which stop that search
    /// and hid every blank line and newline in front of a declaration.
    fn prev_token_of(token: &SyntaxToken) -> Option<SyntaxToken> {
        let start = token.text_range().start();
        if start == 0.into() {
            return None;
        }
        let root = token.parent_ancestors().last()?;
        match root.token_at_offset(start) {
            rowan::TokenAtOffset::Between(left, _) => Some(left),
            _ => None,
        }
    }

    /// Returns whether the original source had at least one blank line (`>= 2`
    /// newlines) in the whitespace immediately preceding `element`.
    fn source_blank_line_before(element: &SyntaxElement) -> bool {
        let first_tok = match element {
            SyntaxElement::Node(n) => n.first_token(),
            SyntaxElement::Token(t) => Some(t.clone()),
        };
        let Some(first) = first_tok else {
            return false;
        };
        let mut newlines = 0usize;
        let mut cur = Self::prev_token_of(&first);
        while let Some(tok) = cur {
            if tok.kind() != K::WHITESPACE {
                break;
            }
            newlines += tok.text().chars().filter(|&c| c == '\n').count();
            cur = Self::prev_token_of(&tok);
        }
        newlines >= 2
    }

    /// Returns whether the original source had any newline in the whitespace
    /// immediately preceding `token`.
    fn source_newline_before_token(token: &SyntaxToken) -> bool {
        let mut cur = Self::prev_token_of(token);
        while let Some(tok) = cur {
            if tok.kind() != K::WHITESPACE {
                break;
            }
            if tok.text().contains('\n') {
                return true;
            }
            cur = Self::prev_token_of(&tok);
        }
        false
    }

    /// Returns whether a node's source text spans multiple lines.
    fn node_is_multiline(node: &SyntaxNode) -> bool {
        node.descendants_with_tokens().any(|el| match el {
            SyntaxElement::Token(t) => t.text().contains('\n'),
            SyntaxElement::Node(_) => false,
        })
    }

    /// Returns whether `kind` is a major top-level / member declaration that
    /// expects blank-line separation from neighboring declarations.
    const fn is_block_declaration(kind: K) -> bool {
        matches!(
            kind,
            K::CLASS_DECL
                | K::INTERFACE_DECL
                | K::OBJECT_DECL
                | K::COMPANION_OBJECT
                | K::FUNCTION_DECL
                | K::CONSTRUCTOR_DECL
                | K::INIT_BLOCK
        )
    }

    /// Returns whether `token` is the `@` of a label definition: it directly
    /// follows an identifier (`outer@`, `lambda@{`). In `break@outer`,
    /// `this@Foo` and `@Ann` it follows a keyword or nothing.
    fn is_label_at(token: &SyntaxToken) -> bool {
        token.kind() == K::AT && Self::prev_token_of(token).is_some_and(|p| p.kind() == K::IDENT)
    }

    /// Returns whether a child of a block belongs to the statement that follows
    /// it: the name and `@` of a label (loose tokens, the parser has no label
    /// node), or the modifiers of a local declaration such as `lateinit`.
    /// Printing a line break after it would change the program.
    fn attaches_to_next(element: &SyntaxElement) -> bool {
        let token = match element {
            SyntaxElement::Token(token) => token,
            // Local modifiers (`lateinit var x`) arrive as a `MODIFIERS` node in
            // front of the declaration. Annotations keep their own line.
            SyntaxElement::Node(node) => {
                return node.kind() == K::MODIFIERS
                    && !Self::is_empty_node(node)
                    && !node.children().any(|c| c.kind() == K::ANNOTATION);
            }
        };
        match token.kind() {
            K::AT => Self::is_label_at(token),
            K::IDENT => token.next_token().is_some_and(|n| n.kind() == K::AT),
            _ => false,
        }
    }

    /// Returns whether `node` has a braced body (`CLASS_BODY` or `BLOCK`).
    fn has_braced_body(node: &SyntaxNode) -> bool {
        node.children()
            .any(|c| matches!(c.kind(), K::CLASS_BODY | K::BLOCK))
    }

    /// Returns whether `node` contains zero non-whitespace/non-EOF tokens.
    fn is_empty_node(node: &SyntaxNode) -> bool {
        !node.descendants_with_tokens().any(|el| {
            matches!(
                el,
                SyntaxElement::Token(t) if !matches!(t.kind(), K::WHITESPACE | K::EOF)
            )
        })
    }

    fn visit_node(&mut self, node: &SyntaxNode) {
        match node.kind() {
            K::SOURCE_FILE => self.visit_source_file(node),
            K::CLASS_BODY => self.visit_class_body(node),
            K::PROPERTY_ACCESSOR | K::BACKING_FIELD => {
                // After an initializer, a same-line `get` or `set` can be
                // parsed as an infix call. Keep property bodies on their own lines.
                self.push_indent();
                if !self.at_line_start {
                    self.hardline();
                }
                self.visit_generic_node(node);
                self.pop_indent();
            }
            K::BLOCK => self.visit_block(node),
            K::WHEN_EXPR => self.visit_when_expr(node),
            K::WHEN_ENTRY => self.visit_when_entry(node),
            K::LAMBDA_EXPR => self.visit_lambda_expr(node),
            K::PARAMETER_LIST => self.visit_delimited_list(node, K::L_PAREN, K::R_PAREN),
            K::CALL_EXPR => self.visit_call_expr(node),
            K::MODIFIERS => self.visit_modifiers(node),
            K::ANNOTATION => self.visit_annotation(node),
            K::IF_EXPR => self.visit_if_expr(node),
            K::TRY_EXPR => self.visit_try_expr(node),
            K::FOR_EXPR | K::WHILE_EXPR => self.visit_loop_expr(node),
            K::DO_WHILE_EXPR => self.visit_do_while_expr(node),
            _ => self.visit_generic_node(node),
        }
    }

    /// Formats a Kotlin `SOURCE_FILE`:
    /// `package` -> blank line -> `import`s -> blank line -> declarations.
    fn visit_source_file(&mut self, node: &SyntaxNode) {
        let mut prev_kind: Option<K> = None;
        let mut prev_was_block = false;
        let mut prev_was_comment = false;

        for element in node.children_with_tokens() {
            match &element {
                SyntaxElement::Token(tok)
                    if tok.kind() == K::WHITESPACE || tok.kind() == K::EOF =>
                {
                    continue;
                }
                SyntaxElement::Node(n) if Self::is_empty_node(n) => {
                    continue;
                }
                SyntaxElement::Token(tok) if tok.kind().is_comment() => {
                    let had_blank = Self::source_blank_line_before(&element);
                    let had_newline = Self::source_newline_before_token(tok);
                    if self.emitted_any && had_newline {
                        let after_header =
                            matches!(prev_kind, Some(K::PACKAGE_DECL | K::IMPORT_DECL));
                        if (had_blank || after_header) && !prev_was_comment {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    self.emit_comment(tok, had_newline);
                    prev_was_comment = true;
                    continue;
                }
                _ => {}
            }

            let kind = element.kind();
            let is_block = match &element {
                SyntaxElement::Node(n) => {
                    Self::is_block_declaration(kind) || Self::has_braced_body(n)
                }
                SyntaxElement::Token(_) => false,
            };

            if self.emitted_any {
                let had_blank = Self::source_blank_line_before(&element);
                if prev_was_comment || self.after_standalone_comment {
                    // Keep comments attached to the following declaration unless
                    // the user explicitly placed a blank line after the comment.
                    if had_blank {
                        self.blank_line();
                    } else if !self.at_line_start {
                        self.hardline();
                    }
                } else if prev_kind == Some(K::MODIFIERS) {
                    // Sibling modifier keywords (e.g. `internal class Foo`) stay on the
                    // same line as the declaration; annotations already ended with hardline.
                } else if prev_kind == Some(K::ANNOTATION) {
                    if !self.at_line_start {
                        self.hardline();
                    }
                } else {
                    let needs_blank = match (prev_kind, kind) {
                        (Some(K::PACKAGE_DECL), _) => true,
                        (Some(K::IMPORT_DECL), K::IMPORT_DECL) => had_blank,
                        (Some(K::IMPORT_DECL), _) => true,
                        (Some(_), _) => had_blank || prev_was_block || is_block,
                        (None, _) => false,
                    };
                    if needs_blank {
                        self.blank_line();
                    } else if !self.at_line_start {
                        self.hardline();
                    }
                }
            }

            let trailing_comments = match &element {
                SyntaxElement::Node(child)
                    if matches!(child.kind(), K::PACKAGE_DECL | K::IMPORT_DECL) =>
                {
                    self.visit_header_decl(child)
                }
                SyntaxElement::Node(child) => {
                    self.visit_node(child);
                    Vec::new()
                }
                SyntaxElement::Token(tok) => {
                    self.emit_token(tok, node.kind());
                    Vec::new()
                }
            };

            prev_kind = Some(kind);
            prev_was_block = is_block;
            prev_was_comment = false;

            if !trailing_comments.is_empty() {
                // Leading comments for the next declaration (e.g. KDoc above a class)
                // can be attached as trailing trivia on the last `import`/`package` node.
                // Place a blank line between the header and the comment, then keep the
                // comment attached to the declaration that follows.
                self.blank_line();
                for (idx, comment) in trailing_comments.iter().enumerate() {
                    if idx > 0 {
                        if Self::source_blank_line_before(&SyntaxElement::Token(comment.clone())) {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    self.emit_comment(comment, true);
                }
                prev_was_comment = true;
            }
        }
    }

    /// Formats a `PACKAGE_DECL` or `IMPORT_DECL` and returns any trailing
    /// standalone comments (preceded by a newline) that belong to the next
    /// top-level declaration rather than the header itself.
    fn visit_header_decl(&mut self, node: &SyntaxNode) -> Vec<SyntaxToken> {
        let elements: Vec<SyntaxElement> = node.children_with_tokens().collect();
        let mut split = elements.len();
        while split > 0 {
            match &elements[split - 1] {
                SyntaxElement::Token(t) if t.kind() == K::WHITESPACE => split -= 1,
                SyntaxElement::Token(t)
                    if t.kind().is_comment() && Self::source_newline_before_token(t) =>
                {
                    split -= 1;
                }
                _ => break,
            }
        }

        let parent_kind = node.kind();
        for el in &elements[..split] {
            match el {
                SyntaxElement::Token(tok)
                    if tok.kind() == K::WHITESPACE || tok.kind() == K::EOF =>
                {
                    continue;
                }
                SyntaxElement::Token(tok) if tok.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(tok);
                    self.emit_comment(tok, had_newline);
                }
                SyntaxElement::Node(child) => self.visit_node(child),
                SyntaxElement::Token(tok) => self.emit_token(tok, parent_kind),
            }
        }

        elements[split..]
            .iter()
            .filter_map(|el| match el {
                SyntaxElement::Token(tok) if tok.kind().is_comment() => Some(tok.clone()),
                _ => None,
            })
            .collect()
    }

    /// Formats a `CLASS_BODY` (`{ ... }`), including enum entries and members.
    fn visit_class_body(&mut self, node: &SyntaxNode) {
        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| match el {
                SyntaxElement::Token(t) => t.kind() != K::WHITESPACE,
                SyntaxElement::Node(n) => !Self::is_empty_node(n),
            })
            .collect();

        // Check if body is empty (only `{` and `}`).
        let has_inner = children
            .iter()
            .any(|el| !matches!(el.kind(), K::L_BRACE | K::R_BRACE));

        if !has_inner {
            for el in &children {
                if let SyntaxElement::Token(t) = el {
                    self.emit_token(t, node.kind());
                }
            }
            return;
        }

        let mut prev_kind: Option<K> = None;
        let mut prev_was_block = false;
        let mut prev_was_comment = false;
        let mut inside_braces = false;

        for el in &children {
            match el {
                SyntaxElement::Token(t) if t.kind() == K::L_BRACE => {
                    self.emit_token(t, node.kind());
                    self.push_indent();
                    self.hardline();
                    inside_braces = true;
                    continue;
                }
                SyntaxElement::Token(t) if t.kind() == K::R_BRACE => {
                    if inside_braces {
                        self.close_indented_block();
                        inside_braces = false;
                    }
                    self.emit_token(t, node.kind());
                    continue;
                }
                SyntaxElement::Token(t) if t.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(t);
                    let had_blank = Self::source_blank_line_before(el);
                    if inside_braces && had_newline && prev_kind.is_some() {
                        if had_blank && !prev_was_comment {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    self.emit_comment(t, had_newline);
                    prev_was_comment = true;
                    continue;
                }
                // Comma or semicolon trailing an ENUM_ENTRY stays on the same line.
                SyntaxElement::Token(t)
                    if matches!(t.kind(), K::COMMA | K::SEMICOLON)
                        && prev_kind == Some(K::ENUM_ENTRY) =>
                {
                    self.emit_token(t, node.kind());
                    if t.kind() == K::SEMICOLON {
                        prev_kind = Some(K::SEMICOLON);
                    }
                    continue;
                }
                _ => {}
            }

            let kind = el.kind();
            let is_block = match el {
                SyntaxElement::Node(n) => {
                    Self::is_block_declaration(kind) || Self::has_braced_body(n)
                }
                SyntaxElement::Token(_) => false,
            };

            if inside_braces && (prev_kind.is_some() || prev_was_comment) {
                let had_blank = Self::source_blank_line_before(el);
                if prev_was_comment || self.after_standalone_comment {
                    if had_blank {
                        self.blank_line();
                    } else if !self.at_line_start {
                        self.hardline();
                    }
                } else if prev_kind == Some(K::MODIFIERS) {
                    // Sibling modifier keywords (e.g. `override fun run()`) stay on the
                    // same line as the declaration; annotations already ended with hardline.
                } else if prev_kind == Some(K::ANNOTATION) {
                    if !self.at_line_start {
                        self.hardline();
                    }
                } else {
                    let needs_blank = match (prev_kind, kind) {
                        (Some(K::ENUM_ENTRY), K::ENUM_ENTRY) => had_blank,
                        (Some(K::SEMICOLON), _) => true,
                        (Some(_), _) => had_blank || prev_was_block || is_block,
                        (None, _) => false,
                    };
                    if needs_blank {
                        self.blank_line();
                    } else if !self.at_line_start {
                        self.hardline();
                    }
                }
            }

            match el {
                SyntaxElement::Node(child) => self.visit_node(child),
                SyntaxElement::Token(tok) => self.emit_token(tok, node.kind()),
            }

            prev_kind = Some(kind);
            prev_was_block = is_block;
            prev_was_comment = false;
        }
    }

    /// Formats a `BLOCK` (`{ stmt1\n stmt2 }`).
    fn visit_block(&mut self, node: &SyntaxNode) {
        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();

        let has_inner = children
            .iter()
            .any(|el| !matches!(el.kind(), K::L_BRACE | K::R_BRACE));

        if !has_inner {
            for el in &children {
                if let SyntaxElement::Token(t) = el {
                    self.emit_token(t, node.kind());
                }
            }
            return;
        }

        let mut inside = false;
        let mut emitted_item = false;
        let mut prev_was_comment = false;
        let mut prev_attaches = false;

        for el in &children {
            match el {
                SyntaxElement::Token(t) if t.kind() == K::L_BRACE => {
                    self.emit_token(t, node.kind());
                    self.push_indent();
                    self.hardline();
                    inside = true;
                    continue;
                }
                SyntaxElement::Token(t) if t.kind() == K::R_BRACE => {
                    if inside {
                        self.close_indented_block();
                        inside = false;
                    }
                    self.emit_token(t, node.kind());
                    continue;
                }
                SyntaxElement::Token(t) if t.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(t);
                    let had_blank = Self::source_blank_line_before(el);
                    if inside && had_newline && emitted_item {
                        if had_blank && !prev_was_comment {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    self.emit_comment(t, had_newline);
                    emitted_item = true;
                    prev_was_comment = true;
                    continue;
                }
                // Trailing semicolon stays on the statement line.
                SyntaxElement::Token(t) if t.kind() == K::SEMICOLON => {
                    self.emit_token(t, node.kind());
                    continue;
                }
                _ => {}
            }

            if inside && emitted_item && !prev_attaches {
                let had_blank = Self::source_blank_line_before(el);
                if had_blank {
                    self.blank_line();
                } else if !self.at_line_start {
                    self.hardline();
                }
            }

            match el {
                SyntaxElement::Node(child) => self.visit_node(child),
                SyntaxElement::Token(tok) => self.emit_token(tok, node.kind()),
            }
            emitted_item = true;
            prev_was_comment = false;
            prev_attaches = Self::attaches_to_next(el);
        }
    }

    /// Formats a `WHEN_EXPR`: `when (subject) {\n    branch -> body\n}`.
    fn visit_when_expr(&mut self, node: &SyntaxNode) {
        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();

        let mut inside_braces = false;
        let mut emitted_in_body = false;

        for el in &children {
            match el {
                SyntaxElement::Token(t) if t.kind() == K::L_BRACE => {
                    self.emit_token(t, node.kind());
                    // Check if there is any element before R_BRACE.
                    let has_entries = children
                        .iter()
                        .skip_while(|c| c != &el)
                        .skip(1)
                        .any(|c| c.kind() != K::R_BRACE);
                    if has_entries {
                        self.push_indent();
                        self.hardline();
                        inside_braces = true;
                    }
                    continue;
                }
                SyntaxElement::Token(t) if t.kind() == K::R_BRACE => {
                    if inside_braces {
                        self.close_indented_block();
                        inside_braces = false;
                    }
                    self.emit_token(t, node.kind());
                    continue;
                }
                SyntaxElement::Token(t) if t.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(t);
                    if inside_braces && had_newline && emitted_in_body && !self.at_line_start {
                        self.hardline();
                    }
                    self.emit_comment(t, had_newline);
                    if inside_braces {
                        emitted_in_body = true;
                    }
                    continue;
                }
                SyntaxElement::Node(child) if child.kind() == K::WHEN_ENTRY => {
                    if inside_braces && emitted_in_body {
                        if Self::source_blank_line_before(el) {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    self.visit_when_entry(child);
                    emitted_in_body = true;
                    continue;
                }
                _ => {}
            }

            if inside_braces {
                // Fallback when parser emits tokens/nodes directly inside `when { ... }`
                // outside `WHEN_ENTRY`: start a new line when original source had a newline.
                let first_tok = match el {
                    SyntaxElement::Node(n) => n.first_token(),
                    SyntaxElement::Token(t) => Some(t.clone()),
                };
                if emitted_in_body
                    && first_tok
                        .as_ref()
                        .is_some_and(Self::source_newline_before_token)
                    && !self.at_line_start
                {
                    self.hardline();
                }
            }

            match el {
                SyntaxElement::Node(child) => self.visit_node(child),
                SyntaxElement::Token(tok) => self.emit_token(tok, node.kind()),
            }
            if inside_braces {
                emitted_in_body = true;
            }
        }
    }

    /// Formats a `WHEN_ENTRY` (`cond -> result`).
    fn visit_when_entry(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Formats a `LAMBDA_EXPR` (`{ it + 1 }` or multiline `{ x ->\n    ...\n}`).
    fn visit_lambda_expr(&mut self, node: &SyntaxNode) {
        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();

        let inner: Vec<&SyntaxElement> = children
            .iter()
            .filter(|el| !matches!(el.kind(), K::L_BRACE | K::R_BRACE))
            .collect();

        if inner.is_empty() {
            for el in &children {
                if let SyntaxElement::Token(t) = el {
                    self.emit_token(t, node.kind());
                }
            }
            return;
        }

        // Count body items (excluding LAMBDA_PARAMETERS and ARROW).
        let body_items = inner
            .iter()
            .filter(|el| !matches!(el.kind(), K::LAMBDA_PARAMETERS | K::ARROW))
            .count();
        let has_comments = node
            .descendants_with_tokens()
            .any(|el| el.kind().is_comment());
        let multiline = Self::node_is_multiline(node)
            || body_items != 1
            || has_comments
            || node.descendants().any(|n| n.kind() == K::BLOCK);

        if !multiline {
            // Break around the body before wrapping calls inside it. Otherwise
            // a newly wrapped call changes the lambda layout on the next pass.
            self.builder.begin_consistent(0);
            let has_parameters = inner.iter().any(|el| el.kind() == K::LAMBDA_PARAMETERS);
            let indent = i32::try_from(self.builder.config().indent_size).unwrap_or(4);
            for el in &children {
                match el {
                    SyntaxElement::Token(t) if t.kind() == K::L_BRACE => {
                        self.emit_token(t, node.kind());
                        if has_parameters {
                            self.builder.text(" ");
                        } else {
                            self.builder.space_with_offset(indent);
                        }
                        self.last_token = None;
                    }
                    SyntaxElement::Token(t) if t.kind() == K::R_BRACE => {
                        self.builder.space();
                        self.last_token = None;
                        self.emit_token(t, node.kind());
                    }
                    SyntaxElement::Node(child) if child.kind() == K::LAMBDA_PARAMETERS => {
                        self.visit_node(child);
                        self.builder.space_with_offset(indent);
                        self.last_token = None;
                    }
                    SyntaxElement::Node(child) => self.visit_node(child),
                    SyntaxElement::Token(tok) => self.emit_token(tok, node.kind()),
                }
            }
            self.builder.end();
            return;
        }

        // Multiline lambda: `{ params ->\n    stmt1\n    stmt2\n}`
        // The arrow of `{ x, y -> ... }` sits inside `LAMBDA_PARAMETERS`.
        let has_arrow = inner
            .iter()
            .any(|el| matches!(el.kind(), K::ARROW | K::LAMBDA_PARAMETERS));
        let mut in_body = false;
        let mut emitted_body_item = false;
        let mut prev_attaches = false;
        // The line break after `->` is only taken once the body has an item, so
        // an empty body prints as `{ x -> }`.
        let mut body_break_owed = false;

        for el in &children {
            if body_break_owed && el.kind() != K::R_BRACE {
                self.hardline();
                body_break_owed = false;
            }
            match el {
                SyntaxElement::Token(t) if t.kind() == K::L_BRACE => {
                    self.emit_token(t, node.kind());
                    if has_arrow {
                        self.builder.text(" ");
                        self.last_token = None;
                        self.at_line_start = false;
                    } else {
                        self.push_indent();
                        self.hardline();
                        in_body = true;
                    }
                }
                SyntaxElement::Token(t) if t.kind() == K::ARROW && !in_body => {
                    self.emit_token(t, node.kind());
                    self.push_indent();
                    self.hardline();
                    in_body = true;
                }
                SyntaxElement::Token(t) if t.kind() == K::R_BRACE => {
                    if body_break_owed {
                        self.pop_indent();
                        self.builder.text(" ");
                        self.last_token = None;
                        body_break_owed = false;
                    } else if in_body {
                        self.close_indented_block();
                    }
                    in_body = false;
                    self.emit_token(t, node.kind());
                }
                SyntaxElement::Token(t) if t.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(t);
                    if in_body && had_newline && emitted_body_item && !self.at_line_start {
                        self.hardline();
                    }
                    self.emit_comment(t, had_newline);
                    if in_body {
                        emitted_body_item = true;
                    }
                }
                SyntaxElement::Node(child) if child.kind() == K::LAMBDA_PARAMETERS && !in_body => {
                    self.visit_node(child);
                    self.push_indent();
                    in_body = true;
                    body_break_owed = true;
                }
                _ => {
                    if in_body && emitted_body_item && !prev_attaches {
                        if Self::source_blank_line_before(el) {
                            self.blank_line();
                        } else if !self.at_line_start {
                            self.hardline();
                        }
                    }
                    match el {
                        SyntaxElement::Node(child) => self.visit_node(child),
                        SyntaxElement::Token(tok) => self.emit_token(tok, node.kind()),
                    }
                    if in_body {
                        emitted_body_item = true;
                    }
                    prev_attaches = Self::attaches_to_next(el);
                }
            }
        }
    }

    /// Index of the comma that directly precedes the closing delimiter at
    /// `close_idx` (a trailing comma), if there is one. Comments between the
    /// comma and the delimiter do not count.
    fn trailing_comma_index(children: &[SyntaxElement], close_idx: usize) -> Option<usize> {
        children[..close_idx]
            .iter()
            .rposition(|el| !el.kind().is_comment())
            .filter(|&idx| children[idx].kind() == K::COMMA)
    }

    /// Prints `children[open_idx..=close_idx]`, a delimited comma-separated
    /// list, in a group that breaks one element per line when the list does not
    /// fit. A list that ends in a trailing comma or contains a comment always
    /// breaks that way (Kotlin coding conventions, ktfmt): a `//` comment ends
    /// its line, and `, )` is never printed.
    fn emit_wrapped_list(
        &mut self,
        parent_kind: K,
        children: &[SyntaxElement],
        open_idx: usize,
        close_idx: usize,
    ) {
        let indent = i32::try_from(self.builder.config().indent_size).unwrap_or(4);
        let trailing_comma = Self::trailing_comma_index(children, close_idx);
        let forced = trailing_comma.is_some()
            || children[open_idx..close_idx]
                .iter()
                .any(|el| el.kind().is_comment());
        // A line break owed before the next element. It is taken lazily so a
        // comment that trails the previous element stays on its line.
        let mut break_owed = false;
        let mut group_open = false;

        for (idx, el) in children
            .iter()
            .enumerate()
            .take(close_idx + 1)
            .skip(open_idx)
        {
            if idx == open_idx {
                let SyntaxElement::Token(t) = el else {
                    continue;
                };
                self.builder.begin_consistent(0);
                self.emit_token(t, parent_kind);
                self.builder.begin_consistent(indent);
                if forced {
                    break_owed = true;
                } else {
                    self.builder.softline();
                    self.last_token = None;
                }
                group_open = true;
                continue;
            }
            if idx == close_idx {
                let SyntaxElement::Token(t) = el else {
                    continue;
                };
                if forced && self.after_line_comment && self.builder.retract_line_comment_break() {
                    // The closing delimiter sits at the outer indentation.
                    self.at_line_start = false;
                    self.after_line_comment = false;
                }
                self.builder.end();
                if forced {
                    self.hardline();
                } else {
                    self.builder.softline();
                    self.last_token = None;
                }
                self.emit_token(t, parent_kind);
                self.builder.end();
                group_open = false;
                continue;
            }
            match el {
                SyntaxElement::Token(t) if t.kind() == K::COMMA => {
                    self.emit_token(t, parent_kind);
                    if forced {
                        break_owed = true;
                    } else {
                        self.breakable_space();
                        self.last_token = None;
                    }
                }
                SyntaxElement::Token(t) if t.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(t);
                    if had_newline && !self.at_line_start {
                        self.hardline();
                    }
                    self.emit_comment(t, had_newline);
                    break_owed = true;
                }
                _ => {
                    if break_owed && !self.at_line_start {
                        self.hardline();
                    }
                    break_owed = false;
                    match el {
                        SyntaxElement::Node(child) => self.visit_node(child),
                        SyntaxElement::Token(tok) => self.emit_token(tok, parent_kind),
                    }
                }
            }
        }
        if group_open {
            self.builder.end();
            self.builder.end();
        }
    }

    /// Formats a parenthesized comma-separated list (e.g., `PARAMETER_LIST`)
    /// with width-aware `ktfmt`-style wrapping when it exceeds line width.
    fn visit_delimited_list(&mut self, node: &SyntaxNode, open: K, close: K) {
        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();
        let has_raw_string = node
            .descendants_with_tokens()
            .any(|el| el.kind() == K::RAW_STRING_LITERAL);
        let open_idx = children.iter().position(|el| el.kind() == open);
        let close_idx = children.iter().rposition(|el| el.kind() == close);
        let item_count = children
            .iter()
            .filter(|el| !matches!(el.kind(), K::L_PAREN | K::R_PAREN | K::COMMA))
            .count();
        let (Some(open_idx), Some(close_idx)) = (open_idx, close_idx) else {
            self.visit_generic_node(node);
            return;
        };
        if item_count == 0 || has_raw_string || close_idx < open_idx {
            self.visit_generic_node(node);
            return;
        }
        let kind = node.kind();
        for el in &children[..open_idx] {
            self.visit_generic_element(el, kind);
        }
        self.emit_wrapped_list(kind, &children, open_idx, close_idx);
        for el in &children[close_idx + 1..] {
            self.visit_generic_element(el, kind);
        }
    }

    /// Formats a `CALL_EXPR`, wrapping long parenthesized argument lists cleanly
    /// while keeping trailing lambdas attached (`list.map { ... }`).
    fn visit_call_expr(&mut self, node: &SyntaxNode) {
        let has_raw_string = node
            .descendants_with_tokens()
            .any(|el| el.kind() == K::RAW_STRING_LITERAL);

        if has_raw_string {
            self.visit_generic_node(node);
            return;
        }

        let children: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();

        // Only open a breakable group if there is at least one argument between `(` and `)`.
        let lparen_idx = children.iter().position(|el| el.kind() == K::L_PAREN);
        let rparen_idx = children.iter().rposition(|el| el.kind() == K::R_PAREN);
        let (Some(open_idx), Some(close_idx)) = (lparen_idx, rparen_idx) else {
            self.visit_generic_node(node);
            return;
        };
        if close_idx <= open_idx + 1 {
            self.visit_generic_node(node);
            return;
        }

        let kind = node.kind();
        for el in &children[..open_idx] {
            self.visit_generic_element(el, kind);
        }
        self.emit_wrapped_list(kind, &children, open_idx, close_idx);
        for el in &children[close_idx + 1..] {
            self.visit_generic_element(el, kind);
        }
    }

    /// Formats a `MODIFIERS` list. Declaration-level annotations sit on their
    /// own line above the declaration; parameter/inline annotations stay inline.
    fn visit_modifiers(&mut self, node: &SyntaxNode) {
        let declaration_level = node.parent().is_some_and(|p| {
            matches!(
                p.kind(),
                K::SOURCE_FILE
                    | K::CLASS_BODY
                    | K::CLASS_DECL
                    | K::INTERFACE_DECL
                    | K::OBJECT_DECL
                    | K::COMPANION_OBJECT
                    | K::FUNCTION_DECL
                    | K::CONSTRUCTOR_DECL
                    | K::PROPERTY_DECL
                    | K::TYPEALIAS_DECL
            )
        });

        let elements: Vec<SyntaxElement> = node
            .children_with_tokens()
            .filter(|el| !matches!(el, SyntaxElement::Token(t) if t.kind() == K::WHITESPACE))
            .collect();

        for (idx, el) in elements.iter().enumerate() {
            match el {
                SyntaxElement::Node(child) if child.kind() == K::ANNOTATION => {
                    self.visit_annotation(child);
                    if declaration_level {
                        // Put declaration annotations on their own line before
                        // the next annotation, modifier, or declaration keyword.
                        self.hardline();
                    }
                }
                SyntaxElement::Token(tok) if tok.kind().is_comment() => {
                    let had_newline = Self::source_newline_before_token(tok);
                    self.emit_comment(tok, had_newline);
                }
                SyntaxElement::Node(child) => self.visit_node(child),
                SyntaxElement::Token(tok) => {
                    self.emit_token(tok, node.kind());
                    let _ = idx;
                }
            }
        }
    }

    /// Formats an `ANNOTATION` (`@Foo`, `@file:JvmName("Bar")`, `@Suppress("A", "B")`).
    fn visit_annotation(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Formats an `IF_EXPR` (`if (cond) { ... } else { ... }`).
    fn visit_if_expr(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Formats a `TRY_EXPR` (`try { ... } catch (e: E) { ... } finally { ... }`).
    fn visit_try_expr(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Formats `FOR_EXPR` / `WHILE_EXPR`.
    fn visit_loop_expr(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Formats `DO_WHILE_EXPR`.
    fn visit_do_while_expr(&mut self, node: &SyntaxNode) {
        self.visit_generic_node(node);
    }

    /// Default CST visitor: visits every non-whitespace child/token in exact
    /// source order so no syntax token or comment can ever be dropped.
    fn visit_generic_node(&mut self, node: &SyntaxNode) {
        let parent_kind = node.kind();
        for el in node.children_with_tokens() {
            self.visit_generic_element(&el, parent_kind);
        }
    }

    /// One child of [`Self::visit_generic_node`].
    fn visit_generic_element(&mut self, el: &SyntaxElement, parent_kind: K) {
        match el {
            SyntaxElement::Token(tok) if tok.kind() == K::WHITESPACE || tok.kind() == K::EOF => {}
            SyntaxElement::Token(tok) if tok.kind().is_comment() => {
                let had_newline = Self::source_newline_before_token(tok);
                if had_newline {
                    // The parser keeps the comments that follow a declaration
                    // inside it, with the blank line that precedes them.
                    let blank = self.emitted_any
                        && Self::source_blank_line_before(&SyntaxElement::Token(tok.clone()));
                    if blank {
                        self.blank_line();
                    } else if !self.at_line_start {
                        self.hardline();
                    }
                }
                self.emit_comment(tok, had_newline);
            }
            SyntaxElement::Node(child) => self.visit_node(child),
            SyntaxElement::Token(tok) => self.emit_token(tok, parent_kind),
        }
    }

    /// Emits a line comment or block/KDoc comment, preserving trailing inline
    /// placement or re-indenting multiline KDoc cleanly.
    fn emit_comment(&mut self, token: &SyntaxToken, had_newline: bool) {
        let text = token.text();
        if had_newline && !self.at_line_start {
            self.hardline();
        }
        self.after_standalone_comment = had_newline || self.at_line_start;
        match token.kind() {
            K::LINE_COMMENT => {
                if !had_newline && !self.at_line_start {
                    self.builder.text(" ");
                }
                self.builder.line_comment(text.trim_end());
                self.last_token = None;
                self.emitted_any = true;
                self.at_line_start = true;
                self.after_line_comment = true;
            }
            K::BLOCK_COMMENT => {
                self.after_line_comment = false;
                if text.contains('\n') {
                    if !had_newline && !self.at_line_start {
                        self.builder.text(" ");
                    }
                    let lines: Vec<&str> = text.split('\n').collect();
                    for (idx, line) in lines.iter().enumerate() {
                        if idx == 0 {
                            self.builder.text(line.trim_end());
                        } else {
                            self.builder.hardline();
                            let trimmed = line.trim();
                            if trimmed.starts_with('*') {
                                self.builder.text(format!(" {trimmed}"));
                            } else if !trimmed.is_empty() {
                                self.builder.text(trimmed);
                            }
                        }
                    }
                    self.last_token = None;
                    self.emitted_any = true;
                    self.at_line_start = false;
                } else {
                    if !self.at_line_start && self.last_token.is_some() {
                        self.builder.text(" ");
                    }
                    self.builder.literal(text);
                    self.last_token = None;
                    self.emitted_any = true;
                    self.at_line_start = false;
                }
            }
            _ => {}
        }
    }

    /// Emits a single non-trivia token with Kotlin-idiomatic spacing relative
    /// to the previously emitted token on the same line.
    fn emit_token(&mut self, token: &SyntaxToken, parent_kind: K) {
        let kind = token.kind();
        let is_unary_prefix = Self::is_unary_prefix_token(token, parent_kind);

        if let Some(prev) = self.last_token {
            if Self::needs_space_between(prev, kind, parent_kind, token, is_unary_prefix) {
                self.builder.text(" ");
            }
        }

        if kind == K::RAW_STRING_LITERAL {
            // The lines of a raw string are its value: keep them byte for byte.
            self.builder.verbatim(token.text());
        } else {
            self.builder.text(token.text());
        }

        let is_control_rparen = kind == K::R_PAREN
            && matches!(
                parent_kind,
                K::IF_EXPR | K::WHEN_EXPR | K::FOR_EXPR | K::WHILE_EXPR | K::CATCH_CLAUSE
            );

        self.last_token = Some(LastToken {
            kind,
            parent_kind,
            is_control_rparen,
            is_unary_prefix,
            is_label_at: Self::is_label_at(token),
        });
        self.emitted_any = true;
        self.at_line_start = false;
        self.after_standalone_comment = false;
        self.after_line_comment = false;
    }

    /// Returns whether `token` is a prefix unary operator (`-x`, `+x`, `!x`,
    /// `++x`, `--x`, or spread `*args`) that should attach tightly to its operand.
    fn is_unary_prefix_token(token: &SyntaxToken, parent_kind: K) -> bool {
        let kind = token.kind();
        if parent_kind == K::UNARY_EXPR
            && matches!(
                kind,
                K::PLUS | K::MINUS | K::BANG | K::PLUSPLUS | K::MINUSMINUS
            )
        {
            // Prefix unary operator appears before its operand (no preceding non-trivia sibling).
            let has_prev = token
                .prev_sibling_or_token()
                .is_some_and(|el| !el.kind().is_trivia());
            return !has_prev;
        }
        // Spread operator `*args` in a call argument list.
        if kind == K::STAR && parent_kind == K::CALL_EXPR {
            return true;
        }
        false
    }

    /// Determines whether a single space belongs between `prev` and `next` on
    /// the same line.
    fn needs_space_between(
        prev: LastToken,
        next: K,
        next_parent: K,
        next_token: &SyntaxToken,
        next_is_unary_prefix: bool,
    ) -> bool {
        // A label definition `name@` is tight on the left. What follows its `@`
        // keeps the source's choice: `outer@ for (...)` versus `lambda@{ ... }`.
        if next == K::AT && prev.kind == K::IDENT && !Self::had_whitespace_before(next_token) {
            return false;
        }
        if prev.is_label_at {
            return Self::had_whitespace_before(next_token);
        }
        // Never insert a space after an opening delimiter or tightly-bound prefix.
        if matches!(prev.kind, K::L_PAREN | K::L_BRACKET | K::AT) {
            return false;
        }
        if prev.is_unary_prefix {
            return false;
        }
        // `is Array<*> ->` in a `when` entry: the parser leaves the type's angle
        // brackets as plain tokens of the entry, so they would be taken for
        // comparisons. As `Array < * >` the result no longer parses.
        if next_parent == K::WHEN_ENTRY
            && Self::is_type_test_token(next_token)
            && (matches!(next, K::LT | K::GT) || prev.kind == K::LT)
        {
            return false;
        }
        // Two word-like tokens (identifiers, keywords, modifiers, literals) that the
        // source separated by whitespace must stay separated, or they would lex as one
        // identifier (`vararg xs` -> `varargxs`).
        if Self::is_word_like(prev.kind) && Self::is_word_like(next) {
            if Self::had_whitespace_before(next_token) {
                return true;
            }
            // `5u`, `10UL`: a numeric literal's suffix is lexed as a separate identifier
            // but belongs to the literal.
            if matches!(
                prev.kind,
                K::INT_LITERAL | K::LONG_LITERAL | K::FLOAT_LITERAL | K::DOUBLE_LITERAL
            ) && next == K::IDENT
            {
                return false;
            }
        }
        // Never insert a space before closing delimiters, punctuation, or tight suffixes.
        if matches!(
            next,
            K::R_PAREN
                | K::R_BRACKET
                | K::COMMA
                | K::SEMICOLON
                | K::QUESTION
                | K::NOT_NULL
                | K::DOT
                | K::SAFE_CALL
                | K::RANGE
                | K::RANGE_UNTIL
        ) {
            return false;
        }
        // Tight postfix `++` / `--` inside UNARY_EXPR.
        if matches!(next, K::PLUSPLUS | K::MINUSMINUS) && !next_is_unary_prefix {
            return false;
        }
        // No space after `.`, `?.`, `..`, `..<`, `::`
        if matches!(
            prev.kind,
            K::DOT | K::SAFE_CALL | K::RANGE | K::RANGE_UNTIL | K::COLONCOLON
        ) {
            return false;
        }
        // `::` has no space before when it's a bound member reference (`Foo::bar`),
        // but keeps a space after keywords/operators (`return ::foo`, `= ::bar`).
        if next == K::COLONCOLON {
            return Self::is_binary_op(prev.kind)
                || Self::is_word_keyword(prev.kind)
                || matches!(prev.kind, K::COMMA | K::COLON | K::ARROW);
        }
        // Labeled expressions (`return@foo`, `this@Outer`, `break@loop`, `continue@loop`):
        // `@` directly after `return`/`this`/`super`/`break`/`continue` with no space in source.
        if next == K::AT
            && matches!(
                prev.kind,
                K::RETURN_KW | K::THIS_KW | K::SUPER_KW | K::BREAK_KW | K::CONTINUE_KW
            )
            && !Self::had_whitespace_before(next_token)
        {
            return false;
        }
        // Generic angle brackets `<...>` inside TYPE_PARAMETER_LIST / TYPE_ARGUMENT_LIST.
        let prev_in_generics = matches!(
            prev.parent_kind,
            K::TYPE_PARAMETER_LIST | K::TYPE_ARGUMENT_LIST
        );
        let next_in_generics =
            matches!(next_parent, K::TYPE_PARAMETER_LIST | K::TYPE_ARGUMENT_LIST);

        if prev.kind == K::L_ANGLE || (prev.kind == K::LT && prev_in_generics) {
            return false;
        }
        if next == K::R_ANGLE || (next == K::GT && next_in_generics) {
            return false;
        }
        // Space before `<T>` in `fun <T> foo()`, no space in `List<String>` / `foo<Int>()`.
        if next == K::L_ANGLE || (next == K::LT && next_in_generics) {
            return prev.kind == K::FUN_KW;
        }
        // Space after `>` in `fun <T> foo()`, no space before `(`, `.`, `?.`, `?`, `:`, `,`, `>`.
        if prev.kind == K::R_ANGLE || (prev.kind == K::GT && prev_in_generics) {
            return !matches!(
                next,
                K::L_PAREN | K::L_BRACKET | K::COLON | K::DOT | K::SAFE_CALL | K::QUESTION
            );
        }
        // Wildcard star projection `List<*>` or `import foo.*`.
        if next == K::STAR && (next_in_generics || next_parent == K::IMPORT_DECL) {
            return false;
        }
        if prev.kind == K::STAR && (prev_in_generics || prev.parent_kind == K::IMPORT_DECL) {
            return false;
        }
        // Colon spacing rules:
        // 1. Inside ANNOTATION (`@file:JvmName`, `@get:Rule`): no space before or after.
        if (next == K::COLON && next_parent == K::ANNOTATION)
            || (prev.kind == K::COLON && prev.parent_kind == K::ANNOTATION)
        {
            return false;
        }
        // 2. Supertype / delegation / type constraint colon (`class A : B`, `T : Any`,
        //    `constructor() : super()`): space before and after.
        if next == K::COLON {
            return matches!(
                next_parent,
                K::CLASS_DECL
                    | K::INTERFACE_DECL
                    | K::OBJECT_DECL
                    | K::COMPANION_OBJECT
                    | K::CONSTRUCTOR_DECL
                    | K::TYPE_PARAMETER
                    | K::TYPE_CONSTRAINT
            );
        }
        if prev.kind == K::COLON {
            return true;
        }
        // Opening brace `{` gets a space before it (except after `(`, `[`, `{`).
        if next == K::L_BRACE {
            return !matches!(prev.kind, K::L_PAREN | K::L_BRACKET | K::L_BRACE);
        }
        // Opening paren `(`: space after control keywords, binary ops, comma, colon, arrow,
        // `return`/`throw`/`val`/`var`/`in`/`is`/`as`; NO space after function/class/call name.
        if next == K::L_PAREN {
            // Without this separator the function type becomes annotation arguments.
            if prev.parent_kind == K::ANNOTATION && next_parent == K::FUNCTION_TYPE {
                return true;
            }
            return matches!(
                prev.kind,
                K::IF_KW
                    | K::WHEN_KW
                    | K::FOR_KW
                    | K::WHILE_KW
                    | K::CATCH_KW
                    | K::RETURN_KW
                    | K::THROW_KW
                    | K::VAL_KW
                    | K::VAR_KW
                    | K::ELSE_KW
                    | K::ARROW
                    | K::COLON
                    | K::COMMA
                    | K::IS_KW
                    | K::NOT_IS
                    | K::IN_KW
                    | K::NOT_IN
                    | K::AS_KW
                    | K::SAFE_CAST
            ) || Self::is_binary_op(prev.kind);
        }
        // Opening bracket `[`: space only after operators/keywords, never after receiver `arr[0]`.
        if next == K::L_BRACKET {
            return Self::is_binary_op(prev.kind)
                || matches!(prev.kind, K::RETURN_KW | K::COMMA | K::COLON | K::ARROW);
        }
        // Closing `)` of control-flow header followed by body/statement (`if (x) foo()`).
        if prev.is_control_rparen {
            return true;
        }
        // Comma and semicolon followed by another token on the same line.
        if matches!(prev.kind, K::COMMA | K::SEMICOLON) {
            return true;
        }
        // Binary operators & arrows & keyword operators (`is`, `in`, `as`, `by`).
        if Self::is_binary_op(prev.kind) || (Self::is_binary_op(next) && !next_is_unary_prefix) {
            return true;
        }
        // Prefix unary operator preceded by an expression/keyword (`return -1`, `val x = !y`, `if (!ok)`).
        if next_is_unary_prefix {
            return Self::is_word_keyword(prev.kind)
                || matches!(prev.kind, K::IDENT | K::BACKTICK_IDENT | K::R_PAREN);
        }
        // Closing `}` followed by `else`, `catch`, `finally`, `while`, etc.
        if prev.kind == K::R_BRACE {
            return true;
        }
        // Keywords or identifiers separated from following word/literal/annotation/symbol.
        if Self::is_word_like(prev.kind) && (Self::is_word_like(next) || next == K::AT) {
            return true;
        }
        // Closing `)` or `]` followed by keyword/ident/annotation (e.g., `@Foo(1) class Bar`, `() -> Int`, `data class A(val x: Int) : B`).
        if matches!(prev.kind, K::R_PAREN | K::R_BRACKET)
            && (Self::is_word_like(next) || next == K::AT)
        {
            return true;
        }
        // Nullable `?` followed by a word or operator (e.g., `String? = null` handled by binary op, `val x: String? by lazy`).
        if prev.kind == K::QUESTION && Self::is_word_like(next) {
            return true;
        }
        // `!!` followed by keyword (`x!! as String`, `x!! in list`).
        if prev.kind == K::NOT_NULL && Self::is_word_like(next) {
            return true;
        }

        false
    }

    /// Whether `token` follows an `is` / `!is` in the same `when` entry, so it
    /// belongs to a type test such as `is List<String>`.
    fn is_type_test_token(token: &SyntaxToken) -> bool {
        token
            .siblings_with_tokens(rowan::Direction::Prev)
            .any(|el| matches!(el.kind(), K::IS_KW | K::NOT_IS))
    }

    fn had_whitespace_before(token: &SyntaxToken) -> bool {
        Self::prev_token_of(token).is_some_and(|prev| prev.kind() == K::WHITESPACE)
    }

    const fn is_binary_op(kind: K) -> bool {
        matches!(
            kind,
            K::PLUS
                | K::MINUS
                | K::STAR
                | K::SLASH
                | K::PERCENT
                | K::EQ
                | K::EQEQ
                | K::BANGEQ
                | K::EQEQEQ
                | K::BANGEQEQ
                | K::LT
                | K::GT
                | K::LTEQ
                | K::GTEQ
                | K::AMPAMP
                | K::PIPEPIPE
                | K::ARROW
                | K::DOUBLE_ARROW
                | K::ELVIS
                | K::PLUSEQ
                | K::MINUSEQ
                | K::STAREQ
                | K::SLASHEQ
                | K::PERCENTEQ
                | K::AMP
                | K::PIPE
                | K::CARET
                | K::IS_KW
                | K::NOT_IS
                | K::IN_KW
                | K::NOT_IN
                | K::AS_KW
                | K::SAFE_CAST
                | K::BY_KW
        )
    }

    const fn is_word_keyword(kind: K) -> bool {
        kind.is_keyword()
    }

    /// Whether a token is made of identifier characters: identifiers, hard and
    /// soft keywords, modifiers and literals. `SyntaxKind::is_keyword` leaves out
    /// the parameter modifiers, so list them here.
    const fn is_word_like(kind: K) -> bool {
        kind.is_keyword()
            || kind.is_literal()
            || matches!(
                kind,
                K::VARARG_KW
                    | K::NOINLINE_KW
                    | K::CROSSINLINE_KW
                    | K::IDENT
                    | K::BACKTICK_IDENT
                    | K::INT_LITERAL
                    | K::LONG_LITERAL
                    | K::FLOAT_LITERAL
                    | K::DOUBLE_LITERAL
                    | K::STRING_LITERAL
                    | K::CHAR_LITERAL
                    | K::RAW_STRING_LITERAL
            )
    }
}
