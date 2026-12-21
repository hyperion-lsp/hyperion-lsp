// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Rename completeness does not depend on the `src/main/java` convention: a
//! project whose packages sit directly under the workspace folder is indexed by
//! the workspace scan, and rename of its symbols works once that scan is done.

use super::refactor_harness::{Harness, INDEX_READINESS_TIMEOUT};
use tower_lsp::lsp_types::{
    DocumentChanges, OneOf, RenameParams, TextDocumentIdentifier, TextDocumentPositionParams,
    WorkDoneProgressParams,
};
use tower_lsp::LanguageServer;

const COUNTER: &str = "package a;\n\
public class Counter {\n\
    public int count;\n\
    public int bump() { return ++count; }\n\
}\n";

const PROBE: &str = "package probe;\npublic class Probe { public int marker; }\n";

const USE: &str = "package b;\n\
import a.Counter;\n\
class Use {\n\
    int read(Counter c) { return c.count; }\n\
}\n";

#[tokio::test(flavor = "multi_thread")]
async fn field_rename_works_when_sources_are_not_under_a_conventional_root() {
    let h = Harness::start_in_layout(
        "",
        &[
            ("a/Counter.java", COUNTER),
            ("b/Use.java", USE),
            ("src/main/java/probe/Probe.java", PROBE),
        ],
        &["create", "rename", "delete"],
    )
    .await;
    h.open("a/Counter.java").await;
    h.open("b/Use.java").await;

    // The index is built in the background. A field of the conventional-layout
    // probe file renames only once every index component is complete, so once
    // that works the flat-layout rename below has nothing left to wait for.
    let probe_uri = h.open("src/main/java/probe/Probe.java").await;
    let probe = RenameParams {
        text_document_position: TextDocumentPositionParams::new(
            TextDocumentIdentifier::new(probe_uri),
            h.position_of("src/main/java/probe/Probe.java", "marker;", 0),
        ),
        new_name: "flag".to_string(),
        work_done_progress_params: WorkDoneProgressParams::default(),
    };
    let deadline = tokio::time::Instant::now() + INDEX_READINESS_TIMEOUT;
    loop {
        match h.backend.rename(probe.clone()).await {
            Ok(Some(_)) => break,
            result if tokio::time::Instant::now() < deadline => {
                let _ = result;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => panic!("the workspace never became ready: {result:?}"),
        }
    }

    // From here on the index is complete, so rename has to answer, not wait.
    // The scan that finished first may still be publishing, hence a short grace.
    let params = RenameParams {
        text_document_position: TextDocumentPositionParams::new(
            TextDocumentIdentifier::new(h.uri("a/Counter.java")),
            h.position_of("a/Counter.java", "count;", 0),
        ),
        new_name: "total".to_string(),
        work_done_progress_params: WorkDoneProgressParams::default(),
    };
    let grace = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let edit = loop {
        match h.backend.rename(params.clone()).await {
            Ok(Some(edit)) => break edit,
            result if tokio::time::Instant::now() < grace => {
                let _ = result;
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            result => panic!("rename of a flat-layout field did not succeed: {result:?}"),
        }
    };

    let Some(DocumentChanges::Edits(changes)) = edit.document_changes else {
        panic!("expected versioned document changes: {edit:?}");
    };
    let mut edited: Vec<(String, u32, u32)> = changes
        .iter()
        .flat_map(|document| {
            let file = document.text_document.uri.path().to_string();
            document.edits.iter().map(move |edit| {
                let edit = match edit {
                    OneOf::Left(edit) => edit,
                    OneOf::Right(edit) => &edit.text_edit,
                };
                assert_eq!(edit.new_text, "total");
                (
                    file.rsplit('/').next().unwrap().to_string(),
                    edit.range.start.line,
                    edit.range.start.character,
                )
            })
        })
        .collect();
    edited.sort();
    assert_eq!(
        edited,
        vec![
            ("Counter.java".to_string(), 2, 11),
            ("Counter.java".to_string(), 3, 29),
            ("Use.java".to_string(), 3, 31),
        ]
    );
}
