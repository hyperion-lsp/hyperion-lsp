// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;
use std::time::Duration;

use tower_lsp::lsp_types::{
    CodeLens, CodeLensParams, DocumentLink, DocumentLinkParams, ExecuteCommandParams, FoldingRange,
    FoldingRangeParams, MessageType, SelectionRange, SelectionRangeParams, SemanticTokens,
    SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensRangeResult,
    SemanticTokensResult, Url,
};
use tracing::{debug, warn};

use crate::commands::{parse_command, CommandAction, RUN_COMMAND, RUN_TEST_COMMAND};
use crate::run_config::discover_run_configs;
use crate::run_executor::{self, DEFAULT_TIMEOUT_MS};
use crate::server::Backend;

impl Backend {
    pub(crate) async fn handle_semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Option<SemanticTokensResult> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!("Semantic tokens request for {}", uri);

        let (file_id, source_text) = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (state.file_id, state.text.clone())
        } else {
            warn!("Semantic tokens requested for unopened document: {}", uri);
            return None;
        };

        match self
            .services
            .semantic_tokens
            .semantic_tokens(&txn, file_id, &source_text)
        {
            Ok(tokens) => {
                debug!("Generated {} semantic tokens", tokens.len());
                Some(SemanticTokensResult::Tokens(SemanticTokens {
                    result_id: None,
                    data: tokens,
                }))
            }
            Err(e) => {
                warn!("Semantic tokens error: {}", e);
                None
            }
        }
    }

    pub(crate) async fn handle_semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Option<SemanticTokensRangeResult> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!(
            "Semantic tokens range request for {} ({:?})",
            uri, params.range
        );

        let (file_id, source_text) = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (state.file_id, state.text.clone())
        } else {
            warn!(
                "Semantic tokens range requested for unopened document: {}",
                uri
            );
            return None;
        };

        match self.services.semantic_tokens.semantic_tokens_range(
            &txn,
            file_id,
            &source_text,
            params.range,
        ) {
            Ok(tokens) => {
                debug!("Generated {} range semantic tokens", tokens.len());
                Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
                    result_id: None,
                    data: tokens,
                }))
            }
            Err(e) => {
                warn!("Semantic tokens range error: {}", e);
                None
            }
        }
    }

    pub(crate) async fn handle_selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Option<Vec<SelectionRange>> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!(
            "Selection range request for {} ({} positions)",
            uri,
            params.positions.len()
        );

        let (file_id, source_text) = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (state.file_id, state.text.clone())
        } else {
            warn!("Selection range requested for unopened document: {}", uri);
            return None;
        };

        match self.services.selection_range.selection_ranges(
            &txn,
            file_id,
            &source_text,
            &params.positions,
        ) {
            Ok(ranges) => Some(ranges),
            Err(e) => {
                warn!("Selection range error: {}", e);
                None
            }
        }
    }

    pub(crate) async fn handle_folding_range(
        &self,
        params: FoldingRangeParams,
    ) -> Option<Vec<FoldingRange>> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!("Folding range request for {}", uri);

        let (file_id, source_text, _) = self.java_or_kotlin_document(&uri, "Folding ranges")?;

        match self
            .services
            .folding
            .folding_ranges(&txn, file_id, &source_text)
        {
            Ok(ranges) => {
                debug!("Generated {} folding ranges", ranges.len());
                Some(ranges)
            }
            Err(e) => {
                warn!("Folding range error: {}", e);
                None
            }
        }
    }

    pub(crate) async fn handle_document_link(
        &self,
        params: DocumentLinkParams,
    ) -> Option<Vec<DocumentLink>> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!("Document link request for {}", uri);

        let (file_id, source_text, _) = self.java_or_kotlin_document(&uri, "Document links")?;

        match self
            .services
            .document_links
            .document_links(&txn, file_id, &source_text)
        {
            Ok(links) => {
                debug!("Generated {} document links", links.len());
                Some(links)
            }
            Err(e) => {
                warn!("Document link error: {}", e);
                None
            }
        }
    }

    pub(crate) async fn handle_code_lens(&self, params: CodeLensParams) -> Option<Vec<CodeLens>> {
        let txn = self.workspace.host.read_interactive().await.ok()?;
        let uri = params.text_document.uri;
        debug!("Code lens request for {}", uri);

        let (file_id, source_text) = {
            let state = self.documents.by_uri.get(uri.as_str())?;
            if !matches!(
                state.language,
                hyperion_workspace::Language::Java
                    | hyperion_workspace::Language::Kotlin
                    | hyperion_workspace::Language::Groovy
            ) || state.desynchronized
            {
                return None;
            }
            (state.file_id, Arc::clone(&state.text))
        };
        let file_path = uri.to_file_path().ok();

        match self.services.code_lens.code_lens_for_file(
            &txn,
            file_id,
            &source_text,
            file_path.as_deref(),
        ) {
            Ok(mut lenses) => {
                debug!("Generated {} code lenses", lenses.len());
                // `CodeLensProvider` only knows about the parsed AST, not the
                // originating document. `hyperion.run` needs the source URI
                // when it comes back through `workspace/executeCommand`, so
                // add it here rather than plumbing it through the provider.
                for lens in &mut lenses {
                    if let Some(command) = &mut lens.command {
                        if command.command != RUN_COMMAND && command.command != RUN_TEST_COMMAND {
                            continue;
                        }
                        if let Some(first_arg) = command
                            .arguments
                            .get_or_insert_with(Vec::new)
                            .first_mut()
                            .and_then(|v| v.as_object_mut())
                        {
                            first_arg.insert(
                                "uri".to_string(),
                                serde_json::Value::String(uri.to_string()),
                            );
                        }
                    }
                }
                self.services.live_tests.annotate_lenses(&mut lenses);
                Some(lenses)
            }
            Err(e) => {
                warn!("Code lens error: {}", e);
                None
            }
        }
    }

    /// Re-read the Gradle/Maven model now (debounced with any pending refresh).
    pub(crate) fn reload_project(&self, reason: &str) {
        let Some(root) = self.workspace.root.read().clone() else {
            warn!("Project reload requested but no workspace root is set");
            return;
        };
        crate::server::schedule_build_system_refresh(
            self.background_tasks.build_refresh.clone(),
            root,
            self.client.clone(),
            self.invalidation_runtime(),
            Arc::clone(&self.services.source_providers),
            reason,
        );
    }

    pub(crate) async fn handle_execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Option<serde_json::Value> {
        let command = params.command.clone();
        let action = parse_command(&command, Some(&params.arguments));

        match action {
            Some(CommandAction::Run { class_name, uri }) => {
                self.run_main_class(class_name, uri).await;
            }
            Some(CommandAction::RunTest {
                class_name,
                method_name,
                uri,
            }) => {
                return self.run_test_target(class_name, method_name, uri).await;
            }
            Some(CommandAction::RunImpactedTests {
                uri,
                max_depth,
                max_files,
            }) => {
                return self
                    .run_impacted_tests_command(uri, max_depth, max_files)
                    .await;
            }
            Some(CommandAction::VerifyChange {
                uri,
                include_security,
                run_tests,
            }) => {
                return self
                    .verify_change_command(uri, include_security, run_tests)
                    .await;
            }
            Some(CommandAction::ShowImplementations { class_name }) => {
                let name = class_name.unwrap_or_else(|| "<unknown>".to_string());
                self.client
                    .show_message(
                        MessageType::WARNING,
                        format!(
                            "Cannot show implementations for '{name}': this legacy command is no \
                             longer advertised because the LSP has no portable show-locations \
                             command. Use Go to Implementation instead."
                        ),
                    )
                    .await;
            }
            Some(CommandAction::ReloadProject) => {
                // An explicit reload re-runs the build tool even when no build
                // file changed (a dependency may have been published since).
                crate::build_tool_classpath::request_rerun();
                self.reload_project("hyperion.reloadProject");
            }
            Some(CommandAction::ResolveLaunch {
                uri,
                position,
                target,
            }) => {
                return Some(
                    self.resolve_launch_command(uri, position, target.as_deref())
                        .await,
                );
            }
            Some(CommandAction::RunConfigurations) => {
                let root = self.workspace.root.read().clone();
                if let Some(root) = root {
                    let store = self.workspace.project_classpaths.clone();
                    // Reads run-configuration files and walks the project to
                    // find each main class's module: keep it off the async loop.
                    let configs = match tokio::task::spawn_blocking(move || {
                        let mut configs = discover_run_configs(&root);
                        for config in &mut configs {
                            crate::launch::enrich_application_config(config, &root, &store);
                        }
                        configs
                    })
                    .await
                    {
                        Ok(configs) => configs,
                        Err(error) => {
                            // A panic in the blocking task must not look like "no run configurations".
                            tracing::error!("run configuration discovery failed: {error}");
                            Vec::new()
                        }
                    };
                    debug!("Discovered {} run configurations", configs.len());
                    return Some(serde_json::Value::Array(configs));
                }
                warn!("RunConfigurations requested but no workspace root set");
            }
            Some(CommandAction::SafeDelete {
                uri,
                line,
                character,
                version,
            }) => {
                return self
                    .execute_safe_delete_command(uri, line, character, version)
                    .await;
            }
            Some(CommandAction::ChangeSignature {
                uri,
                line,
                character,
                payload,
            }) => {
                return self
                    .execute_change_signature_command(uri, line, character, payload)
                    .await;
            }
            None => {
                self.log_message(
                    MessageType::WARNING,
                    format!("Unknown executeCommand request: '{command}'"),
                )
                .await;
            }
        }

        None
    }

    /// `hyperion.resolveLaunch`: never fails the request; a file that has
    /// nothing to launch yields `null`.
    async fn resolve_launch_command(
        &self,
        uri: Option<String>,
        position: Option<(u32, u32)>,
        target: Option<&str>,
    ) -> serde_json::Value {
        let Some(path) = uri
            .as_deref()
            .and_then(|uri| Url::parse(uri).ok())
            .and_then(|uri| uri.to_file_path().ok())
        else {
            return serde_json::Value::Null;
        };
        let text = if let Some(state) = uri
            .as_deref()
            .and_then(|uri| self.documents.by_uri.get(uri))
        {
            (*state.text).clone()
        } else if let Ok(text) = hyperion_workspace::read_source_file(&path) {
            text
        } else {
            return serde_json::Value::Null;
        };
        let workspace_root = self
            .workspace
            .root
            .read()
            .clone()
            .or_else(|| path.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_default();
        let store = self.workspace.project_classpaths.clone();
        let target = crate::launch::LaunchTarget::parse(target);
        let position =
            position.map(|(line, character)| tower_lsp::lsp_types::Position { line, character });
        tokio::task::spawn_blocking(move || {
            crate::launch::resolve_launch(&crate::launch::LaunchRequest {
                path: &path,
                text: &text,
                position,
                target,
                workspace_root: &workspace_root,
                store: &store,
            })
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(serde_json::Value::Null)
    }

    /// Compiles `class_name`'s source (found via `uri`, the file the "▶ Run"
    /// lens was invoked from) with `javac` and executes its
    /// `main` in the in-process VM, streaming output to the client as
    /// `window/logMessage` lines plus a final `window/showMessage` summary.
    ///
    /// Runs `run_executor::compile_and_run` inside `spawn_blocking` with a
    /// hard wall-clock timeout: the VM has no cancellation hook,
    /// so on timeout the blocking-pool thread (and whatever it's doing --
    /// javac, or an infinite loop inside the VM) is simply abandoned rather
    /// than stopped. That only unblocks the LSP's async event loop; it does
    /// not reclaim the thread or the VM's in-progress work.
    async fn run_main_class(&self, class_name: Option<String>, uri: Option<String>) {
        let Some(class_name) = class_name else {
            self.client
                .show_message(MessageType::ERROR, "Cannot run: no class name provided.")
                .await;
            return;
        };
        let Some(uri) = uri else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    "Cannot run: no source file associated with this command.",
                )
                .await;
            return;
        };
        let Ok(parsed_uri) = Url::parse(&uri) else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot run: invalid URI '{uri}'"),
                )
                .await;
            return;
        };
        let Ok(file_path) = parsed_uri.to_file_path() else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot run: URI is not a local file: '{uri}'"),
                )
                .await;
            return;
        };

        // Prefer the client's in-memory buffer (unsaved edits) over disk.
        let source_text: String = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (*state.text).clone()
        } else {
            match hyperion_workspace::read_source_file(&file_path) {
                Ok(text) => text,
                Err(e) => {
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            format!("Cannot run: failed to read {}: {e}", file_path.display()),
                        )
                        .await;
                    return;
                }
            }
        };

        let workspace_root = self.workspace.root.read().clone();

        self.client
            .log_message(MessageType::INFO, format!("Running '{class_name}'..."))
            .await;

        let timeout = Duration::from_millis(DEFAULT_TIMEOUT_MS);
        let blocking_class_name = class_name.clone();
        let project_classpaths = self.workspace.project_classpaths.clone();
        let handle = tokio::task::spawn_blocking(move || {
            run_executor::compile_and_run_with_project_classpaths(
                &file_path,
                &source_text,
                &blocking_class_name,
                workspace_root.as_deref(),
                &project_classpaths,
            )
        });

        let outcome = match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(join_err)) => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        format!("Run '{class_name}' panicked: {join_err}"),
                    )
                    .await;
                return;
            }
            Err(_) => {
                self.client
                    .show_message(
                        MessageType::ERROR,
                        format!(
                            "Run '{class_name}' timed out after {DEFAULT_TIMEOUT_MS}ms and was \
                             abandoned (the VM has no cancellation hook, so the underlying \
                             thread keeps running in the background)."
                        ),
                    )
                    .await;
                return;
            }
        };

        for (typ, line) in outcome.log_lines {
            self.client.log_message(typ, line).await;
        }
        self.client
            .show_message(outcome.summary_type, outcome.summary)
            .await;
    }

    /// Compiles (or reuses fresh project outputs for) a JUnit / `kotlin.test`
    /// test class and runs either a single `@Test` method or all tests in the
    /// class directly inside Hyperion's in-process bytecode VM.
    async fn run_test_target(
        &self,
        class_name: Option<String>,
        method_name: Option<String>,
        uri: Option<String>,
    ) -> Option<serde_json::Value> {
        let Some(uri) = uri else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    "Cannot run tests: no source file associated with this command.",
                )
                .await;
            return None;
        };
        let Ok(parsed_uri) = Url::parse(&uri) else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot run tests: invalid URI '{uri}'"),
                )
                .await;
            return None;
        };
        let Ok(file_path) = parsed_uri.to_file_path() else {
            self.client
                .show_message(
                    MessageType::ERROR,
                    format!("Cannot run tests: URI is not a local file: '{uri}'"),
                )
                .await;
            return None;
        };

        let source_text: String = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (*state.text).clone()
        } else {
            match hyperion_workspace::read_source_file(&file_path) {
                Ok(text) => text,
                Err(e) => {
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            format!(
                                "Cannot run tests: failed to read {}: {e}",
                                file_path.display()
                            ),
                        )
                        .await;
                    return None;
                }
            }
        };

        let target_label = match (&class_name, &method_name) {
            (Some(c), Some(m)) => format!("{c}.{m}"),
            (Some(c), None) => c.clone(),
            (None, Some(m)) => m.clone(),
            (None, None) => file_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("tests")
                .to_string(),
        };

        let workspace_root = self.workspace.root.read().clone();
        self.client
            .log_message(
                MessageType::INFO,
                format!("Running tests '{target_label}'..."),
            )
            .await;

        let timeout = Duration::from_millis(DEFAULT_TIMEOUT_MS);
        let blocking_class = class_name.clone();
        let blocking_method = method_name.clone();
        let blocking_file_path = file_path.clone();
        let blocking_source_text = source_text.clone();
        let project_classpaths = self.workspace.project_classpaths.clone();
        let handle = tokio::task::spawn_blocking(move || {
            run_executor::compile_and_run_tests_with_project_classpaths(
                &blocking_file_path,
                &blocking_source_text,
                blocking_class.as_deref(),
                blocking_method.as_deref(),
                workspace_root.as_deref(),
                &project_classpaths,
            )
        });

        let outcome = match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(join_err)) => {
                let message = format!("Test run '{target_label}' panicked: {join_err}");
                self.client
                    .show_message(MessageType::ERROR, message.clone())
                    .await;
                return Some(serde_json::json!({
                    "className": class_name.unwrap_or_default(),
                    "total": 0,
                    "passed": 0,
                    "failed": 0,
                    "skipped": 0,
                    "summary": message,
                    "tests": [],
                }));
            }
            Err(_) => {
                let message = format!(
                    "Test run '{target_label}' timed out after {DEFAULT_TIMEOUT_MS}ms and \
                     was abandoned."
                );
                self.client
                    .show_message(MessageType::ERROR, message.clone())
                    .await;
                return Some(serde_json::json!({
                    "className": class_name.unwrap_or_default(),
                    "total": 0,
                    "passed": 0,
                    "failed": 0,
                    "skipped": 0,
                    "timedOut": true,
                    "summary": message,
                    "tests": [],
                }));
            }
        };

        let live_records = self.services.live_tests.record_outcome(
            Some(&uri),
            Some(&source_text),
            Some(&file_path),
            &outcome,
        );
        self.refresh_code_lenses_if_supported().await;

        let tests_json: Vec<serde_json::Value> = live_records
            .iter()
            .map(|r| {
                serde_json::json!({
                    "uri": r.uri,
                    "line": r.line,
                    "className": r.class_name,
                    "methodName": r.method_name,
                    "displayName": r.display_name,
                    "status": r.status,
                    "passed": r.passed,
                    "skipped": r.skipped,
                    "durationMs": r.duration_ms,
                    "failureClass": r.failure_class,
                    "failureMessage": r.failure_message,
                    "stackTrace": r.stack_trace,
                    "stdout": r.stdout,
                    "stderr": r.stderr,
                })
            })
            .collect();
        let envelope = serde_json::json!({
            "uri": uri,
            "className": outcome.class_name,
            "total": outcome.total,
            "passed": outcome.passed,
            "failed": outcome.failed,
            "skipped": outcome.skipped,
            "summary": outcome.summary,
            "tests": tests_json,
        });

        for (typ, line) in outcome.log_lines {
            self.client.log_message(typ, line).await;
        }
        self.client
            .show_message(outcome.summary_type, outcome.summary)
            .await;

        Some(envelope)
    }

    pub(crate) async fn refresh_code_lenses_if_supported(&self) {
        if self
            .client_supports_code_lens_refresh
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let _ = self.client.code_lens_refresh().await;
        }
    }

    /// Access the live test cache (used by both LSP CodeLens badges and MCP tools).
    pub const fn live_tests(&self) -> &Arc<crate::live_test::LiveTestCache> {
        &self.services.live_tests
    }

    fn collect_open_buffers(&self) -> std::collections::HashMap<std::path::PathBuf, String> {
        let mut map = std::collections::HashMap::new();
        for entry in self.documents.by_uri.iter() {
            if let Ok(url) = Url::parse(entry.key()) {
                if let Ok(path) = url.to_file_path() {
                    let norm = path.canonicalize().unwrap_or(path);
                    map.insert(norm, (*entry.value().text).clone());
                }
            }
        }
        map
    }

    /// `hyperion.runImpactedTests`: discover tests impacted by editing `uri`
    /// via reverse-usage traversal and execute them in-process in Hyperion's VM.
    async fn run_impacted_tests_command(
        &self,
        uri: Option<String>,
        max_depth: Option<u32>,
        max_files: Option<u32>,
    ) -> Option<serde_json::Value> {
        let Some(uri) = uri else {
            return Some(serde_json::json!({
                "error": "No URI provided for hyperion.runImpactedTests",
                "total": 0,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "tests": [],
            }));
        };
        let Ok(parsed_uri) = Url::parse(&uri) else {
            return Some(serde_json::json!({
                "error": format!("Invalid URI '{uri}'"),
                "total": 0,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "tests": [],
            }));
        };
        let Ok(file_path) = parsed_uri.to_file_path() else {
            return Some(serde_json::json!({
                "error": format!("URI is not a local file: '{uri}'"),
                "total": 0,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "tests": [],
            }));
        };

        let source_text: String = if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
            (*state.text).clone()
        } else {
            match hyperion_workspace::read_source_file(&file_path) {
                Ok(text) => text,
                Err(e) => {
                    return Some(serde_json::json!({
                        "error": format!("Failed to read {}: {e}", file_path.display()),
                        "total": 0,
                        "passed": 0,
                        "failed": 0,
                        "skipped": 0,
                        "tests": [],
                    }));
                }
            }
        };

        let index = Arc::clone(&self.workspace.index);
        let cache = Arc::clone(&self.services.live_tests);
        let workspace_root = self.workspace.root.read().clone();
        let project_classpaths = self.workspace.project_classpaths.clone();
        let open_buffers = self.collect_open_buffers();
        let depth = max_depth.map_or(crate::live_test::DEFAULT_IMPACT_MAX_DEPTH, |d| d as usize);
        let files = max_files.map_or(crate::live_test::DEFAULT_IMPACT_MAX_FILES, |f| f as usize);

        let timeout = Duration::from_millis(DEFAULT_TIMEOUT_MS);
        let handle = tokio::task::spawn_blocking(move || {
            crate::live_test::run_impacted_tests(
                &index,
                &cache,
                &file_path,
                &source_text,
                workspace_root.as_deref(),
                &project_classpaths,
                &open_buffers,
                depth,
                files,
            )
        });

        let report = match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(report)) => report,
            Ok(Err(join_err)) => {
                return Some(serde_json::json!({
                    "error": format!("Impacted test run panicked: {join_err}"),
                    "total": 0,
                    "passed": 0,
                    "failed": 0,
                    "skipped": 0,
                    "tests": [],
                }));
            }
            Err(_) => {
                return Some(serde_json::json!({
                    "error": format!("Impacted test run timed out after {DEFAULT_TIMEOUT_MS}ms"),
                    "timedOut": true,
                    "total": 0,
                    "passed": 0,
                    "failed": 0,
                    "skipped": 0,
                    "tests": [],
                }));
            }
        };

        self.refresh_code_lenses_if_supported().await;
        Some(report.to_json())
    }

    /// `hyperion.verifyChange`: atomic proof-carrying verification combining
    /// instant diagnostics, impacted in-process VM tests, and security findings.
    async fn verify_change_command(
        &self,
        uri: Option<String>,
        include_security: bool,
        run_tests: bool,
    ) -> Option<serde_json::Value> {
        let started = std::time::Instant::now();
        let Some(uri) = uri else {
            return Some(serde_json::json!({
                "verified": false,
                "error": "No URI provided for hyperion.verifyChange",
            }));
        };
        let Ok(parsed_uri) = Url::parse(&uri) else {
            return Some(serde_json::json!({
                "verified": false,
                "error": format!("Invalid URI '{uri}'"),
            }));
        };
        let Ok(file_path) = parsed_uri.to_file_path() else {
            return Some(serde_json::json!({
                "verified": false,
                "error": format!("URI is not a local file: '{uri}'"),
            }));
        };

        let (file_id, source_text, language_id) =
            if let Some(state) = self.documents.by_uri.get(uri.as_str()) {
                (
                    state.file_id,
                    (*state.text).clone(),
                    state.language_id.clone(),
                )
            } else {
                let Ok(text) = hyperion_workspace::read_source_file(&file_path) else {
                    return Some(serde_json::json!({
                        "verified": false,
                        "error": format!("Failed to read {}", file_path.display()),
                    }));
                };
                let lang = match file_path.extension().and_then(|e| e.to_str()) {
                    Some(e) if e.eq_ignore_ascii_case("kt") || e.eq_ignore_ascii_case("kts") => {
                        "kotlin"
                    }
                    Some(e) if e.eq_ignore_ascii_case("groovy") => "groovy",
                    Some(e) if e.eq_ignore_ascii_case("scala") => "scala",
                    _ => "java",
                };
                let Some(fid) = self
                    .workspace
                    .index
                    .get_file_id(&file_path)
                    .or_else(|| self.documents.file_ids.get_or_create_from_uri(&parsed_uri))
                else {
                    return Some(serde_json::json!({
                        "verified": false,
                        "error": format!("Could not resolve FileId for {}", file_path.display()),
                    }));
                };
                (fid, text, lang.to_string())
            };

        let mut diag_options = self.diagnostic_options();
        diag_options.run_security = include_security;
        let workspace_ready = self
            .workspace
            .ready
            .load(std::sync::atomic::Ordering::Relaxed);
        let diagnostics = crate::diagnostic_engine::collect_diagnostics_for_file(
            file_id,
            &language_id,
            &source_text,
            self.semantic_host(),
            include_security.then(|| self.security_provider()),
            workspace_ready,
            diag_options,
        )
        .await;

        let mut errors = 0usize;
        let mut warnings = 0usize;
        let mut security_findings = 0usize;
        let mut diagnostic_items = Vec::with_capacity(diagnostics.len());
        for d in &diagnostics {
            let sev = d
                .severity
                .unwrap_or(tower_lsp::lsp_types::DiagnosticSeverity::ERROR);
            if sev == tower_lsp::lsp_types::DiagnosticSeverity::ERROR {
                errors += 1;
            } else if sev == tower_lsp::lsp_types::DiagnosticSeverity::WARNING {
                warnings += 1;
            }
            if d.source
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().contains("security"))
            {
                security_findings += 1;
            }
            diagnostic_items.push(serde_json::json!({
                "line": d.range.start.line + 1,
                "column": d.range.start.character + 1,
                "severity": match sev {
                    tower_lsp::lsp_types::DiagnosticSeverity::ERROR => "error",
                    tower_lsp::lsp_types::DiagnosticSeverity::WARNING => "warning",
                    tower_lsp::lsp_types::DiagnosticSeverity::INFORMATION => "info",
                    _ => "hint",
                },
                "source": d.source,
                "message": d.message,
            }));
        }

        let test_report = if run_tests {
            self.run_impacted_tests_command(Some(uri.clone()), None, None)
                .await
        } else {
            None
        };

        let tests_total = test_report
            .as_ref()
            .and_then(|v| v.get("total"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tests_passed = test_report
            .as_ref()
            .and_then(|v| v.get("passed"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tests_failed = test_report
            .as_ref()
            .and_then(|v| v.get("failed"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tests_needs_jvm = test_report
            .as_ref()
            .and_then(|v| v.get("needsJvm"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);

        let verified = errors == 0 && tests_failed == 0 && security_findings == 0;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let proof_badge = if verified {
            if tests_total == 0 && tests_needs_jvm > 0 {
                format!(
                    "✓ Verified (static) · 0 errors · {tests_needs_jvm} impacted test(s) need JVM · 0 security ({elapsed_ms}ms)"
                )
            } else if tests_needs_jvm > 0 {
                format!(
                    "✓ Verified · 0 errors · {tests_passed}/{tests_total} tests ({tests_needs_jvm} need JVM) · 0 security ({elapsed_ms}ms)"
                )
            } else {
                format!(
                    "✓ Verified · 0 errors · {tests_passed}/{tests_total} tests · 0 security ({elapsed_ms}ms)"
                )
            }
        } else {
            format!(
                "✗ Failed · {errors} error(s) · {tests_failed} test failure(s) · {security_findings} security ({elapsed_ms}ms)"
            )
        };

        Some(serde_json::json!({
            "uri": uri,
            "verified": verified,
            "proofBadge": proof_badge,
            "elapsedMs": elapsed_ms,
            "diagnostics": {
                "errors": errors,
                "warnings": warnings,
                "total": diagnostics.len(),
                "items": diagnostic_items,
            },
            "security": {
                "enabled": include_security,
                "findings": security_findings,
            },
            "tests": test_report,
        }))
    }
}
