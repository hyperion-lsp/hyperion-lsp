// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Native Model Context Protocol (MCP) server for Hyperion (`hyperion-lsp mcp`).
//!
//! Exposes Hyperion's live incremental JVM semantic engine, compiler-accurate
//! diagnostics, symbol navigation, call hierarchy, cross-file refactoring,
//! build/launch resolution, formatting, and SAST security scanning over
//! standard MCP JSON-RPC 2.0 stdio transport.

pub mod debug;
pub mod protocol;
pub mod session;
pub mod tools;

use std::path::PathBuf;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tower_lsp::lsp_types::Url;
use tracing::{debug, info, warn};

use crate::mcp::protocol::{
    negotiate_protocol_version, tool_error, tool_ok, JsonRpcRequest, JsonRpcResponse,
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
};
use crate::mcp::session::{McpConfig, McpSession};
use crate::mcp::tools::{dispatch_tool, tool_definitions};

const SERVER_NAME: &str = "hyperion";
const SERVER_INSTRUCTIONS: &str = "Hyperion provides live compiler-accurate JVM intelligence for Java and Kotlin. Prefer `hyperion_diagnostics` to check compilation without running Gradle/Maven, `hyperion_references`, `hyperion_definition`, and `hyperion_type_hierarchy` over text grep, `hyperion_rename`, `hyperion_change_signature`, and `hyperion_code_actions` for safe semantic refactoring and quick fixes, `hyperion_security_scan` and `hyperion_security_fix` to audit and deterministically remediate vulnerabilities, `hyperion_run_main` and `hyperion_run_test` for instant in-process execution, and `hyperion_debug_*` for live JVM debugging with Hot Code Replace and Drop Frame (`restart_frame`). All line and column numbers are 1-based.";

/// Run the MCP server on standard input/output (newline-delimited JSON-RPC 2.0).
pub async fn run_stdio(config: McpConfig) -> Result<()> {
    let reader = BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();
    run_io(reader, writer, config).await
}

/// Run the MCP server over arbitrary async reader/writer streams.
pub async fn run_io<R, W>(mut reader: R, mut writer: W, config: McpConfig) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut session = McpSession::new(config);
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).await?;
        if bytes == 0 {
            debug!("MCP stdin closed; shutting down session");
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                warn!("MCP JSON-RPC parse error: {err}");
                let resp =
                    JsonRpcResponse::err(Value::Null, PARSE_ERROR, format!("Parse error: {err}"));
                write_response(&mut writer, &resp).await?;
                continue;
            }
        };

        if !request.jsonrpc.is_empty() && request.jsonrpc != "2.0" {
            if let Some(id) = request.id {
                let resp = JsonRpcResponse::err(id, INVALID_REQUEST, "jsonrpc must be \"2.0\"");
                write_response(&mut writer, &resp).await?;
            }
            continue;
        }

        if let Some(response) = handle_message(&mut session, request).await {
            write_response(&mut writer, &response).await?;
        }
    }

    session.shutdown().await;
    Ok(())
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &JsonRpcResponse,
) -> Result<()> {
    let mut encoded = serde_json::to_string(response)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn handle_message(
    session: &mut McpSession,
    request: JsonRpcRequest,
) -> Option<JsonRpcResponse> {
    let id = request.id.clone();

    match request.method.as_str() {
        "initialize" => {
            let id = id?;
            let params = request.params.as_ref();
            let requested_version = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = negotiate_protocol_version(requested_version);
            let root_hint = params.and_then(extract_root_hint);

            if let Err(err) = session.ensure_started(root_hint).await {
                return Some(JsonRpcResponse::err(
                    id,
                    crate::mcp::protocol::INTERNAL_ERROR,
                    format!("Failed to start Hyperion workspace backend: {err:#}"),
                ));
            }

            info!("MCP client initialized (protocol {negotiated})");
            Some(JsonRpcResponse::ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            ))
        }
        "notifications/initialized" | "notifications/cancelled" | "initialized" => {
            debug!("MCP notification: {}", request.method);
            None
        }
        "ping" => id.map(|id| JsonRpcResponse::ok(id, json!({}))),
        "shutdown" => {
            session.shutdown().await;
            id.map(|id| JsonRpcResponse::ok(id, json!(null)))
        }
        "tools/list" => {
            let id = id?;
            let tools = tool_definitions();
            Some(JsonRpcResponse::ok(id, json!({ "tools": tools })))
        }
        "tools/call" => {
            let id = id?;
            let Some(params) = request.params else {
                return Some(JsonRpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "Missing params for tools/call",
                ));
            };
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(JsonRpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "Missing tool `name` in tools/call params",
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match dispatch_tool(session, tool_name, &arguments).await {
                Ok(payload) => Some(JsonRpcResponse::ok(id, tool_ok(&payload))),
                Err(err) => {
                    debug!("MCP tool {tool_name} returned error: {err:#}");
                    Some(JsonRpcResponse::ok(id, tool_error(format!("{err:#}"))))
                }
            }
        }
        other => {
            debug!("Unhandled MCP method: {other}");
            id.map(|id| {
                JsonRpcResponse::err(id, METHOD_NOT_FOUND, format!("Method not found: {other}"))
            })
        }
    }
}

fn extract_root_hint(params: &Value) -> Option<PathBuf> {
    if let Some(uri_str) = params.get("rootUri").and_then(Value::as_str) {
        if let Ok(url) = Url::parse(uri_str) {
            if let Ok(path) = url.to_file_path() {
                return Some(path);
            }
        }
    }
    if let Some(root_path) = params.get("rootPath").and_then(Value::as_str) {
        return Some(PathBuf::from(root_path));
    }
    if let Some(roots) = params.get("roots").and_then(Value::as_array) {
        for entry in roots {
            if let Some(uri_str) = entry.get("uri").and_then(Value::as_str) {
                if let Ok(url) = Url::parse(uri_str) {
                    if let Ok(path) = url.to_file_path() {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}
