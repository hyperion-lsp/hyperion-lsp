// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Java code actions are judged by the text they leave behind: every test
//! applies the returned edit to the source files and compares the complete
//! resulting text, so a stray modifier or a missing method cannot hide.
//!
//! The selection in a fixture is written `⟦like this⟧`, a bare cursor as `¦`.
//! (`«»` would be read by the harness as a named marker.)

use std::collections::BTreeMap;

use crate::lsp_test_framework::LspTest;
use tower_lsp::lsp_types::{
    CodeActionOrCommand, DocumentChangeOperation, DocumentChanges, OneOf, Position, Range,
    ResourceOp, TextEdit, Url,
};

/// One request against a workspace of fixtures, and the means to apply its answer.
struct Case {
    test: LspTest,
    file: String,
    range: Range,
    sources: BTreeMap<String, String>,
}

fn position_at(text: &str, offset: usize) -> Position {
    let before = &text[..offset];
    let line = before.matches('\n').count() as u32;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    Position::new(line, text[line_start..offset].encode_utf16().count() as u32)
}

fn offset_at(text: &str, position: Position) -> usize {
    let mut line_start = 0;
    for _ in 0..position.line {
        match text[line_start..].find('\n') {
            Some(i) => line_start += i + 1,
            None => return text.len(),
        }
    }
    let mut units = 0u32;
    for (index, ch) in text[line_start..].char_indices() {
        if units >= position.character || ch == '\n' {
            return line_start + index;
        }
        units += ch.len_utf16() as u32;
    }
    text.len()
}

impl Case {
    /// `marked` is the file to request actions in (with `⟦⟧` or `¦`); `others`
    /// are further files of the workspace as `(path, text)`.
    fn new(file: &str, marked: &str, others: &[(&str, &str)]) -> Self {
        let (clean, range) = if let (Some(open), Some(close)) = (marked.find('⟦'), marked.find('⟧'))
        {
            let without_close =
                format!("{}{}", &marked[..close], &marked[close + '⟧'.len_utf8()..]);
            let clean = format!(
                "{}{}",
                &without_close[..open],
                &without_close[open + '⟦'.len_utf8()..]
            );
            let end = close - '⟦'.len_utf8();
            (
                clean.clone(),
                Range::new(position_at(&clean, open), position_at(&clean, end)),
            )
        } else {
            let cursor = marked.find('¦').expect("fixture has a selection or cursor");
            let clean = marked.replacen('¦', "", 1);
            let position = position_at(&clean, cursor);
            (clean, Range::new(position, position))
        };
        let mut test = LspTest::new();
        let mut sources = BTreeMap::new();
        test.add_file(file, &clean);
        sources.insert(file.to_string(), clean);
        for (path, text) in others {
            test.add_file(path, text);
            sources.insert((*path).to_string(), (*text).to_string());
        }
        Self {
            test,
            file: file.to_string(),
            range,
            sources,
        }
    }

    fn actions(&mut self) -> Vec<CodeActionOrCommand> {
        self.test
            .code_action(&self.file, self.range, vec![])
            .expect("code action request")
            .unwrap_or_default()
    }

    fn titles(&mut self) -> Vec<String> {
        let actions = self.actions();
        self.titles_of(&actions)
    }

    /// Apply the first action whose title starts with `prefix`; panics listing
    /// the offered titles when there is none. The result maps every file to its
    /// final text.
    fn apply(&mut self, prefix: &str) -> BTreeMap<String, String> {
        let actions = self.actions();
        let action = actions
            .iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title.starts_with(prefix) => {
                    Some(action.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "no action starting with {prefix:?}; offered: {:?}",
                    self.titles_of(&actions)
                )
            });
        let edit = action.edit.expect("action carries an edit");
        let mut per_file: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
        let mut created: Vec<String> = Vec::new();
        let file_of = |uri: &Url, test: &LspTest, sources: &BTreeMap<String, String>| {
            let known = sources
                .keys()
                .find(|path| test.file_uri(path).as_ref() == Ok(uri))
                .cloned();
            known.unwrap_or_else(|| {
                let root = test.workspace_root_path();
                let path = uri.to_file_path().expect("file URI");
                let relative = path
                    .strip_prefix(&root)
                    .unwrap_or_else(|_| {
                        panic!(
                            "{} outside the workspace {}",
                            path.display(),
                            root.display()
                        )
                    })
                    .to_string_lossy()
                    .into_owned();
                relative
                    .strip_prefix("src/main/java/")
                    .map_or(relative.clone(), str::to_owned)
            })
        };
        if let Some(changes) = &edit.changes {
            for (uri, edits) in changes {
                let path = file_of(uri, &self.test, &self.sources);
                per_file.entry(path).or_default().extend(edits.clone());
            }
        }
        if let Some(document_changes) = &edit.document_changes {
            let operations: Vec<DocumentChangeOperation> = match document_changes {
                DocumentChanges::Edits(edits) => edits
                    .iter()
                    .cloned()
                    .map(DocumentChangeOperation::Edit)
                    .collect(),
                DocumentChanges::Operations(operations) => operations.clone(),
            };
            for operation in operations {
                match operation {
                    DocumentChangeOperation::Edit(document) => {
                        let path = file_of(&document.text_document.uri, &self.test, &self.sources);
                        for edit in document.edits {
                            per_file.entry(path.clone()).or_default().push(match edit {
                                OneOf::Left(edit) => edit,
                                OneOf::Right(annotated) => annotated.text_edit,
                            });
                        }
                    }
                    DocumentChangeOperation::Op(ResourceOp::Create(create)) => {
                        created.push(file_of(&create.uri, &self.test, &self.sources));
                    }
                    DocumentChangeOperation::Op(other) => {
                        panic!("unexpected resource operation {other:?}")
                    }
                }
            }
        }
        let mut result = self.sources.clone();
        for path in created {
            result.entry(path).or_default();
        }
        for (path, mut edits) in per_file {
            let text = result.entry(path).or_default();
            edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
            for edit in edits.into_iter().rev() {
                let start = offset_at(text, edit.range.start);
                let end = offset_at(text, edit.range.end);
                text.replace_range(start..end, &edit.new_text);
            }
        }
        result
    }

    fn titles_of(&self, actions: &[CodeActionOrCommand]) -> Vec<String> {
        actions
            .iter()
            .map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.title.clone(),
                CodeActionOrCommand::Command(command) => command.title.clone(),
            })
            .collect()
    }
}

// ===== Move method to a parameter type =====

/// A method whose only candidate target is a JDK type or an array cannot be
/// moved anywhere, so the action must not be offered; before, it deleted the
/// method and inserted it nowhere.
#[test]
fn move_to_parameter_type_is_not_offered_for_array_and_jdk_types() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    ¦public static void main(String[] args) {
        System.out.println(1);
    }

    static int total(java.util.List<Integer> xs) {
        return xs.size();
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles.iter().any(|title| title.contains("to class")),
        "no move target exists in the workspace, got {titles:?}"
    );
}

/// When the parameter's type is declared in the workspace the method is moved:
/// the deletion and the insertion come together.
#[test]
fn move_to_parameter_type_moves_the_method_into_the_workspace_class() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int ¦price(Order order) {
        return order.qty * 2;
    }
}
",
        &[(
            "Order.java",
            r"public class Order {
    int qty;
    Order next;
}
",
        )],
    );
    let result = case.apply("Move 'price' to class 'Order'");
    assert_eq!(result["Main.java"], "public class Main {\n\n}\n");
    assert_eq!(
        result["Order.java"],
        r"public class Order {
    int qty;
    Order next;

    public int price() {
        return this.qty * 2;
    }
}
"
    );
}

// ===== Move static method to a utility class =====

/// JLS 8.4: modifiers and annotations belong to the method declaration, so a
/// move takes them (and the Javadoc) along instead of leaving them behind.
#[test]
fn move_static_method_takes_modifiers_and_javadoc_along() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    /** Doubles. */
    public static int ¦dbl(int x) {
        return x * 2;
    }

    public static void main(String[] args) {
        System.out.println(Main.dbl(3));
    }
}
",
        &[(
            "Use.java",
            "class Use { int q() { return Main.dbl(4); } }\n",
        )],
    );
    let result = case.apply("Move 'dbl'");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    public static void main(String[] args) {
        System.out.println(DblUtils.dbl(3));
    }
}
"
    );
    assert_eq!(
        result["DblUtils.java"],
        r"public final class DblUtils {
    private DblUtils() {} // Utility class

    /** Doubles. */
    public static int dbl(int x) {
        return x * 2;
    }
}
"
    );
    assert_eq!(
        result["Use.java"],
        "class Use { int q() { return DblUtils.dbl(4); } }\n"
    );
}

/// The method is moved only when the cursor is on its declaration, not
/// anywhere within a couple of hundred bytes after some `static`.
#[test]
fn move_static_method_is_not_offered_in_another_members_body() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int next() { return 1; }

    public static void main(String[] args) {
        int a = ¦next();
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title.starts_with("Move 'next'") || title.starts_with("Move 'main'")),
        "cursor is in a method body, got {titles:?}"
    );
}

/// A method that uses other members of its class cannot leave without them
/// (they would no longer resolve), so no move is offered.
#[test]
fn move_static_method_is_refused_when_it_uses_sibling_members() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int counter = 0;
    static int next() { return ++counter; }

    public static void ¦main(String[] args) {
        System.out.println(next());
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles.iter().any(|title| title.starts_with("Move 'main'")),
        "main uses next(), got {titles:?}"
    );
}

/// An unqualified call inside the class would stop resolving after the move,
/// so it is qualified with the new class.
#[test]
fn move_static_method_qualifies_unqualified_callers_in_the_class() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int ¦twice(int x) { return x * 2; }

    static int four() { return twice(2) * 2; }
}
",
        &[],
    );
    let result = case.apply("Move 'twice'");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    static int four() { return TwiceUtils.twice(2) * 2; }
}
"
    );
    assert_eq!(
        result["TwiceUtils.java"],
        r"public final class TwiceUtils {
    private TwiceUtils() {} // Utility class

    static int twice(int x) { return x * 2; }
}
"
    );
}

// ===== Extract method: variables the selection assigns =====

/// Two outer locals assigned in the selection cannot both be returned, and
/// passing them by value would lose both writes (JLS 15.26: the assignment
/// changes the variable), so no extraction is offered.
#[test]
fn extract_method_is_not_offered_when_two_outer_locals_are_assigned() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    public static void main(String[] args) {
        int sum = 0;
        int prod = 1;
        ⟦for (int i = 1; i <= 5; i++) {
            sum += i;
            prod *= i;
        }⟧
        System.out.println(sum + " " + prod);
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title.starts_with("Extract method")),
        "sum and prod are both assigned and read afterwards, got {titles:?}"
    );
}

/// One assigned outer local is returned and assigned back at the call site.
#[test]
fn extract_method_returns_the_single_outer_local_the_selection_assigns() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    int base = 10;
    int calc(List<Integer> xs) {
        int total = 0;
        ⟦for (int x : xs) {
            if (x < 0) continue;
            total += x + base;
        }⟧
        return total;
    }
    public static void main(String[] args) {
        System.out.println(new Main().calc(List.of(1, -2, 3)));
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"import java.util.*;
public class Main {
    int base = 10;
    int calc(List<Integer> xs) {
        int total = 0;
        total = extractedMethod(xs, total);
        return total;
    }
    public static void main(String[] args) {
        System.out.println(new Main().calc(List.of(1, -2, 3)));
    }

    private int extractedMethod(List<Integer> xs, int total) {
        for (int x : xs) {
            if (x < 0) continue;
            total += x + base;
        }
        return total;
    }
}
"
    );
}

/// An outer local that is assigned and a local declared in the selection are
/// both needed afterwards: two results, so no extraction.
#[test]
fn extract_method_is_not_offered_for_an_assigned_outer_local_and_a_new_local() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    public static void main(String[] args) {
        int x = 5;
        ⟦x = x * 2;
        int y = x + 1;⟧
        System.out.println(x + " " + y);
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title.starts_with("Extract method")),
        "x and y are both live after the selection, got {titles:?}"
    );
}

/// A write that a later iteration of the enclosing loop reads is live-out even
/// though nothing after the selection mentions the variable.
#[test]
fn extract_method_returns_a_write_that_the_next_loop_iteration_reads() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static void run() {
        int last = 0;
        for (int i = 0; i < 3; i++) {
            System.out.println(last);
            ⟦last = i;⟧
        }
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    static void run() {
        int last = 0;
        for (int i = 0; i < 3; i++) {
            System.out.println(last);
            last = extractedMethod(i, last);
        }
    }

    private static int extractedMethod(int i, int last) {
        last = i;
        return last;
    }
}
"
    );
}

/// The call site would read a variable that may be unassigned (JLS 16), which
/// javac rejects, so a variable assigned without an initializer is not passed.
#[test]
fn extract_method_is_not_offered_for_an_assigned_local_without_initializer() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static void run() {
        int t;
        ⟦t = 5;⟧
        System.out.println(t);
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title.starts_with("Extract method")),
        "t is not definitely assigned before the selection, got {titles:?}"
    );
}

/// `int i` of an earlier loop is out of scope at the selection (JLS 6.4), so
/// the selection's own `i` is not a variable to pass in or return.
#[test]
fn extract_method_ignores_loop_variables_of_closed_scopes() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static void run() {
        for (int i = 0; i < 2; i++) { System.out.println(i); }
        ⟦for (int i = 0; i < 3; i++) { System.out.println(i * 2); }⟧
        for (int i = 0; i < 4; i++) { System.out.println(i); }
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    static void run() {
        for (int i = 0; i < 2; i++) { System.out.println(i); }
        extractedMethod();
        for (int i = 0; i < 4; i++) { System.out.println(i); }
    }

    private static void extractedMethod() {
        for (int i = 0; i < 3; i++) { System.out.println(i * 2); }
    }
}
"
    );
}

// ===== Extract method: variables used only as a call receiver =====

#[test]
fn extract_method_passes_locals_used_as_call_receivers() {
    let mut case = Case::new(
        "Main.java",
        r#"import java.util.*;
public class Main {
    public static void main(String[] args) {
        List<String> xs = new ArrayList<>();
        ⟦xs.add("a");
        xs.add("b");⟧
        System.out.println(xs);
    }
}
"#,
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r#"import java.util.*;
public class Main {
    public static void main(String[] args) {
        List<String> xs = new ArrayList<>();
        extractedMethod(xs);
        System.out.println(xs);
    }

    private static void extractedMethod(List<String> xs) {
        xs.add("a");
        xs.add("b");
    }
}
"#
    );
}

#[test]
fn extract_method_passes_every_receiver_of_an_expression() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    static int total(List<String> a, List<String> b) {
        return ⟦a.size() + b.size()⟧;
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"import java.util.*;
public class Main {
    static int total(List<String> a, List<String> b) {
        return extractedMethod(a, b);
    }

    private static int extractedMethod(List<String> a, List<String> b) {
        return a.size() + b.size();
    }
}
"
    );
}

/// The name of an unqualified call is a method, not a local: it is not a parameter.
#[test]
fn extract_method_does_not_pass_the_name_of_an_unqualified_call() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    static void show(List<String> xs) {}
    static void run(List<String> xs) {
        ⟦show(xs);⟧
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"import java.util.*;
public class Main {
    static void show(List<String> xs) {}
    static void run(List<String> xs) {
        extractedMethod(xs);
    }

    private static void extractedMethod(List<String> xs) {
        show(xs);
    }
}
"
    );
}

// ===== Generate: constructor, accessors, equals/hashCode, toString =====

const ARRAY_AND_MULTI_FIELDS: &str = r"public class Main {
    ¦private int[] data;
    private String first, second;
}
";

#[test]
fn generate_constructor_covers_array_and_multi_declarator_fields() {
    let mut case = Case::new("Main.java", ARRAY_AND_MULTI_FIELDS, &[]);
    let result = case.apply("Generate constructor");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private int[] data;
    private String first, second;

    public Main(int[] data, String first, String second) {
        this.data = data;
        this.first = first;
        this.second = second;
    }
}
"
    );
}

#[test]
fn generate_accessors_cover_array_and_multi_declarator_fields() {
    let mut case = Case::new("Main.java", ARRAY_AND_MULTI_FIELDS, &[]);
    let result = case.apply("Generate getters and setters");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private int[] data;
    private String first, second;

    public int[] getData() {
        return data;
    }

    public void setData(int[] data) {
        this.data = data;
    }

    public String getFirst() {
        return first;
    }

    public void setFirst(String first) {
        this.first = first;
    }

    public String getSecond() {
        return second;
    }

    public void setSecond(String second) {
        this.second = second;
    }
}
"
    );
}

/// Arrays compare by content with `java.util.Arrays`, not by reference.
#[test]
fn generate_equals_and_hash_code_compare_array_contents() {
    let mut case = Case::new("Main.java", ARRAY_AND_MULTI_FIELDS, &[]);
    let result = case.apply("Generate equals()");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private int[] data;
    private String first, second;

    @Override
    public boolean equals(Object obj) {
        if (this == obj) return true;
        if (obj == null || getClass() != obj.getClass()) return false;
        Main other = (Main) obj;
        return java.util.Arrays.equals(this.data, other.data)
            && java.util.Objects.equals(this.first, other.first)
            && java.util.Objects.equals(this.second, other.second);
    }

    @Override
    public int hashCode() {
        return java.util.Objects.hash(java.util.Arrays.hashCode(data), first, second);
    }
}
"
    );
}

#[test]
fn generate_to_string_prints_array_contents() {
    let mut case = Case::new("Main.java", ARRAY_AND_MULTI_FIELDS, &[]);
    let result = case.apply("Generate toString()");
    assert_eq!(
        result["Main.java"],
        r#"public class Main {
    private int[] data;
    private String first, second;

    @Override
    public String toString() {
        return "Main {" +
            "data=" + java.util.Arrays.toString(data) + ", " +
            "first=" + first + ", " +
            "second=" + second +
            "}";
    }
}
"#
    );
}

/// `int values[]` declares an array through the brackets after the name.
#[test]
fn generate_constructor_reads_array_brackets_after_the_name() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    ¦private int values[], count;
}
",
        &[],
    );
    let result = case.apply("Generate constructor");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private int values[], count;

    public Main(int[] values, int count) {
        this.values = values;
        this.count = count;
    }
}
"
    );
}

// ===== Convert to switch expression =====

/// JLS 15.28.1: a switch expression must be exhaustive, so without `default`
/// the conversion would not compile.
#[test]
fn switch_to_expression_is_not_offered_without_default() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    static String name(int k) {
        String r = "";
        ¦switch (k) {
            case 1: r = "one"; break;
            case 2: r = "two"; break;
        }
        return r;
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title == "Convert to switch expression"),
        "switch on int without default is not exhaustive, got {titles:?}"
    );
}

#[test]
fn switch_to_expression_is_not_offered_for_enum_missing_a_constant() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    enum E { A, B, C }
    static int f(E e) {
        ¦switch (e) {
            case A: return 1;
            case B: return 2;
        }
        return 0;
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(
        !titles
            .iter()
            .any(|title| title == "Convert to switch expression"),
        "enum switch misses C, got {titles:?}"
    );
}

#[test]
fn switch_to_expression_with_default_is_converted() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    static String name(int k) {
        String r;
        ¦switch (k) {
            case 1: r = "one"; break;
            case 2: r = "two"; break;
            default: r = "many"; break;
        }
        return r;
    }
}
"#,
        &[],
    );
    let result = case.apply("Convert to switch expression");
    assert_eq!(
        result["Main.java"],
        r#"public class Main {
    static String name(int k) {
        String r;
        r = switch (k) {
            case 1 -> "one";
            case 2 -> "two";
            default -> "many";
        };
        return r;
    }
}
"#
    );
}

// ===== Extract variable: conditionally or repeatedly evaluated expressions =====

fn extract_variable_titles(selected: &str) -> Vec<String> {
    let mut case = Case::new("Main.java", selected, &[]);
    case.titles()
}

fn offers_extract_variable(titles: &[String]) -> bool {
    titles
        .iter()
        .any(|title| title.starts_with("Extract to variable"))
}

/// JLS 15.23: the right operand of `&&` runs only if the left one is true.
#[test]
fn extract_variable_is_not_offered_for_the_right_operand_of_and() {
    let titles = extract_variable_titles(
        r#"public class Main {
    static void f(String s) {
        if (s != null && ⟦s.length()⟧ > 1) {
            System.out.println("long");
        }
    }
}
"#,
    );
    assert!(!offers_extract_variable(&titles), "got {titles:?}");
}

/// JLS 15.24: the right operand of `||` runs only if the left one is false.
#[test]
fn extract_variable_is_not_offered_for_the_right_operand_of_or() {
    let titles = extract_variable_titles(
        r#"public class Main {
    static void f(String s) {
        if (s == null || ⟦s.length()⟧ < 2) {
            System.out.println("short");
        }
    }
}
"#,
    );
    assert!(!offers_extract_variable(&titles), "got {titles:?}");
}

/// JLS 15.25: only one branch of `?:` runs.
#[test]
fn extract_variable_is_not_offered_inside_a_conditional_branch() {
    let titles = extract_variable_titles(
        r"public class Main {
    static int f(String s) {
        return s == null ? 0 : ⟦s.length()⟧;
    }
}
",
    );
    assert!(!offers_extract_variable(&titles), "got {titles:?}");
}

/// JLS 14.12: the condition of `while` runs before every iteration.
#[test]
fn extract_variable_is_not_offered_in_a_loop_condition() {
    let titles = extract_variable_titles(
        r"import java.util.*;
public class Main {
    static void f(Deque<Integer> q) {
        while (⟦q.size()⟧ > 0) {
            q.pop();
        }
    }
}
",
    );
    assert!(!offers_extract_variable(&titles), "got {titles:?}");
}

/// The body of an expression lambda is not a statement of the enclosing block,
/// and its parameters are not in scope there.
#[test]
fn extract_variable_is_not_offered_in_an_expression_lambda() {
    let titles = extract_variable_titles(
        r"import java.util.function.*;
public class Main {
    static Function<Integer, Integer> f(int k) {
        return x -> ⟦x * k⟧ + 1;
    }
}
",
    );
    assert!(!offers_extract_variable(&titles), "got {titles:?}");
}

/// The left operand always runs first, so hoisting it is safe.
#[test]
fn extract_variable_is_offered_for_the_left_operand_of_and() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static void f(String s, boolean flag) {
        if (⟦s.length()⟧ > 1 && flag) {
            System.out.println(1);
        }
    }
}
",
        &[],
    );
    let result = case.apply("Extract to variable");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    static void f(String s, boolean flag) {
        int length = s.length();
        if (length > 1 && flag) {
            System.out.println(1);
        }
    }
}
"
    );
}

// ===== Introduce constant / field / parameter =====

fn offers(titles: &[String], prefix: &str) -> bool {
    titles.iter().any(|title| title.starts_with(prefix))
}

/// JLS 15.29: only a constant expression can become a `static final`
/// initialised at class loading without changing the program.
#[test]
fn introduce_constant_is_not_offered_for_a_method_call() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int counter = 0;
    static int next() { return ++counter; }
    public static void main(String[] args) {
        int a = ⟦next() + next()⟧;
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Constant"), "got {titles:?}");
}

#[test]
fn introduce_constant_is_not_offered_for_a_statement() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    public static void main(String[] args) {
        ⟦for (int i = 0; i < 3; i++) { System.out.println(i); }⟧
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Constant"), "got {titles:?}");
}

#[test]
fn introduce_constant_is_not_offered_for_an_expression_using_a_local() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    static int f(String n) {
        return ⟦n.length()⟧;
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Constant"), "got {titles:?}");
}

#[test]
fn introduce_constant_declares_a_typed_static_final() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static double area(double r) {
        return ⟦3.14159 * 2⟧ * r;
    }
}
",
        &[],
    );
    let result = case.apply("Introduce Constant");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private static final double CONSTANT = 3.14159 * 2;

    static double area(double r) {
        return CONSTANT * r;
    }
}
"
    );
}

/// The assignment stays where the expression was, so it is evaluated exactly
/// when and as often as before; the field is `static` in a static method.
#[test]
fn introduce_field_has_the_expression_type_and_the_members_staticness() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    static int counter = 0;
    static int next() { return ++counter; }
    public static void main(String[] args) {
        int a = ⟦next() + next()⟧;
    }
}
",
        &[],
    );
    let result = case.apply("Introduce Field");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private static int field;

    static int counter = 0;
    static int next() { return ++counter; }
    public static void main(String[] args) {
        int a = (field = next() + next());
    }
}
"
    );
}

/// An expression whose type is not known is not given a guessed one.
#[test]
fn introduce_field_is_not_offered_when_the_type_is_unknown() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    public static void main(String[] args) {
        int a = ⟦Integer.parseInt("4")⟧;
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Field"), "got {titles:?}");
}

/// JLS 8.8.7.1: an instance field cannot be used in the arguments of an
/// explicit constructor invocation.
#[test]
fn introduce_field_is_not_offered_in_an_explicit_constructor_call() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    Main(List<String> xs) {}
    Main() {
        this(⟦new ArrayList<String>()⟧);
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Field"), "got {titles:?}");
}

/// The entry point's signature is not ours to change.
#[test]
fn introduce_parameter_is_not_offered_on_main() {
    let mut case = Case::new(
        "Main.java",
        r#"public class Main {
    public static void main(String[] args) {
        String s = ⟦"x" + 1⟧;
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Parameter"), "got {titles:?}");
}

#[test]
fn introduce_parameter_adds_a_typed_parameter_and_updates_private_callers() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    private int twice() {
        return ⟦21 * 2⟧;
    }
    int run() { return twice(); }
}
",
        &[],
    );
    let result = case.apply("Introduce Parameter");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    private int twice(int param) {
        return param;
    }
    int run() { return twice(21 * 2); }
}
"
    );
}

/// Callers elsewhere cannot be updated, so a called method keeps its signature.
#[test]
fn introduce_parameter_is_not_offered_for_a_method_with_callers_elsewhere() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    public int twice() {
        return ⟦21 * 2⟧;
    }
}
",
        &[(
            "Use.java",
            "class Use { int q() { return new Main().twice(); } }\n",
        )],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Introduce Parameter"), "got {titles:?}");
}

// ===== Extract method: the generated signature =====

/// JLS 8.4.1: a formal parameter keeps its declared type, including the array
/// dimensions, which the CST stores as separate sibling nodes.
#[test]
fn extract_method_keeps_array_types_of_parameters() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    public static void main(String[] args) {
        int[] arr = {1, 2, 3};
        List<String> names = new ArrayList<>(List.of(args));
        System.out.println(⟦arr.length + names.size()⟧);
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"import java.util.*;
public class Main {
    public static void main(String[] args) {
        int[] arr = {1, 2, 3};
        List<String> names = new ArrayList<>(List.of(args));
        System.out.println(extractedMethod(arr, names));
    }

    private static int extractedMethod(int[] arr, List<String> names) {
        return arr.length + names.size();
    }
}
"
    );
}

/// JLS 8.3: brackets after a declarator name belong to its type, so
/// `int grid[][]` is passed as `int[][]`.
#[test]
fn extract_method_keeps_array_types_of_bracket_after_name_locals() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    public static void main(String[] args) {
        int grid[][] = new int[2][3];
        System.out.println(⟦grid.length * grid[0].length⟧);
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"public class Main {
    public static void main(String[] args) {
        int grid[][] = new int[2][3];
        System.out.println(extractedMethod(grid));
    }

    private static int extractedMethod(int[][] grid) {
        return grid.length * grid[0].length;
    }
}
"
    );
}

/// JLS 11.2: a checked exception thrown by the selection must be caught or
/// declared by the new method, so the enclosing method's `throws` is copied.
#[test]
fn extract_method_declares_the_exceptions_of_the_enclosing_method() {
    let mut case = Case::new(
        "Main.java",
        r#"import java.io.*;
public class Main {
    static String first(BufferedReader br) throws IOException {
        ⟦String line = br.readLine();⟧
        return line;
    }
}
"#,
        &[],
    );
    let result = case.apply("Extract method");
    let text = &result["Main.java"];
    assert!(
        text.contains(
            "private static String extractedMethod(BufferedReader br) throws IOException {"
        ),
        "got {text}"
    );
}

/// With a catch clause around the selection the thrown types may be handled
/// there, and the extracted body would change which handler runs: not offered.
#[test]
fn extract_method_is_not_offered_inside_try_with_catch() {
    let mut case = Case::new(
        "Main.java",
        r#"import java.io.*;
public class Main {
    static int len(BufferedReader br) {
        try {
            ⟦String line = br.readLine();
            System.out.println(line);⟧
        } catch (IOException e) {
            return -1;
        }
        return 0;
    }
}
"#,
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Extract method"), "got {titles:?}");
}

/// JLS 8.4.4: the type variables a selection mentions must be declared by the
/// new method, with their bounds.
#[test]
fn extract_method_copies_the_type_parameters_it_mentions() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main {
    public static <T extends Comparable<T>> T max(List<T> xs) {
        T best = xs.get(0);
        ⟦for (T x : xs) { if (x.compareTo(best) > 0) best = x; }⟧
        return best;
    }
}
",
        &[],
    );
    let result = case.apply("Extract method");
    assert_eq!(
        result["Main.java"],
        r"import java.util.*;
public class Main {
    public static <T extends Comparable<T>> T max(List<T> xs) {
        T best = xs.get(0);
        best = extractedMethod(xs, best);
        return best;
    }

    private static <T extends Comparable<T>> T extractedMethod(List<T> xs, T best) {
        for (T x : xs) { if (x.compareTo(best) > 0) best = x; }
        return best;
    }
}
"
    );
}

/// The selection belongs to an anonymous class, whose body is not a type
/// declaration node: inserting the method into the outer class would hide the
/// anonymous class's fields, so nothing is offered.
#[test]
fn extract_method_is_not_offered_inside_an_anonymous_class() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main {
    interface Shape { double area(); }
    public static void main(String[] args) {
        Shape s = new Shape() {
            double r = 2;
            public double area() {
                ⟦double a = Math.PI * r * r;⟧
                return a;
            }
        };
        System.out.println(s.area() > 12);
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Extract method"), "got {titles:?}");
}

// ===== Implement / Override: generated signatures =====

/// JLS 8.4.6 and 8.4.4: a redeclaration keeps the `throws` clause the
/// delegation needs and the method's own type parameters.
#[test]
fn override_keeps_throws_and_method_type_parameters_of_a_workspace_class() {
    let mut case = Case::new(
        "Main.java",
        r"public class Main extends Base {
¦
}
",
        &[(
            "Base.java",
            r"public class Base {
    protected Object grab(int n) throws java.io.IOException { return null; }
    public <T extends Comparable<T>> T[] fill(T[] a) { return a; }
}
",
        )],
    );
    let result = case.apply("Override");
    assert_eq!(
        result["Main.java"],
        r"public class Main extends Base {


    @Override
    public <T extends Comparable<T>> T[] fill(T[] arg0) {
        return super.fill(arg0);
    }

    @Override
    public Object grab(int arg0) throws java.io.IOException {
        return super.grab(arg0);
    }
}
"
    );
}

#[test]
fn implement_keeps_throws_and_method_type_parameters_of_a_workspace_interface() {
    let mut case = Case::new(
        "Main.java",
        r"import java.io.*;
import java.util.*;
public class Main implements Reader {
¦
}
",
        &[(
            "Reader.java",
            r"import java.io.*;
import java.util.*;
public interface Reader {
    String read(int n) throws IOException;
    <T> List<T> pick(Collection<? extends T> c, Map<String, T> m);
}
",
        )],
    );
    let result = case.apply("Implement");
    assert_eq!(
        result["Main.java"],
        r#"import java.io.*;
import java.util.*;
public class Main implements Reader {


    @Override
    public <T> List<T> pick(Collection<? extends T> arg0, Map<java.lang.String, T> arg1) {
        throw new UnsupportedOperationException("Not implemented"); // TODO: return List<T>
    }

    @Override
    public String read(int arg0) throws IOException {
        throw new UnsupportedOperationException("Not implemented"); // TODO: return String
    }
}
"#
    );
}

#[test]
fn implement_resolves_signature_names_using_the_declaring_files_imports() {
    let mut case = Case::new(
        "Main.java",
        "import java.awt.List; class Main implements Reader {¦}",
        &[("Reader.java", "import java.io.*; import java.util.*; interface Reader { <T> List<T> read(Collection<T> values) throws IOException; }")],
    );
    let result = case.apply("Implement");
    let text = &result["Main.java"];
    assert!(text.contains("public <T> java.util.List<T> read(java.util.Collection<T> arg0) throws java.io.IOException"), "{text}");
}

/// A signature type the index cannot place would not compile, so the action
/// is withheld rather than generating it.
#[test]
fn implement_is_not_offered_when_a_nested_interface_signature_cannot_be_spelled() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
import java.io.*;
public class Main {
    interface Reader2 { String read(int n) throws IOException; <T> List<T> pick(Collection<? extends T> c, Map<String,T> m); }
    static class R2 implements Reader2 {
    ¦
    }
}
",
        &[],
    );
    let titles = case.titles();
    assert!(!offers(&titles, "Implement"), "got {titles:?}");
}

#[test]
fn override_of_jdk_methods_declares_throws_and_type_parameters() {
    let mut case = Case::new(
        "Main.java",
        r"import java.io.*;
public class Main extends FilterInputStream {
    Main(InputStream in) { super(in); }
    ¦
}
",
        &[],
    );
    let result = case.apply("Override");
    let text = &result["Main.java"];
    assert!(
        text.contains(
            "    public void close() throws java.io.IOException {\n        super.close();"
        ),
        "got {text}"
    );
    assert!(
        text.contains(
            "    public int read() throws java.io.IOException {\n        return super.read();"
        ),
        "got {text}"
    );
}

/// JLS 15.12.1: `Interface.super` names a direct superinterface only; a
/// default method inherited through the superclass is reached with `super`.
#[test]
fn override_reaches_inherited_default_methods_through_the_superclass() {
    let mut case = Case::new(
        "Main.java",
        r"import java.util.*;
public class Main extends ArrayList<String> {
    ¦
}
",
        &[],
    );
    let result = case.apply("Override");
    let text = &result["Main.java"];
    assert!(
        text.contains("        return super.stream();"),
        "got {text}"
    );
    assert!(!text.contains("Collection.super"), "got {text}");
    assert!(
        text.contains("public <T> T[] toArray(T[] arg0) {"),
        "got {text}"
    );
}
