// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Live workspace session backing the Hyperion MCP server.
//!
//! `McpSession` hosts an in-process `Backend` (the exact same incremental
//! semantic database, workspace index, JDK/Gradle/Maven indexers, and live file
//! watcher used by the LSP server). Documents queried by MCP tools are synced
//! against disk before each request so edits made by an AI agent's own file
//! tools are reflected immediately without waiting for file-watcher debounce.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use hyperion_semantics::db::FileId;
use hyperion_workspace::Language;
use serde::Serialize;
use tokio::task::JoinHandle;
use tower_lsp::lsp_types::{
    ClientCapabilities, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DocumentChangeOperation, DocumentChanges, InitializeParams,
    InitializeResult, InitializedParams, OneOf, ResourceOp, ResourceOperationKind,
    TextDocumentContentChangeEvent, TextDocumentEdit, TextDocumentIdentifier, TextDocumentItem,
    TextEdit, Url, VersionedTextDocumentIdentifier, WorkspaceClientCapabilities, WorkspaceEdit,
    WorkspaceEditClientCapabilities, WorkspaceFolder,
};
use tower_lsp::{LanguageServer, LspService};
use tracing::debug;

use crate::position_utils::position_to_offset;
use crate::server::Backend;

/// Configuration for the MCP server session.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Explicit workspace root (CLI `--root`). Falls back to MCP client root or cwd.
    pub root: Option<PathBuf>,
    /// Allow invoking Gradle/Maven directly to resolve project classpaths.
    pub build_tool_classpath: bool,
    /// Upper bound for waiting on initial workspace indexing in tool calls.
    pub index_wait_timeout: Duration,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            root: None,
            build_tool_classpath: false,
            index_wait_timeout: Duration::from_secs(60),
        }
    }
}

/// Snapshot of a synced file ready for LSP provider dispatch.
#[derive(Debug, Clone)]
pub struct SyncedDocument {
    pub path: PathBuf,
    pub uri: Url,
    pub file_id: FileId,
    pub text: std::sync::Arc<String>,
    pub language: Language,
}

/// Summary of disk edits applied from a `WorkspaceEdit`.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedEditSummary {
    pub files_modified: Vec<String>,
    pub files_renamed: Vec<RenamedFileSummary>,
    pub files_created: Vec<String>,
    pub files_deleted: Vec<String>,
    pub total_text_edits: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenamedFileSummary {
    pub from: String,
    pub to: String,
}

struct ClientCapture;

#[tower_lsp::async_trait]
impl LanguageServer for ClientCapture {
    async fn initialize(
        &self,
        _: InitializeParams,
    ) -> tower_lsp::jsonrpc::Result<InitializeResult> {
        Ok(InitializeResult::default())
    }

    async fn shutdown(&self) -> tower_lsp::jsonrpc::Result<()> {
        Ok(())
    }
}

fn create_in_process_backend() -> (Backend, JoinHandle<()>) {
    let mut captured_client = None;
    let (_service, mut socket) = LspService::new(|client| {
        captured_client = Some(client);
        ClientCapture
    });
    let client = captured_client.expect("LspService::new invokes init closure");
    let backend = Backend::new(client);
    let socket_drain =
        tokio::spawn(async move { while let Some(_request) = socket.next().await {} });
    (backend, socket_drain)
}

struct LiveBackend {
    backend: Backend,
    socket_drain: JoinHandle<()>,
    root: PathBuf,
    /// Files opened into `Backend` by this MCP session, mapped to their LSP version.
    opened_docs: HashMap<PathBuf, i32>,
}

/// Stateful MCP session owning one live in-process Hyperion `Backend` and an
/// optional headless live JVM debug session.
pub struct McpSession {
    config: McpConfig,
    live: Option<LiveBackend>,
    pub debug: crate::mcp::debug::McpDebugManager,
}

impl McpSession {
    #[must_use]
    pub const fn new(config: McpConfig) -> Self {
        Self {
            config,
            live: None,
            debug: crate::mcp::debug::McpDebugManager::new(),
        }
    }

    /// Start the in-process `Backend` for the workspace if not already running.
    ///
    /// Workspace indexing, JDK indexing, Gradle/Maven resolution, and file
    /// watching all kick off asynchronously in the background, so this method
    /// returns promptly during the MCP `initialize` handshake.
    pub async fn ensure_started(&mut self, client_root_hint: Option<PathBuf>) -> Result<()> {
        if self.live.is_some() {
            return Ok(());
        }

        let raw_root = self
            .config
            .root
            .clone()
            .or(client_root_hint)
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| anyhow!("unable to determine workspace root"))?;

        let root = raw_root.canonicalize().unwrap_or_else(|_| raw_root.clone());

        let (backend, socket_drain) = create_in_process_backend();

        let root_uri = Url::from_file_path(&root)
            .map_err(|()| anyhow!("invalid workspace root path: {}", root.display()))?;
        let folder_name = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_string();

        let initialization_options = if self.config.build_tool_classpath {
            Some(serde_json::json!({
                "buildToolClasspath": true
            }))
        } else {
            None
        };

        #[allow(deprecated)]
        let init_params = InitializeParams {
            root_uri: Some(root_uri.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: folder_name,
            }]),
            initialization_options,
            capabilities: ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    apply_edit: Some(true),
                    workspace_edit: Some(WorkspaceEditClientCapabilities {
                        document_changes: Some(true),
                        resource_operations: Some(vec![
                            ResourceOperationKind::Create,
                            ResourceOperationKind::Rename,
                            ResourceOperationKind::Delete,
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        backend
            .initialize(init_params)
            .await
            .map_err(|err| anyhow!("failed to initialize Hyperion backend: {err}"))?;
        backend.initialized(InitializedParams {}).await;

        let effective_root = backend
            .workspace_root_path()
            .unwrap_or_else(|| root.clone());

        debug!(
            "MCP session started for workspace {}",
            effective_root.display()
        );

        self.live = Some(LiveBackend {
            backend,
            socket_drain,
            root: effective_root,
            opened_docs: HashMap::new(),
        });
        Ok(())
    }

    pub fn backend(&self) -> Result<&Backend> {
        self.live
            .as_ref()
            .map(|live| &live.backend)
            .ok_or_else(|| anyhow!("MCP session has not been initialized"))
    }

    pub fn workspace_root(&self) -> Result<&Path> {
        self.live
            .as_ref()
            .map(|live| live.root.as_path())
            .ok_or_else(|| anyhow!("MCP session has not been initialized"))
    }

    /// Wait for initial workspace source indexing (and optionally JDK/build
    /// library loading) to settle, bounded by `config.index_wait_timeout`.
    pub async fn wait_ready(&self, require_libraries: bool) -> Result<bool> {
        let backend = self.backend()?;
        let deadline = Instant::now() + self.config.index_wait_timeout;

        while !backend.is_workspace_ready() {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        if require_libraries && !backend.are_startup_libraries_settled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let _ =
                    tokio::time::timeout(remaining, backend.wait_startup_libraries_settled()).await;
            }
        }

        Ok(backend.is_workspace_ready()
            && (!require_libraries || backend.are_startup_libraries_settled()))
    }

    /// Briefly wait for destructive-refactoring readiness (including pending
    /// dependent-invalidation after a `didOpen`/`didChange`).
    pub async fn wait_refactoring_ready(&self) -> Result<bool> {
        let backend = self.backend()?;
        let deadline = Instant::now() + self.config.index_wait_timeout;
        while !backend.is_destructive_refactoring_ready() {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok(true)
    }

    /// Resolve a user-supplied file or directory path relative to the workspace root.
    pub fn resolve_path(&self, raw: &str) -> Result<PathBuf> {
        let root = self.workspace_root()?;
        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root.join(candidate)
        };
        if joined.exists() {
            joined
                .canonicalize()
                .with_context(|| format!("failed to canonicalize {}", joined.display()))
        } else {
            Ok(joined)
        }
    }

    /// Format a path relative to the workspace root when it lives inside it.
    #[must_use]
    pub fn relativize(&self, path: &Path) -> String {
        if let Ok(root) = self.workspace_root() {
            if let Ok(rel) = path.strip_prefix(root) {
                return rel.display().to_string();
            }
            if let Ok(canon) = path.canonicalize() {
                if let Ok(rel) = canon.strip_prefix(root) {
                    return rel.display().to_string();
                }
            }
        }
        path.display().to_string()
    }

    /// Reconcile every document previously opened by this MCP session against
    /// its current contents on disk.
    ///
    /// Because open LSP documents are marked `editor_owned`, the background
    /// file watcher intentionally does not overwrite them. Refreshing tracked
    /// docs before tool execution ensures edits made by an AI agent directly
    /// on disk are always visible to Hyperion.
    pub async fn refresh_tracked_documents(&mut self) -> Result<()> {
        let paths: Vec<PathBuf> = self
            .live
            .as_ref()
            .map(|live| live.opened_docs.keys().cloned().collect())
            .unwrap_or_default();

        for path in paths {
            if !path.exists() {
                self.close_tracked_document(&path).await?;
                continue;
            }
            let Ok(disk_text) = hyperion_workspace::read_source_file(&path) else {
                continue;
            };
            let uri = Url::from_file_path(&path)
                .map_err(|()| anyhow!("invalid file path: {}", path.display()))?;
            let needs_change = self
                .backend()?
                .open_document_snapshot(&uri)
                .is_some_and(|(_, current_text, _, _)| current_text.as_str() != disk_text.as_str());
            if needs_change {
                self.update_tracked_document(&path, &uri, disk_text).await?;
            }
        }
        Ok(())
    }

    /// Ensure `path` is open in `Backend` and its buffer matches disk exactly.
    pub async fn ensure_document_synced(&mut self, path: &Path) -> Result<SyncedDocument> {
        self.refresh_tracked_documents().await?;

        let canonical = path
            .canonicalize()
            .with_context(|| format!("file not found: {}", path.display()))?;
        let language = Language::from_path(&canonical).ok_or_else(|| {
            anyhow!(
                "unsupported source file extension for {}",
                canonical.display()
            )
        })?;
        let disk_text = hyperion_workspace::read_source_file(&canonical)
            .with_context(|| format!("failed to read {}", canonical.display()))?;
        let uri = Url::from_file_path(&canonical)
            .map_err(|()| anyhow!("invalid file path: {}", canonical.display()))?;

        let existing = self.backend()?.open_document_snapshot(&uri);
        match existing {
            Some((file_id, current_text, _, current_lang))
                if current_text.as_str() == disk_text.as_str() =>
            {
                return Ok(SyncedDocument {
                    path: canonical,
                    uri,
                    file_id,
                    text: current_text,
                    language: current_lang,
                });
            }
            Some(_) => {
                self.update_tracked_document(&canonical, &uri, disk_text)
                    .await?;
            }
            None => {
                self.open_tracked_document(&canonical, &uri, language, disk_text)
                    .await?;
            }
        }

        let (file_id, text, _, lang) = self
            .backend()?
            .open_document_snapshot(&uri)
            .ok_or_else(|| anyhow!("failed to open document {}", canonical.display()))?;
        Ok(SyncedDocument {
            path: canonical,
            uri,
            file_id,
            text,
            language: lang,
        })
    }

    async fn open_tracked_document(
        &mut self,
        path: &Path,
        uri: &Url,
        language: Language,
        text: String,
    ) -> Result<()> {
        let language_id = language_id_for(language).to_string();
        let version = 1;
        {
            let live = self
                .live
                .as_mut()
                .ok_or_else(|| anyhow!("MCP session has not been initialized"))?;
            live.backend
                .did_open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: uri.clone(),
                        language_id,
                        version,
                        text,
                    },
                })
                .await;
            live.opened_docs.insert(path.to_path_buf(), version);
        }
        Ok(())
    }

    async fn update_tracked_document(
        &mut self,
        path: &Path,
        uri: &Url,
        new_text: String,
    ) -> Result<()> {
        let live = self
            .live
            .as_mut()
            .ok_or_else(|| anyhow!("MCP session has not been initialized"))?;
        let next_version = live
            .opened_docs
            .get(path)
            .copied()
            .or_else(|| {
                live.backend
                    .open_document_snapshot(uri)
                    .map(|(_, _, v, _)| v)
            })
            .unwrap_or(1)
            .saturating_add(1);

        live.backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: next_version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: new_text,
                }],
            })
            .await;
        live.opened_docs.insert(path.to_path_buf(), next_version);
        Ok(())
    }

    async fn close_tracked_document(&mut self, path: &Path) -> Result<()> {
        let live = self
            .live
            .as_mut()
            .ok_or_else(|| anyhow!("MCP session has not been initialized"))?;
        live.opened_docs.remove(path);
        if let Ok(uri) = Url::from_file_path(path) {
            live.backend
                .did_close(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri },
                })
                .await;
        }
        Ok(())
    }

    /// Apply a `WorkspaceEdit` to disk and immediately re-sync affected files
    /// into the live `Backend`.
    pub async fn apply_workspace_edit(
        &mut self,
        edit: &WorkspaceEdit,
    ) -> Result<AppliedEditSummary> {
        let mut files_modified = Vec::new();
        let mut files_renamed = Vec::new();
        let mut files_created = Vec::new();
        let mut files_deleted = Vec::new();
        let mut total_text_edits = 0usize;
        let mut paths_to_resync: Vec<PathBuf> = Vec::new();
        let mut paths_to_close: Vec<PathBuf> = Vec::new();

        if let Some(doc_changes) = &edit.document_changes {
            match doc_changes {
                DocumentChanges::Edits(edits) => {
                    for doc_edit in edits {
                        let (path, count) = apply_text_document_edit(doc_edit)?;
                        total_text_edits += count;
                        files_modified.push(self.relativize(&path));
                        paths_to_resync.push(path);
                    }
                }
                DocumentChanges::Operations(ops) => {
                    for op in ops {
                        match op {
                            DocumentChangeOperation::Edit(doc_edit) => {
                                let (path, count) = apply_text_document_edit(doc_edit)?;
                                total_text_edits += count;
                                files_modified.push(self.relativize(&path));
                                paths_to_resync.push(path);
                            }
                            DocumentChangeOperation::Op(resource_op) => match resource_op {
                                ResourceOp::Create(create) => {
                                    let path = uri_to_path(&create.uri)?;
                                    let overwrite = create
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.overwrite)
                                        .unwrap_or(false);
                                    let ignore_if_exists = create
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.ignore_if_exists)
                                        .unwrap_or(false);
                                    if path.exists() && !overwrite {
                                        if !ignore_if_exists {
                                            bail!("file already exists: {}", path.display());
                                        }
                                    } else {
                                        if let Some(parent) = path.parent() {
                                            std::fs::create_dir_all(parent)?;
                                        }
                                        std::fs::write(&path, "")?;
                                        files_created.push(self.relativize(&path));
                                        paths_to_resync.push(path);
                                    }
                                }
                                ResourceOp::Rename(rename) => {
                                    let old_path = uri_to_path(&rename.old_uri)?;
                                    let new_path = uri_to_path(&rename.new_uri)?;
                                    let overwrite = rename
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.overwrite)
                                        .unwrap_or(false);
                                    let ignore_if_exists = rename
                                        .options
                                        .as_ref()
                                        .and_then(|o| o.ignore_if_exists)
                                        .unwrap_or(false);
                                    if new_path.exists() && !overwrite {
                                        if !ignore_if_exists {
                                            bail!(
                                                "rename destination already exists: {}",
                                                new_path.display()
                                            );
                                        }
                                    } else {
                                        if let Some(parent) = new_path.parent() {
                                            std::fs::create_dir_all(parent)?;
                                        }
                                        std::fs::rename(&old_path, &new_path).with_context(
                                            || {
                                                format!(
                                                    "failed to rename {} to {}",
                                                    old_path.display(),
                                                    new_path.display()
                                                )
                                            },
                                        )?;
                                        files_renamed.push(RenamedFileSummary {
                                            from: self.relativize(&old_path),
                                            to: self.relativize(&new_path),
                                        });
                                        paths_to_close.push(old_path);
                                        paths_to_resync.push(new_path);
                                    }
                                }
                                ResourceOp::Delete(delete) => {
                                    let path = uri_to_path(&delete.uri)?;
                                    if path.exists() {
                                        if path.is_dir() {
                                            let recursive = delete
                                                .options
                                                .as_ref()
                                                .and_then(|o| o.recursive)
                                                .unwrap_or(false);
                                            if recursive {
                                                std::fs::remove_dir_all(&path)?;
                                            } else {
                                                std::fs::remove_dir(&path)?;
                                            }
                                        } else {
                                            std::fs::remove_file(&path)?;
                                        }
                                        files_deleted.push(self.relativize(&path));
                                        paths_to_close.push(path);
                                    }
                                }
                            },
                        }
                    }
                }
            }
        } else if let Some(changes) = &edit.changes {
            let mut entries: Vec<_> = changes.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
            for (uri, edits) in entries {
                let path = uri_to_path(uri)?;
                let count = apply_edits_to_file(&path, edits)?;
                total_text_edits += count;
                files_modified.push(self.relativize(&path));
                paths_to_resync.push(path);
            }
        }

        for old_path in paths_to_close {
            let _ = self.close_tracked_document(&old_path).await;
        }
        for path in paths_to_resync {
            if path.exists() && Language::from_path(&path).is_some() {
                let _ = self.ensure_document_synced(&path).await;
            }
        }

        files_modified.sort();
        files_modified.dedup();

        Ok(AppliedEditSummary {
            files_modified,
            files_renamed,
            files_created,
            files_deleted,
            total_text_edits,
        })
    }

    /// Cleanly shut down any active debug session and the in-process `Backend`,
    /// persisting the index cache.
    pub async fn shutdown(&mut self) {
        self.debug.shutdown().await;
        if let Some(live) = self.live.take() {
            let _ = live.backend.shutdown().await;
            live.socket_drain.abort();
        }
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            live.socket_drain.abort();
        }
    }
}

const fn language_id_for(language: Language) -> &'static str {
    match language {
        Language::Java => "java",
        Language::Kotlin => "kotlin",
        Language::Groovy => "groovy",
        Language::Scala => "scala",
    }
}

fn uri_to_path(uri: &Url) -> Result<PathBuf> {
    uri.to_file_path()
        .map_err(|()| anyhow!("URI is not a local file path: {uri}"))
}

fn apply_text_document_edit(doc_edit: &TextDocumentEdit) -> Result<(PathBuf, usize)> {
    let path = uri_to_path(&doc_edit.text_document.uri)?;
    let edits: Vec<TextEdit> = doc_edit
        .edits
        .iter()
        .map(|edit| match edit {
            OneOf::Left(te) => te.clone(),
            OneOf::Right(annotated) => annotated.text_edit.clone(),
        })
        .collect();
    let count = apply_edits_to_file(&path, &edits)?;
    Ok((path, count))
}

fn apply_edits_to_file(path: &Path, edits: &[TextEdit]) -> Result<usize> {
    if edits.is_empty() {
        return Ok(0);
    }
    let original = hyperion_workspace::read_source_file(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let updated = apply_text_edits(&original, edits)
        .with_context(|| format!("failed to apply edits to {}", path.display()))?;
    std::fs::write(path, updated).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(edits.len())
}

/// Apply LSP `TextEdit`s (all anchored to `source`) in reverse byte-offset order.
pub(crate) fn apply_text_edits(source: &str, edits: &[TextEdit]) -> Result<String> {
    let mut resolved: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = position_to_offset(source, edit.range.start)
            .map_err(|err| anyhow!("invalid edit start {:?}: {err}", edit.range.start))?;
        let end = position_to_offset(source, edit.range.end)
            .map_err(|err| anyhow!("invalid edit end {:?}: {err}", edit.range.end))?;
        if start > end {
            bail!("inverted edit range: {start}..{end}");
        }
        resolved.push((start, end, edit.new_text.as_str()));
    }

    // Sort descending by start offset (then end offset) so earlier offsets stay valid.
    resolved.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut out = source.to_string();
    let mut prev_start = usize::MAX;
    for (start, end, new_text) in resolved {
        if end > prev_start {
            bail!("overlapping text edits at {start}..{end} and {prev_start}");
        }
        out.replace_range(start..end, new_text);
        prev_start = start;
    }
    Ok(out)
}
