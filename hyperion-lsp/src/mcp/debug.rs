// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Headless live JVM debugger backing the `hyperion_debug_*` MCP tools.
//!
//! Spawns `hyperion_dap::server::run` over an in-process `tokio::io::duplex`
//! pipe so MCP agents get the exact same DAP/JDWP session, conditional
//! breakpoints, logpoints, expression evaluation, variable mutation, Hot Code
//! Replace, Drop Frame (`restartFrame`), `stepInTargets`, and method return
//! values as IDE clients.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use hyperion_dap::protocol::{read_message, write_message};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{BufReader, DuplexStream};
use tokio::task::JoinHandle;

use crate::launch::{resolve_launch, LaunchRequest, LaunchTarget};
use crate::mcp::protocol::ToolDefinition;
use crate::mcp::session::McpSession;

const MAX_OUTPUT_LINES: usize = 200;
const DUPLEX_BUF_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BreakpointSpec {
    pub line: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hit_condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WatchpointSpec {
    pub data_id: String,
    pub target: String,
    pub access_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hit_condition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DebugRunState {
    Running,
    Stopped {
        reason: String,
        thread_id: u64,
        description: Option<String>,
    },
    Terminated {
        exit_code: Option<i64>,
    },
}

struct ActiveDapSession {
    reader: BufReader<DuplexStream>,
    writer: DuplexStream,
    server_task: JoinHandle<()>,
    next_seq: u64,
    state: DebugRunState,
    output: VecDeque<(String, String)>,
    capabilities: Value,
}

impl ActiveDapSession {
    fn spawn() -> Self {
        let (client_write, server_read) = tokio::io::duplex(DUPLEX_BUF_BYTES);
        let (server_write, client_read) = tokio::io::duplex(DUPLEX_BUF_BYTES);
        let server_task = tokio::spawn(async move {
            let _ = hyperion_dap::server::run(BufReader::new(server_read), server_write).await;
        });
        Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            server_task,
            next_seq: 1,
            state: DebugRunState::Running,
            output: VecDeque::with_capacity(MAX_OUTPUT_LINES),
            capabilities: json!({}),
        }
    }

    async fn request(&mut self, command: &str, arguments: Value) -> Result<Value> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let payload = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments
        });
        write_message(&mut self.writer, &payload.to_string())
            .await
            .map_err(|e| anyhow!("failed writing DAP request `{command}`: {e}"))?;

        loop {
            let Some(raw) = read_message(&mut self.reader)
                .await
                .map_err(|e| anyhow!("failed reading DAP message for `{command}`: {e}"))?
            else {
                self.state = DebugRunState::Terminated { exit_code: None };
                bail!("DAP server closed while waiting for `{command}` response");
            };
            let msg: Value = serde_json::from_str(&raw)
                .map_err(|e| anyhow!("invalid DAP JSON from server: {e}"))?;
            match msg["type"].as_str() {
                Some("event") => self.handle_event(&msg),
                Some("response") if msg["request_seq"].as_u64() == Some(seq) => {
                    if msg["success"].as_bool() == Some(true) {
                        return Ok(msg);
                    }
                    let err_msg = msg["message"]
                        .as_str()
                        .unwrap_or("DAP request failed")
                        .to_owned();
                    bail!("DAP `{command}` failed: {err_msg}");
                }
                _ => {}
            }
        }
    }

    fn handle_event(&mut self, msg: &Value) {
        let Some(event) = msg["event"].as_str() else {
            return;
        };
        let body = &msg["body"];
        match event {
            "stopped" => {
                let reason = body["reason"].as_str().unwrap_or("stopped").to_owned();
                let thread_id = body["threadId"].as_u64().unwrap_or(0);
                let description = body["description"]
                    .as_str()
                    .or_else(|| body["text"].as_str())
                    .map(ToOwned::to_owned);
                self.state = DebugRunState::Stopped {
                    reason,
                    thread_id,
                    description,
                };
            }
            "continued" => {
                self.state = DebugRunState::Running;
            }
            "output" => {
                let category = body["category"].as_str().unwrap_or("stdout").to_owned();
                if let Some(text) = body["output"].as_str() {
                    if self.output.len() >= MAX_OUTPUT_LINES {
                        self.output.pop_front();
                    }
                    self.output.push_back((category, text.to_owned()));
                }
            }
            "exited" => {
                let exit_code = body["exitCode"].as_i64();
                self.state = DebugRunState::Terminated { exit_code };
            }
            "terminated" => {
                let exit_code = match self.state {
                    DebugRunState::Terminated { exit_code } => exit_code,
                    _ => None,
                };
                self.state = DebugRunState::Terminated { exit_code };
            }
            _ => {}
        }
    }

    async fn drain_events_briefly(&mut self, max_wait: Duration) {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline - now;
            match tokio::time::timeout(remaining, read_message(&mut self.reader)).await {
                Ok(Ok(Some(raw))) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(&raw) {
                        if msg["type"].as_str() == Some("event") {
                            self.handle_event(&msg);
                            if matches!(
                                self.state,
                                DebugRunState::Stopped { .. } | DebugRunState::Terminated { .. }
                            ) {
                                // Briefly drain any trailing output events already buffered.
                                while let Ok(Ok(Some(extra))) = tokio::time::timeout(
                                    Duration::from_millis(15),
                                    read_message(&mut self.reader),
                                )
                                .await
                                {
                                    if let Ok(ev) = serde_json::from_str::<Value>(&extra) {
                                        if ev["type"].as_str() == Some("event") {
                                            self.handle_event(&ev);
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                Ok(Ok(None)) => {
                    self.state = DebugRunState::Terminated { exit_code: None };
                    break;
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }

    async fn disconnect_and_stop(mut self, terminate: bool) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.request("disconnect", json!({ "terminateDebuggee": terminate })),
        )
        .await;
        self.server_task.abort();
    }
}

/// Manages breakpoints, field watchpoints, and an optional active headless DAP
/// session inside `McpSession`.
#[derive(Default)]
pub struct McpDebugManager {
    breakpoints: BTreeMap<PathBuf, Vec<BreakpointSpec>>,
    watchpoints: Vec<WatchpointSpec>,
    active: Option<ActiveDapSession>,
}

impl McpDebugManager {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            breakpoints: BTreeMap::new(),
            watchpoints: Vec::new(),
            active: None,
        }
    }

    pub async fn shutdown(&mut self) {
        if let Some(active) = self.active.take() {
            active.disconnect_and_stop(true).await;
        }
        self.watchpoints.clear();
    }

    async fn sync_watchpoints(&mut self) -> Result<Value> {
        let Some(active) = self.active.as_mut() else {
            return Ok(json!(self.watchpoints));
        };
        if matches!(active.state, DebugRunState::Terminated { .. }) {
            return Ok(json!(self.watchpoints));
        }
        let wp_json: Vec<Value> = self
            .watchpoints
            .iter()
            .map(|w| {
                let mut obj = json!({
                    "dataId": w.data_id,
                    "accessType": w.access_type
                });
                if let Some(c) = &w.condition {
                    obj["condition"] = json!(c);
                }
                if let Some(h) = &w.hit_condition {
                    obj["hitCondition"] = json!(h);
                }
                obj
            })
            .collect();
        let resp = active
            .request("setDataBreakpoints", json!({ "breakpoints": wp_json }))
            .await?;
        Ok(resp["body"]["breakpoints"].clone())
    }

    async fn sync_breakpoints_for_file(&mut self, path: &Path) -> Result<Value> {
        let specs = self.breakpoints.get(path).cloned().unwrap_or_default();
        let Some(active) = self.active.as_mut() else {
            return Ok(json!(specs));
        };
        if matches!(active.state, DebugRunState::Terminated { .. }) {
            return Ok(json!(specs));
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Source.java");
        let bp_json: Vec<Value> = specs
            .iter()
            .map(|b| {
                let mut obj = json!({ "line": b.line });
                if let Some(c) = &b.condition {
                    obj["condition"] = json!(c);
                }
                if let Some(h) = &b.hit_condition {
                    obj["hitCondition"] = json!(h);
                }
                if let Some(l) = &b.log_message {
                    obj["logMessage"] = json!(l);
                }
                obj
            })
            .collect();
        let resp = active
            .request(
                "setBreakpoints",
                json!({
                    "source": {
                        "path": path.to_string_lossy(),
                        "name": name
                    },
                    "breakpoints": bp_json
                }),
            )
            .await?;
        Ok(resp["body"]["breakpoints"].clone())
    }

    async fn snapshot(&mut self, workspace_root: Option<&Path>) -> Result<Value> {
        let bp_map = self.format_breakpoints(workspace_root);
        let wp_list = json!(self.watchpoints);
        let Some(active) = self.active.as_mut() else {
            return Ok(json!({
                "active": false,
                "state": "idle",
                "breakpoints": bp_map,
                "watchpoints": wp_list
            }));
        };

        // Drain any pending events without blocking.
        active.drain_events_briefly(Duration::from_millis(10)).await;

        let recent_output: Vec<Value> = active
            .output
            .iter()
            .map(|(cat, text)| json!({ "category": cat, "text": text }))
            .collect();

        match active.state.clone() {
            DebugRunState::Terminated { exit_code } => Ok(json!({
                "active": false,
                "state": "terminated",
                "exit_code": exit_code,
                "breakpoints": bp_map,
                "watchpoints": wp_list,
                "output": recent_output
            })),
            DebugRunState::Running => {
                let threads_resp = active.request("threads", json!({})).await.ok();
                let threads = threads_resp
                    .as_ref()
                    .map_or_else(|| json!([]), |r| r["body"]["threads"].clone());
                let deadlocks = threads_resp
                    .as_ref()
                    .and_then(|r| r["body"].get("deadlocks").cloned())
                    .unwrap_or_else(|| json!([]));
                Ok(json!({
                    "active": true,
                    "state": "running",
                    "threads": threads,
                    "deadlocks": deadlocks,
                    "breakpoints": bp_map,
                    "watchpoints": wp_list,
                    "output": recent_output
                }))
            }
            DebugRunState::Stopped {
                reason,
                thread_id,
                description,
            } => {
                let threads_resp = active.request("threads", json!({})).await.ok();
                let threads = threads_resp
                    .as_ref()
                    .map_or_else(|| json!([]), |r| r["body"]["threads"].clone());
                let deadlocks = threads_resp
                    .as_ref()
                    .and_then(|r| r["body"].get("deadlocks").cloned())
                    .unwrap_or_else(|| json!([]));

                let stack_frames = if thread_id > 0 {
                    active
                        .request("stackTrace", json!({ "threadId": thread_id, "levels": 25 }))
                        .await
                        .ok()
                        .and_then(|r| r["body"]["stackFrames"].as_array().cloned())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let mut locals = json!([]);
                let mut step_in_targets = json!([]);
                let mut top_frame_id = None;
                if let Some(top) = stack_frames.first() {
                    if let Some(fid) = top["id"].as_u64() {
                        top_frame_id = Some(fid);
                        if let Ok(scopes) =
                            active.request("scopes", json!({ "frameId": fid })).await
                        {
                            if let Some(var_ref) =
                                scopes["body"]["scopes"][0]["variablesReference"].as_u64()
                            {
                                if let Ok(vars) = active
                                    .request("variables", json!({ "variablesReference": var_ref }))
                                    .await
                                {
                                    locals = vars["body"]["variables"].clone();
                                }
                            }
                        }
                        if let Ok(targets) = active
                            .request("stepInTargets", json!({ "frameId": fid }))
                            .await
                        {
                            step_in_targets = targets["body"]["targets"].clone();
                        }
                    }
                }

                let trace_summary = active
                    .request("executionTrace", json!({ "action": "summary" }))
                    .await
                    .ok()
                    .map(|r| r["body"].clone());

                Ok(json!({
                    "active": true,
                    "state": "stopped",
                    "reason": reason,
                    "description": description,
                    "thread_id": thread_id,
                    "top_frame_id": top_frame_id,
                    "threads": threads,
                    "deadlocks": deadlocks,
                    "stack_frames": stack_frames,
                    "locals": locals,
                    "step_in_targets": step_in_targets,
                    "trace": trace_summary,
                    "breakpoints": bp_map,
                    "watchpoints": wp_list,
                    "output": recent_output
                }))
            }
        }
    }

    /// Query live JVM runtime telemetry (loaded classes, thread contention,
    /// deadlocks, flight-recorder depth) when a debug session is currently active.
    pub async fn active_runtime_info_summary(&mut self) -> Option<Value> {
        let active = self.active.as_mut()?;
        if matches!(active.state, DebugRunState::Terminated { .. }) {
            return None;
        }
        let resp = active
            .request(
                "runtimeInfo",
                json!({ "limit": 64, "includeThreads": true }),
            )
            .await
            .ok()?;
        Some(resp["body"].clone())
    }

    fn format_breakpoints(&self, workspace_root: Option<&Path>) -> Value {
        let mut out = serde_json::Map::new();
        for (path, specs) in &self.breakpoints {
            let key = workspace_root
                .and_then(|root| path.strip_prefix(root).ok())
                .map_or_else(
                    || path.display().to_string(),
                    |rel| rel.display().to_string(),
                );
            out.insert(key, json!(specs));
        }
        Value::Object(out)
    }
}

/// MCP tool catalog entries for the live headless JVM debugger.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn debug_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "hyperion_debug_start",
            description: "Start a live JVM debug session (launch a main class or attach to an existing JDWP port) with optional initial breakpoints. Returns stopped frame, locals, and output if a breakpoint hits within `wait_ms`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Optional source file path containing `main(String[])`. Auto-resolves `main_class` and `classpath` (and compiles standalone `.java` files with `javac -g` when needed)."
                    },
                    "main_class": {
                        "type": "string",
                        "description": "Fully qualified main class to launch (e.g. `com.example.App`). Omit when attaching or when `file` is provided."
                    },
                    "classpath": {
                        "type": "string",
                        "description": "Optional explicit classpath for launch/HCR. Auto-resolved from the project when omitted."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Program arguments passed to `main(String[])`."
                    },
                    "jvm_args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Extra JVM flags."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory for the launched JVM. Defaults to workspace root."
                    },
                    "host": {
                        "type": "string",
                        "description": "Attach mode host (default `127.0.0.1`)."
                    },
                    "port": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Attach mode JDWP port. When set, attaches instead of launching."
                    },
                    "breakpoints": {
                        "type": "array",
                        "description": "Optional initial breakpoints to install before resuming the VM.",
                        "items": {
                            "type": "object",
                            "required": ["file", "line"],
                            "properties": {
                                "file": { "type": "string" },
                                "line": { "type": "integer", "minimum": 1 },
                                "condition": { "type": "string" },
                                "hit_condition": { "type": "string" },
                                "log_message": { "type": "string" }
                            }
                        }
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 30000,
                        "description": "How long to wait for the first breakpoint hit or termination (default 3000ms)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_stop",
            description: "Stop and disconnect the active live JVM debug session.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "terminate_debuggee": {
                        "type": "boolean",
                        "description": "Terminate a launched debuggee JVM on disconnect (default true)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_state",
            description: "Inspect the current live JVM debug session: running/stopped state, threads (with live JDWP status, lock contention, and detected deadlocks), call stack frames (with `canRestart`), local variables (including `<return value>` after step-over/step-out), `stepInTargets` on the stopped line, breakpoints, field watchpoints, and recent stdout/stderr output.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_breakpoint",
            description: "Manage JVM breakpoints (add, remove, clear, list) with optional condition, hit_condition, and log_message (logpoints). Can be called before or during a live debug session.",
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "remove", "clear", "list"]
                    },
                    "file": {
                        "type": "string",
                        "description": "Source file path (workspace-relative or absolute). Required for add/remove."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based line number. Required for add/remove."
                    },
                    "condition": {
                        "type": "string",
                        "description": "Optional Java/Kotlin boolean breakpoint condition."
                    },
                    "hit_condition": {
                        "type": "string",
                        "description": "Optional hit count condition (e.g. `3`, `>= 5`, `% 2`)."
                    },
                    "log_message": {
                        "type": "string",
                        "description": "Optional logpoint template with `{expr}` interpolation (logs without stopping)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_watchpoint",
            description: "Manage JVM field watchpoints (DAP `dataBreakpointInfo` + `setDataBreakpoints` backed by JDWP `FieldAccess` / `FieldModification`). Break whenever a field is read, written, or both (e.g. `count`, `this.balance`, or `com.example.Counter.total`).",
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "remove", "clear", "list"]
                    },
                    "target": {
                        "type": "string",
                        "description": "Field name (`count`, `this.count`, or `ClassName.fieldName`). Required for `add` (and for `remove` unless `data_id` is given)."
                    },
                    "data_id": {
                        "type": "string",
                        "description": "Optional opaque watchpoint `dataId` for `remove`."
                    },
                    "access_type": {
                        "type": "string",
                        "enum": ["read", "write", "readWrite"],
                        "description": "Access mode to watch (default `write`)."
                    },
                    "condition": {
                        "type": "string",
                        "description": "Optional Java/Kotlin boolean condition evaluated when the watchpoint fires."
                    },
                    "hit_condition": {
                        "type": "string",
                        "description": "Optional hit count condition (e.g. `3`, `>= 2`)."
                    },
                    "variables_reference": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional `variablesReference` of an expanded object or scope (defaults to the top stopped frame's Locals scope)."
                    },
                    "frame_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional stack frame ID used to resolve `this.<field>` or unqualified fields."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_step",
            description: "Control execution of the live JVM: `continue`, `next` (step over), `step_in` (optionally into a specific `target_id` from `step_in_targets`), `step_out`, `step_back` (time-travel rewind one recorded stop snapshot in the flight recorder), `reverse_continue` (rewind to the previous recorded stop with a variable mutation or breakpoint), `pause` (suspend running VM), `restart_frame` (Drop Frame to re-enter a method, e.g. after Hot Code Replace), or `run_to_cursor` (continue to `file`:`line` via a one-shot temporary breakpoint).",
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["continue", "next", "step_in", "step_out", "step_back", "reverse_continue", "pause", "restart_frame", "run_to_cursor"]
                    },
                    "thread_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target thread ID. Defaults to the currently stopped thread."
                    },
                    "frame_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Frame ID for `restart_frame` (defaults to the top stopped frame)."
                    },
                    "target_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional target ID from `step_in_targets` for targeted `step_in`."
                    },
                    "file": {
                        "type": "string",
                        "description": "Target source file path for `run_to_cursor` (workspace-relative or absolute)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Target 1-based line number for `run_to_cursor`."
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 30000,
                        "description": "How long to wait for the next stop or termination (default 5000ms)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_eval",
            description: "Evaluate a Java/Kotlin expression in the stopped debug frame (locals, fields, array indexing, arithmetic, string ops, method calls).",
            input_schema: json!({
                "type": "object",
                "required": ["expression"],
                "properties": {
                    "expression": {
                        "type": "string",
                        "description": "Expression to evaluate in the suspended JVM."
                    },
                    "frame_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Stack frame ID to evaluate in (defaults to top stopped frame)."
                    },
                    "context": {
                        "type": "string",
                        "enum": ["watch", "repl", "hover"],
                        "description": "Evaluation context (default `repl`)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_set_variable",
            description: "Mutate a local variable or object field in place inside the live suspended JVM.",
            input_schema: json!({
                "type": "object",
                "required": ["name", "value"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Variable or field name to modify."
                    },
                    "value": {
                        "type": "string",
                        "description": "New value literal or expression (e.g. `42`, `\"hello\"`, `true`, `null`)."
                    },
                    "variables_reference": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional variablesReference (defaults to the top stopped frame's Locals scope)."
                    },
                    "frame_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional frame ID when mutating a frame's Locals (defaults to top frame)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_reload",
            description: "Hot Code Replace (`redefineClasses`) into the live JVM without restarting it. Compiles modified `.java`/`.kt` sources (or reloads `.class` files / auto-discovers changed files when called with empty args). Optionally drops the current stack frame (`restart_frame: true`) so the running call immediately re-enters with the new bytecode.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "source_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional `.java`/`.kt` source files to compile and hot-reload."
                    },
                    "file": {
                        "type": "string",
                        "description": "Single `.java`/`.kt` file path to recompile and hot-reload (shorthand for `source_files: [file]`)."
                    },
                    "class_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional pre-compiled `.class` file paths to hot-reload."
                    },
                    "classpath": {
                        "type": "string",
                        "description": "Optional classpath override when compiling `source_files`."
                    },
                    "restart_frame": {
                        "type": "boolean",
                        "description": "If true and currently stopped inside a frame, automatically call `restartFrame` (Drop Frame) right after HCR so execution re-enters the redefined method. Default: false."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_trace",
            description: "Inspect or scrub the flight-recorder execution trace captured automatically on every debug stop. List snapshots with local-variable deltas (`list`), jump directly to any historical stop (`goto`), view summary (`summary`), or clear history (`clear`).",
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "goto", "clear", "summary"],
                        "description": "Trace action to perform."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "0-based snapshot index for `goto`."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 512,
                        "description": "Maximum number of trace entries to return for `list` (default 50)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "hyperion_debug_runtime_info",
            description: "Query live JVM runtime intelligence from the active debug session: loaded application classes (optionally filtered by package/class `prefix`), thread contention, detected deadlocks, and flight-recorder trace depth.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prefix": {
                        "type": "string",
                        "description": "Optional package or class prefix filter (e.g. `com.example.`)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "description": "Maximum number of loaded classes to return (default 100)."
                    },
                    "include_threads": {
                        "type": "boolean",
                        "description": "Include live thread contention and deadlock analysis (default true)."
                    }
                },
                "additionalProperties": false
            }),
        },
    ]
}

/// Dispatch one of the `hyperion_debug_*` MCP tools.
pub async fn dispatch_debug_tool(
    session: &mut McpSession,
    name: &str,
    args: &Value,
) -> Result<Value> {
    match name {
        "hyperion_debug_start" => tool_debug_start(session, args).await,
        "hyperion_debug_stop" => tool_debug_stop(session, args).await,
        "hyperion_debug_state" => tool_debug_state(session).await,
        "hyperion_debug_breakpoint" => tool_debug_breakpoint(session, args).await,
        "hyperion_debug_watchpoint" => tool_debug_watchpoint(session, args).await,
        "hyperion_debug_step" => tool_debug_step(session, args).await,
        "hyperion_debug_eval" => tool_debug_eval(session, args).await,
        "hyperion_debug_set_variable" => tool_debug_set_variable(session, args).await,
        "hyperion_debug_reload" => tool_debug_reload(session, args).await,
        "hyperion_debug_trace" => tool_debug_trace(session, args).await,
        "hyperion_debug_runtime_info" => tool_debug_runtime_info(session, args).await,
        other => bail!("unknown debug tool: {other}"),
    }
}

async fn tool_debug_start(session: &mut McpSession, args: &Value) -> Result<Value> {
    let root = session.workspace_root()?.to_path_buf();

    // Stop any existing debug session cleanly first.
    session.debug.shutdown().await;

    // Install any initial breakpoints provided in `breakpoints`.
    if let Some(initial_bps) = args.get("breakpoints").and_then(Value::as_array) {
        for bp in initial_bps {
            let file = bp
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("breakpoint entry missing `file`"))?;
            let line = bp
                .get("line")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("breakpoint entry missing `line`"))?;
            let path = session.resolve_path(file)?;
            let entry = session.debug.breakpoints.entry(path).or_default();
            entry.retain(|existing| existing.line != line);
            entry.push(BreakpointSpec {
                line,
                condition: bp
                    .get("condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                hit_condition: bp
                    .get("hit_condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                log_message: bp
                    .get("log_message")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            });
            entry.sort_by_key(|b| b.line);
        }
    }

    let mut active = ActiveDapSession::spawn();
    let init_resp = active
        .request(
            "initialize",
            json!({
                "clientID": "hyperion-mcp",
                "clientName": "Hyperion MCP Debugger",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "supportsVariableType": true
            }),
        )
        .await?;
    active.capabilities = init_resp["body"].clone();

    let port = args.get("port").and_then(Value::as_u64);
    let mut classpath = args
        .get("classpath")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    if let Some(port) = port {
        let host = args
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1");
        let mut attach_args = json!({
            "host": host,
            "port": port,
            "projectRoot": root.to_string_lossy()
        });
        if let Some(cp) = &classpath {
            attach_args["classpath"] = json!(cp);
        }
        active.request("attach", attach_args).await?;
    } else {
        let mut main_class = args
            .get("main_class")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let source_file = args
            .get("file")
            .and_then(Value::as_str)
            .map(|f| session.resolve_path(f))
            .transpose()?;

        if let Some(file_path) = &source_file {
            if let Ok(text) = hyperion_workspace::read_source_file(file_path) {
                let store = session.backend()?.project_classpaths();
                if let Some(resolved) = resolve_launch(&LaunchRequest {
                    path: file_path,
                    text: &text,
                    position: None,
                    target: LaunchTarget::Auto,
                    workspace_root: &root,
                    store,
                }) {
                    if main_class.is_none() {
                        main_class = resolved
                            .get("mainClass")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                    }
                    if classpath.as_deref().is_none_or(|s| s.trim().is_empty()) {
                        let sep = if cfg!(windows) { ";" } else { ":" };
                        let resolved_cp = resolved
                            .get("classpath")
                            .and_then(|v| {
                                v.as_str().map(ToOwned::to_owned).or_else(|| {
                                    v.as_array().map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .collect::<Vec<_>>()
                                            .join(sep)
                                    })
                                })
                            })
                            .filter(|s| !s.trim().is_empty());
                        if let Some(cp) = resolved_cp {
                            classpath = Some(cp);
                        }
                    }
                }

                // Fallback for standalone Java files with no Gradle/Maven project:
                // infer FQN from package + file stem and ensure `-g` class files exist.
                if main_class.is_none() {
                    if let Some(stem) = file_path.file_stem().and_then(|s| s.to_str()) {
                        let pkg = text.lines().find_map(|line| {
                            let trimmed = line.trim();
                            trimmed
                                .strip_prefix("package ")
                                .and_then(|rest| rest.strip_suffix(';'))
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                        });
                        main_class = Some(match pkg {
                            Some(p) => format!("{p}.{stem}"),
                            None => stem.to_owned(),
                        });
                    }
                }

                if classpath.as_deref().is_none_or(|s| s.trim().is_empty())
                    && file_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("java"))
                {
                    let class_dir = compile_standalone_java(file_path).await?;
                    classpath = Some(class_dir.to_string_lossy().into_owned());
                }
            }
        }

        let main_class = main_class
            .ok_or_else(|| anyhow!("provide `file`, `main_class` (launch), or `port` (attach)"))?;

        let cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(|c| session.resolve_path(c))
            .transpose()?
            .unwrap_or_else(|| root.clone());

        let mut launch_args = json!({
            "mainClass": main_class,
            "cwd": cwd.to_string_lossy(),
            "projectRoot": root.to_string_lossy()
        });
        if let Some(cp) = &classpath {
            launch_args["classpath"] = json!(cp);
        }
        if let Some(prog_args) = args.get("args") {
            launch_args["args"] = prog_args.clone();
        }
        if let Some(jvm_args) = args.get("jvm_args") {
            launch_args["jvmArgs"] = jvm_args.clone();
        }
        active.request("launch", launch_args).await?;
    }

    session.debug.active = Some(active);

    // Sync all registered breakpoints before resuming the JVM.
    let bp_paths: Vec<PathBuf> = session.debug.breakpoints.keys().cloned().collect();
    for path in bp_paths {
        let _ = session.debug.sync_breakpoints_for_file(&path).await;
    }

    if let Some(active) = session.debug.active.as_mut() {
        active.request("configurationDone", json!({})).await?;
        let wait_ms = args.get("wait_ms").and_then(Value::as_u64).unwrap_or(3000);
        if wait_ms > 0 {
            active
                .drain_events_briefly(Duration::from_millis(wait_ms.min(30_000)))
                .await;
        }
    }

    session.debug.snapshot(Some(&root)).await
}

/// Class output directory for a standalone Java file that is debugged over
/// MCP: a directory of its own under the system's temporary directory.
fn standalone_class_dir(file: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(file.to_string_lossy().as_bytes());
    std::env::temp_dir()
        .join("hyperion-lsp-run")
        .join("mcp-debug")
        .join(hex::encode(&digest[..8]))
}

/// Compiles a Java file that belongs to no Gradle or Maven project, with
/// debug information, and returns the directory of its classes. The classes
/// go to [`standalone_class_dir`] and `javac` runs there (see
/// [`hyperion_layout::absolute_path`]), so the file's own directory keeps
/// only what the user put in it.
async fn compile_standalone_java(file: &Path) -> Result<PathBuf> {
    let file = hyperion_layout::absolute_path(file);
    let class_dir = standalone_class_dir(&file);
    // Classes of an earlier version of the file must not outlive it.
    let _ = tokio::fs::remove_dir_all(&class_dir).await;
    tokio::fs::create_dir_all(&class_dir)
        .await
        .map_err(|err| anyhow!("failed to create {}: {err}", class_dir.display()))?;

    // Classes the file refers to are looked up as sources next to it and
    // below the server's working directory.
    let mut source_path = vec![hyperion_layout::absolute_path(Path::new("."))];
    if let Some(parent) = file.parent() {
        source_path.insert(0, parent.to_path_buf());
    }
    let mut command = tokio::process::Command::new("javac");
    command
        .current_dir(&class_dir)
        .arg("-g")
        .arg("-d")
        .arg(&class_dir);
    if let Ok(source_path) = std::env::join_paths(source_path) {
        command.arg("-sourcepath").arg(source_path);
    }
    match command.arg(&file).output().await {
        Ok(out) if out.status.success() => Ok(class_dir),
        Ok(out) => bail!(
            "javac -g failed for {}: {}",
            file.display(),
            hyperion_layout::compiler_output(&out.stderr).trim()
        ),
        Err(err) => bail!("failed to run javac for {}: {err}", file.display()),
    }
}

async fn tool_debug_stop(session: &mut McpSession, args: &Value) -> Result<Value> {
    let terminate = args
        .get("terminate_debuggee")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let was_active = session.debug.active.is_some();
    if let Some(active) = session.debug.active.take() {
        active.disconnect_and_stop(terminate).await;
    }
    Ok(json!({
        "stopped": was_active,
        "state": "idle"
    }))
}

async fn tool_debug_state(session: &mut McpSession) -> Result<Value> {
    let root = session.workspace_root().ok().map(Path::to_path_buf);
    session.debug.snapshot(root.as_deref()).await
}

async fn tool_debug_breakpoint(session: &mut McpSession, args: &Value) -> Result<Value> {
    let root = session.workspace_root()?.to_path_buf();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `action`"))?;

    match action {
        "list" => Ok(json!({
            "breakpoints": session.debug.format_breakpoints(Some(&root))
        })),
        "clear" => {
            let paths: Vec<PathBuf> = if let Some(file) = args.get("file").and_then(Value::as_str) {
                vec![session.resolve_path(file)?]
            } else {
                session.debug.breakpoints.keys().cloned().collect()
            };
            for path in &paths {
                session.debug.breakpoints.remove(path);
                let _ = session.debug.sync_breakpoints_for_file(path).await;
            }
            Ok(json!({
                "cleared_files": paths.len(),
                "breakpoints": session.debug.format_breakpoints(Some(&root))
            }))
        }
        "add" => {
            let file = args
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("`add` requires `file`"))?;
            let line = args
                .get("line")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("`add` requires `line`"))?;
            let path = session.resolve_path(file)?;
            let entry = session.debug.breakpoints.entry(path.clone()).or_default();
            entry.retain(|b| b.line != line);
            entry.push(BreakpointSpec {
                line,
                condition: args
                    .get("condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                hit_condition: args
                    .get("hit_condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                log_message: args
                    .get("log_message")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            });
            entry.sort_by_key(|b| b.line);
            let verified = session.debug.sync_breakpoints_for_file(&path).await?;
            Ok(json!({
                "file": session.relativize(&path),
                "verified_breakpoints": verified,
                "breakpoints": session.debug.format_breakpoints(Some(&root))
            }))
        }
        "remove" => {
            let file = args
                .get("file")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("`remove` requires `file`"))?;
            let line = args
                .get("line")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("`remove` requires `line`"))?;
            let path = session.resolve_path(file)?;
            if let Some(entry) = session.debug.breakpoints.get_mut(&path) {
                entry.retain(|b| b.line != line);
                if entry.is_empty() {
                    session.debug.breakpoints.remove(&path);
                }
            }
            let verified = session.debug.sync_breakpoints_for_file(&path).await?;
            Ok(json!({
                "file": session.relativize(&path),
                "verified_breakpoints": verified,
                "breakpoints": session.debug.format_breakpoints(Some(&root))
            }))
        }
        other => bail!("unknown breakpoint action: {other}"),
    }
}

async fn tool_debug_watchpoint(session: &mut McpSession, args: &Value) -> Result<Value> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `action`"))?;

    match action {
        "list" => Ok(json!({
            "watchpoints": session.debug.watchpoints
        })),
        "clear" => {
            let cleared = session.debug.watchpoints.len();
            session.debug.watchpoints.clear();
            let verified = session.debug.sync_watchpoints().await?;
            Ok(json!({
                "cleared": cleared,
                "verified_watchpoints": verified,
                "watchpoints": session.debug.watchpoints
            }))
        }
        "remove" => {
            let target = args.get("target").and_then(Value::as_str);
            let data_id = args.get("data_id").and_then(Value::as_str);
            if target.is_none() && data_id.is_none() {
                bail!("`remove` requires `target` or `data_id`");
            }
            let before = session.debug.watchpoints.len();
            session.debug.watchpoints.retain(|w| {
                let match_data = data_id.is_some_and(|d| w.data_id == d);
                let match_target = target.is_some_and(|t| w.target == t);
                !(match_data || match_target)
            });
            let removed = before.saturating_sub(session.debug.watchpoints.len());
            let verified = session.debug.sync_watchpoints().await?;
            Ok(json!({
                "removed": removed,
                "verified_watchpoints": verified,
                "watchpoints": session.debug.watchpoints
            }))
        }
        "add" => {
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("`add` requires non-empty `target`"))?;
            let access_type = args
                .get("access_type")
                .and_then(Value::as_str)
                .unwrap_or("write");
            if !matches!(access_type, "read" | "write" | "readWrite") {
                bail!("invalid `access_type`: {access_type} (expected read, write, or readWrite)");
            }

            let active = session.debug.active.as_mut().ok_or_else(|| {
                anyhow!("no active debug session; call `hyperion_debug_start` first")
            })?;

            let mut frame_id = args.get("frame_id").and_then(Value::as_u64);
            let mut var_ref = args.get("variables_reference").and_then(Value::as_u64);
            if var_ref.is_none() {
                if frame_id.is_none() {
                    if let DebugRunState::Stopped { thread_id, .. } = active.state {
                        if thread_id > 0 {
                            frame_id = resolve_top_frame_id(active, thread_id).await.ok();
                        }
                    }
                }
                if let Some(fid) = frame_id {
                    if let Ok(scopes) = active.request("scopes", json!({ "frameId": fid })).await {
                        var_ref = scopes["body"]["scopes"][0]["variablesReference"].as_u64();
                    }
                }
            }

            let mut info_req = json!({ "name": target });
            if let Some(vref) = var_ref {
                info_req["variablesReference"] = json!(vref);
            }
            if let Some(fid) = frame_id {
                info_req["frameId"] = json!(fid);
            }

            let info_resp = active.request("dataBreakpointInfo", info_req).await?;
            let description = info_resp["body"]["description"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let Some(data_id) = info_resp["body"]["dataId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                bail!(
                    "cannot install field watchpoint on `{target}`: {}",
                    if description.is_empty() {
                        "field could not be resolved"
                    } else {
                        &description
                    }
                );
            };

            let spec = WatchpointSpec {
                data_id: data_id.clone(),
                target: target.to_owned(),
                access_type: access_type.to_owned(),
                condition: args
                    .get("condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                hit_condition: args
                    .get("hit_condition")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            };
            session
                .debug
                .watchpoints
                .retain(|existing| existing.data_id != data_id);
            session.debug.watchpoints.push(spec.clone());

            let verified = session.debug.sync_watchpoints().await?;
            Ok(json!({
                "watchpoint": spec,
                "description": description,
                "verified_watchpoints": verified,
                "watchpoints": session.debug.watchpoints
            }))
        }
        other => bail!("unknown watchpoint action: {other}"),
    }
}

async fn resolve_top_frame_id(active: &mut ActiveDapSession, thread_id: u64) -> Result<u64> {
    let stack = active
        .request("stackTrace", json!({ "threadId": thread_id, "levels": 1 }))
        .await?;
    stack["body"]["stackFrames"][0]["id"]
        .as_u64()
        .ok_or_else(|| anyhow!("no stack frame available on thread {thread_id}"))
}

async fn tool_debug_step(session: &mut McpSession, args: &Value) -> Result<Value> {
    let root = session.workspace_root().ok().map(Path::to_path_buf);
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `action`"))?;
    let wait_ms = args.get("wait_ms").and_then(Value::as_u64).unwrap_or(5000);

    if action == "run_to_cursor" {
        let file = args
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`run_to_cursor` requires `file`"))?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("`run_to_cursor` requires `line`"))?;
        let path = session.resolve_path(file)?;
        if session.debug.active.is_none() {
            bail!("no active debug session; call `hyperion_debug_start` first");
        }

        let already_present = session
            .debug
            .breakpoints
            .get(&path)
            .is_some_and(|list| list.iter().any(|b| b.line == line));
        if !already_present {
            let entry = session.debug.breakpoints.entry(path.clone()).or_default();
            entry.push(BreakpointSpec {
                line,
                condition: None,
                hit_condition: None,
                log_message: None,
            });
            entry.sort_by_key(|b| b.line);
            session.debug.sync_breakpoints_for_file(&path).await?;
        }

        let cont_result: Result<()> = async {
            let active = session
                .debug
                .active
                .as_mut()
                .ok_or_else(|| anyhow!("no active debug session"))?;
            let default_thread_id = match active.state {
                DebugRunState::Stopped { thread_id, .. } => thread_id,
                _ => 0,
            };
            let thread_id = args
                .get("thread_id")
                .and_then(Value::as_u64)
                .unwrap_or(default_thread_id);
            active.state = DebugRunState::Running;
            active
                .request("continue", json!({ "threadId": thread_id }))
                .await?;
            if wait_ms > 0 {
                active
                    .drain_events_briefly(Duration::from_millis(wait_ms.min(30_000)))
                    .await;
            }
            Ok(())
        }
        .await;

        if !already_present {
            if let Some(entry) = session.debug.breakpoints.get_mut(&path) {
                entry.retain(|b| b.line != line);
                if entry.is_empty() {
                    session.debug.breakpoints.remove(&path);
                }
            }
            let _ = session.debug.sync_breakpoints_for_file(&path).await;
        }

        cont_result?;
        return session.debug.snapshot(root.as_deref()).await;
    }

    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let default_thread_id = match active.state {
        DebugRunState::Stopped { thread_id, .. } => thread_id,
        _ => 0,
    };
    let thread_id = args
        .get("thread_id")
        .and_then(Value::as_u64)
        .unwrap_or(default_thread_id);

    match action {
        "continue" => {
            active.state = DebugRunState::Running;
            active
                .request("continue", json!({ "threadId": thread_id }))
                .await?;
        }
        "next" => {
            active.state = DebugRunState::Running;
            active
                .request("next", json!({ "threadId": thread_id }))
                .await?;
        }
        "step_in" => {
            active.state = DebugRunState::Running;
            let mut req = json!({ "threadId": thread_id });
            if let Some(tid) = args.get("target_id").and_then(Value::as_u64) {
                req["targetId"] = json!(tid);
            }
            active.request("stepIn", req).await?;
        }
        "step_out" => {
            active.state = DebugRunState::Running;
            active
                .request("stepOut", json!({ "threadId": thread_id }))
                .await?;
        }
        "step_back" => {
            active.state = DebugRunState::Running;
            active
                .request("stepBack", json!({ "threadId": thread_id }))
                .await?;
        }
        "reverse_continue" => {
            active.state = DebugRunState::Running;
            active
                .request("reverseContinue", json!({ "threadId": thread_id }))
                .await?;
        }
        "pause" => {
            active
                .request("pause", json!({ "threadId": thread_id }))
                .await?;
        }
        "restart_frame" => {
            let frame_id = match args.get("frame_id").and_then(Value::as_u64) {
                Some(fid) => fid,
                None => resolve_top_frame_id(active, thread_id).await?,
            };
            active.state = DebugRunState::Running;
            active
                .request("restartFrame", json!({ "frameId": frame_id }))
                .await?;
        }
        other => bail!("unknown step action: {other}"),
    }

    if wait_ms > 0 {
        active
            .drain_events_briefly(Duration::from_millis(wait_ms.min(30_000)))
            .await;
    }

    session.debug.snapshot(root.as_deref()).await
}

async fn tool_debug_eval(session: &mut McpSession, args: &Value) -> Result<Value> {
    let expression = args
        .get("expression")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `expression`"))?;
    let context = args
        .get("context")
        .and_then(Value::as_str)
        .unwrap_or("repl");

    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let frame_id = match args.get("frame_id").and_then(Value::as_u64) {
        Some(fid) => Some(fid),
        None => match active.state {
            DebugRunState::Stopped { thread_id, .. } if thread_id > 0 => {
                resolve_top_frame_id(active, thread_id).await.ok()
            }
            _ => None,
        },
    };

    let mut req = json!({
        "expression": expression,
        "context": context
    });
    if let Some(fid) = frame_id {
        req["frameId"] = json!(fid);
    }

    let resp = active.request("evaluate", req).await?;
    Ok(resp["body"].clone())
}

async fn tool_debug_set_variable(session: &mut McpSession, args: &Value) -> Result<Value> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `name`"))?;
    let value = args
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `value`"))?;

    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let var_ref = match args.get("variables_reference").and_then(Value::as_u64) {
        Some(vref) => vref,
        None => {
            let frame_id = match args.get("frame_id").and_then(Value::as_u64) {
                Some(fid) => fid,
                None => match active.state {
                    DebugRunState::Stopped { thread_id, .. } if thread_id > 0 => {
                        resolve_top_frame_id(active, thread_id).await?
                    }
                    _ => bail!(
                        "debuggee is not stopped; provide `variables_reference` or pause first"
                    ),
                },
            };
            let scopes = active
                .request("scopes", json!({ "frameId": frame_id }))
                .await?;
            scopes["body"]["scopes"][0]["variablesReference"]
                .as_u64()
                .ok_or_else(|| anyhow!("no Locals scope available for frame {frame_id}"))?
        }
    };

    let resp = active
        .request(
            "setVariable",
            json!({
                "variablesReference": var_ref,
                "name": name,
                "value": value
            }),
        )
        .await?;
    Ok(resp["body"].clone())
}

async fn tool_debug_reload(session: &mut McpSession, args: &Value) -> Result<Value> {
    let root = session.workspace_root().ok().map(Path::to_path_buf);

    let mut source_files = Vec::new();
    if let Some(single) = args.get("file").and_then(Value::as_str) {
        source_files.push(session.resolve_path(single)?.to_string_lossy().into_owned());
    }
    if let Some(arr) = args.get("source_files").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                source_files.push(session.resolve_path(s)?.to_string_lossy().into_owned());
            }
        }
    }
    let mut class_files = Vec::new();
    if let Some(arr) = args.get("class_files").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                class_files.push(session.resolve_path(s)?.to_string_lossy().into_owned());
            }
        }
    }
    let restart_frame = args
        .get("restart_frame")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let mut req = json!({});
    if !source_files.is_empty() {
        req["sourceFiles"] = json!(source_files);
    }
    if !class_files.is_empty() {
        req["classFiles"] = json!(class_files);
    }
    if let Some(cp) = args.get("classpath").and_then(Value::as_str) {
        req["classpath"] = json!(cp);
    }

    let resp = active.request("redefineClasses", req).await?;
    let mut body = resp["body"].clone();

    if restart_frame {
        if let DebugRunState::Stopped { thread_id, .. } = active.state {
            if thread_id > 0 {
                if let Ok(frame_id) = resolve_top_frame_id(active, thread_id).await {
                    match active
                        .request("restartFrame", json!({ "frameId": frame_id }))
                        .await
                    {
                        Ok(_) => {
                            active
                                .drain_events_briefly(Duration::from_millis(500))
                                .await;
                            body["frame_restarted"] = json!(true);
                        }
                        Err(err) => {
                            body["frame_restarted"] = json!(false);
                            body["frame_restart_error"] = json!(err.to_string());
                        }
                    }
                }
            }
        }
    }

    let snapshot = session.debug.snapshot(root.as_deref()).await?;
    Ok(json!({
        "redefine": body,
        "debug": snapshot
    }))
}

async fn tool_debug_trace(session: &mut McpSession, args: &Value) -> Result<Value> {
    let root = session.workspace_root().ok().map(Path::to_path_buf);
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required `action`"))?;

    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let mut req = json!({ "action": action });
    if let Some(index) = args.get("index").and_then(Value::as_u64) {
        req["index"] = json!(index);
    }
    if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
        req["limit"] = json!(limit);
    }

    if action == "goto" {
        active.state = DebugRunState::Running;
    }
    let resp = active.request("executionTrace", req).await?;
    let body = resp["body"].clone();

    if action == "goto" {
        active
            .drain_events_briefly(Duration::from_millis(500))
            .await;
        let snapshot = session.debug.snapshot(root.as_deref()).await?;
        return Ok(json!({
            "trace": body,
            "debug": snapshot,
        }));
    }

    Ok(body)
}

async fn tool_debug_runtime_info(session: &mut McpSession, args: &Value) -> Result<Value> {
    let active = session
        .debug
        .active
        .as_mut()
        .ok_or_else(|| anyhow!("no active debug session; call `hyperion_debug_start` first"))?;

    let mut req = json!({});
    if let Some(prefix) = args.get("prefix").and_then(Value::as_str) {
        req["prefix"] = json!(prefix);
    }
    if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
        req["limit"] = json!(limit);
    }
    if let Some(include_threads) = args.get("include_threads").and_then(Value::as_bool) {
        req["includeThreads"] = json!(include_threads);
    }

    let resp = active.request("runtimeInfo", req).await?;
    Ok(resp["body"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Debugging a standalone file used to compile it in place, leaving a
    /// `.class` file per class next to the source.
    #[tokio::test]
    async fn a_standalone_java_file_is_compiled_outside_its_own_directory() {
        if !std::process::Command::new("javac")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("Hello.java");
        std::fs::write(
            &source,
            "public class Hello { public static void main(String[] args) { Greeting.print(); } }\n",
        )
        .expect("write source");
        std::fs::write(
            dir.path().join("Greeting.java"),
            "class Greeting { static void print() { System.out.println(\"hi\"); } }\n",
        )
        .expect("write sibling");

        let class_dir = compile_standalone_java(&source).await.expect("compiles");

        assert_eq!(file_names(dir.path()), ["Greeting.java", "Hello.java"]);
        assert_eq!(file_names(&class_dir), ["Greeting.class", "Hello.class"]);
        let _ = std::fs::remove_dir_all(class_dir);
    }
}
