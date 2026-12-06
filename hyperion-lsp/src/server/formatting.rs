// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use tower_lsp::lsp_types::{
    DocumentFormattingParams, DocumentRangeFormattingParams, Range, TextEdit, Url,
};
use tracing::{debug, warn};

use crate::server::Backend;

impl Backend {
    pub(crate) async fn handle_formatting(
        &self,
        params: DocumentFormattingParams,
    ) -> Option<Vec<TextEdit>> {
        // Cancellation checkpoint: Allow tower-lsp to abort this request if $/cancelRequest was sent
        tokio::task::yield_now().await;

        let uri = params.text_document.uri;
        debug!("Document formatting request for {}", uri);

        let (language_id, source_text) = if let Some(state) = self
            .documents
            .by_uri
            .get(uri.as_str())
            .filter(|state| !state.desynchronized)
        {
            (state.language_id.clone(), state.text.clone())
        } else {
            warn!("Formatting requested for unopened document: {}", uri);
            return None;
        };

        match format_document(&uri, &language_id, &source_text, None) {
            Ok(Some(edits)) => {
                debug!("Formatting successful, {} edits", edits.len());
                Some(edits)
            }
            Ok(None) => {
                debug!("Skipping formatting for non-Java document {}", uri);
                None
            }
            Err(e) => {
                warn!("Formatting failed: {}", e);
                None
            }
        }
    }

    pub(crate) fn handle_range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Option<Vec<TextEdit>> {
        let uri = params.text_document.uri;
        let range = params.range;
        debug!("Range formatting request for {} at {:?}", uri, range);

        let (language_id, source_text) = if let Some(state) = self
            .documents
            .by_uri
            .get(uri.as_str())
            .filter(|state| !state.desynchronized)
        {
            (state.language_id.clone(), state.text.clone())
        } else {
            warn!("Range formatting requested for unopened document: {}", uri);
            return None;
        };

        match format_document(&uri, &language_id, &source_text, Some(range)) {
            Ok(Some(edits)) => {
                debug!("Range formatting successful, {} edits", edits.len());
                Some(edits)
            }
            Ok(None) => {
                debug!("Skipping range formatting for non-Java document {}", uri);
                None
            }
            Err(e) => {
                warn!("Range formatting failed: {}", e);
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormattableLanguage {
    Java,
    Kotlin,
}

/// Formats Java and Kotlin documents natively, declining other languages.
///
/// The language ID supplied with `didOpen` is authoritative. Older or non-conforming clients
/// can leave it empty, in which case `.java`, `.kt`, or `.kts` extensions are accepted as a fallback.
fn format_document(
    uri: &Url,
    language_id: &str,
    source_text: &str,
    range: Option<Range>,
) -> Result<Option<Vec<TextEdit>>, String> {
    match detect_formattable_language(uri, language_id) {
        Some(FormattableLanguage::Java) => {
            crate::formatting::format_source(source_text, range).map(Some)
        }
        Some(FormattableLanguage::Kotlin) => {
            crate::formatting::format_kotlin_source(source_text, range).map(Some)
        }
        None => Ok(None),
    }
}

fn detect_formattable_language(uri: &Url, language_id: &str) -> Option<FormattableLanguage> {
    if !language_id.is_empty() {
        return match language_id {
            "java" => Some(FormattableLanguage::Java),
            "kotlin" => Some(FormattableLanguage::Kotlin),
            _ => None,
        };
    }

    match Path::new(uri.path()).extension().and_then(|e| e.to_str()) {
        Some("java") => Some(FormattableLanguage::Java),
        Some("kt" | "kts") => Some(FormattableLanguage::Kotlin),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::{Position, Range, Url};

    use super::format_document;

    #[test]
    fn kotlin_document_formatting_returns_native_edits() {
        let uri = Url::parse("file:///workspace/Example.kt").expect("valid URI");
        let source = "class Example{fun main()=println(\"hello\")}";

        let edits = format_document(&uri, "kotlin", source, None)
            .expect("Kotlin format request succeeds")
            .expect("Kotlin formatting produces edits");

        assert!(!edits.is_empty());
        assert!(
            edits[0]
                .new_text
                .contains("class Example {\n    fun main() = println(\"hello\")\n}"),
            "expected formatted Kotlin output, got:\n{}",
            edits[0].new_text
        );
    }

    #[test]
    fn java_document_formatting_still_returns_edits() {
        let uri = Url::parse("file:///workspace/Example.java").expect("valid URI");

        let edits = format_document(&uri, "java", "class Example{int value;}", None)
            .expect("Java format request succeeds");

        assert!(edits.is_some_and(|edits| !edits.is_empty()));
    }

    #[test]
    fn kotlin_range_formatting_formats_selected_statement() {
        let uri = Url::parse("file:///workspace/Example.kt").expect("valid URI");
        let source =
            "class Example {\n    fun a() {\n        val x=1+2\n    }\n    fun b(){val y=3+4}\n}\n";
        let range = Range {
            start: Position::new(2, 8),
            end: Position::new(2, 17),
        };

        let edits = format_document(&uri, "kotlin", source, Some(range))
            .expect("range format request succeeds")
            .expect("Kotlin range formatting produces edits");

        assert!(!edits.is_empty());
        assert!(
            edits[0].new_text.contains("1 + 2") || edits[0].new_text.contains("= 1 + 2"),
            "expected formatted Kotlin range edit, got: {edits:?}"
        );
    }

    #[test]
    fn unsupported_language_returns_no_edits() {
        let uri = Url::parse("file:///workspace/build.groovy").expect("valid URI");
        let edits = format_document(&uri, "groovy", "def x=1", None)
            .expect("unsupported language declines cleanly");
        assert!(edits.is_none());
    }

    #[test]
    fn missing_language_id_falls_back_to_java_and_kotlin_extensions() {
        let java_uri = Url::parse("file:///workspace/Example.java").expect("valid URI");
        let edits = format_document(&java_uri, "", "class Example{int value;}", None)
            .expect("Java extension fallback succeeds");
        assert!(edits.is_some_and(|edits| !edits.is_empty()));

        let kt_uri = Url::parse("file:///workspace/Example.kt").expect("valid URI");
        let kt_edits = format_document(&kt_uri, "", "class Example{val x=1+2}", None)
            .expect("Kotlin extension fallback succeeds");
        assert!(kt_edits.is_some_and(|edits| !edits.is_empty()));
    }

    #[test]
    fn language_id_overrides_java_extension() {
        let uri = Url::parse("file:///workspace/Example.java").expect("valid URI");

        let edits = format_document(&uri, "groovy", "class Example{int value;}", None)
            .expect("format request succeeds");

        assert!(edits.is_none(), "language ID must override the extension");
    }
}
