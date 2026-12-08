// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Debug session state machine.
//!
//! Translates DAP requests into JDWP commands and maintains all debug state:
//! breakpoint mappings, class cache, line tables, and variable reference counters.

mod breakpoints;
mod evaluate;
mod expr;
mod hcr;
mod output;
mod presentation;
mod set_variable;
mod sources;
mod state;
mod step_targets;
mod threads;
mod trace;
mod values;
mod watchpoints;

use std::path::PathBuf;
use std::process::Stdio;

use tokio::sync::mpsc;

use hyperion_jdwp::commands::{self, Command, EventModifier, IdSizes, SUSPEND_ALL, SUSPEND_NONE};
use hyperion_jdwp::error::JdwpError;
use hyperion_jdwp::events::EventSet;
use hyperion_jdwp::replies::{
    self, FieldInfo, JdwpValue, LineTableEntry, Location, MethodInfo, VariableInfo, VmCapabilities,
};
use hyperion_jdwp::JdwpConnection;

use self::expr::is_truthy;
pub use self::output::OutputChunk;
use self::output::{drain_pipe, OutputCapture, OUTPUT_CHANNEL_CAPACITY};
use self::presentation::{jni_sig_to_display, sig_to_tag};
use self::state::{
    BreakpointState, ExceptionState, LastReturnValue, ScopeInfo, StepInTargetInfo, StepIntent,
    TypeCache, VariableState, VirtualSourceCache,
};
use self::trace::{ExecutionTrace, TraceFrame, TraceVariable};

use crate::types::{
    AttachArguments, BreakpointEventBody, Capabilities, ContinueArguments, ContinueResponseBody,
    DisconnectArguments, EvaluateArguments, ExceptionDetails, ExceptionInfoArguments,
    ExceptionInfoResponseBody, ExecutionTraceArguments, InitializeArguments, LaunchArguments,
    PauseArguments, RestartFrameArguments, RuntimeInfoArguments, Scope, ScopesArguments,
    ScopesResponseBody, SetExceptionBreakpointsArguments, Source, StackFrame, StackTraceArguments,
    StackTraceResponseBody, StepArguments, StepInTarget, StepInTargetsArguments,
    StepInTargetsResponseBody, StoppedEventBody, Variable, VariablesArguments,
    VariablesResponseBody,
};

/// Upper bound on re-issued steps for one user step (filtered frames).
const MAX_STEP_HOPS: u32 = 4000;

/// Class signatures no step stops in (JNI form).
const STEP_FILTERED_PREFIXES: &[&str] = &[
    "Ljava/",
    "Ljavax/",
    "Ljdk/",
    "Lsun/",
    "Lcom/sun/",
    "Lkotlin/jvm/internal/",
    "Lkotlin/coroutines/jvm/internal/",
];

fn step_filtered_signature(signature: &str) -> bool {
    STEP_FILTERED_PREFIXES
        .iter()
        .any(|prefix| signature.starts_with(prefix))
}

const JDWP_CONNECT_ATTEMPTS: usize = 20;
const JDWP_CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(-1)
}

fn describe_exit(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("signal {signal}");
        }
    }
    status.code().map_or_else(
        || "an unknown status".to_owned(),
        |code| format!("code {code}"),
    )
}

async fn connect_jdwp_with_retry(host: &str, port: u16) -> Result<JdwpConnection, String> {
    let mut last_error = String::new();

    for attempt in 1..=JDWP_CONNECT_ATTEMPTS {
        match JdwpConnection::connect((host, port)).await {
            Ok(connection) => return Ok(connection),
            Err(error) => {
                last_error = error.to_string();
                tracing::debug!(
                    "JDWP connect attempt {attempt}/{JDWP_CONNECT_ATTEMPTS} to {host}:{port} failed: {error}"
                );
            }
        }

        if attempt < JDWP_CONNECT_ATTEMPTS {
            tokio::time::sleep(JDWP_CONNECT_RETRY_DELAY).await;
        }
    }

    Err(format!(
        "failed to connect to JVM at {host}:{port} after {JDWP_CONNECT_ATTEMPTS} attempts: {last_error}"
    ))
}

/// Core debug session holding the JDWP connection and all state.
pub struct DebugSession {
    /// JDWP connection to the debuggee JVM.
    connection: Option<JdwpConnection>,
    /// Spawned JVM process (for launch mode).
    child: Option<tokio::process::Child>,
    /// Project root for source path resolution.
    project_root: Option<PathBuf>,
    /// Whether lines are 1-based (DAP default).
    lines_start_at1: bool,

    breakpoints: BreakpointState,
    types: TypeCache,
    variables: VariableState,
    exceptions: ExceptionState,

    // ---- Debuggee output forwarding ----
    /// Receiver for stdout/stderr chunks drained from the launched JVM, taken
    /// by the server loop once after `launch` (mirrors `take_event_receiver`).
    output_rx: Option<mpsc::Receiver<OutputChunk>>,
    /// Everything the launched JVM printed, kept for launch-failure reports.
    output_capture: OutputCapture,
    /// Tasks copying the JVM's stdout/stderr; finished when both pipes hit EOF.
    drain_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Exit code of the launched JVM once known.
    exit_code: Option<i32>,
    /// Source roots learned from breakpoint files, for resolving frame paths.
    source_roots: Vec<PathBuf>,
    /// Set when a method call in the debuggee overran its time limit; further
    /// calls are refused because the thread may still be busy.
    invoke_disabled: bool,
    /// Module source roots found by scanning the project (lazily).
    discovered_roots: Option<Vec<PathBuf>>,
    /// Depth of `suspend_stopping_events` calls in flight.
    stop_events_suspended: u32,
    /// False while evaluating a hover: accessor fallbacks must not run code.
    allow_invoke: bool,
    /// Logpoint messages waiting to be sent to the client as `output` events.
    pending_logs: Vec<String>,
    /// Cached `VirtualMachine.CapabilitiesNew` result (for Hot Code Replace).
    vm_capabilities: Option<VmCapabilities>,
    /// Breakpoint update events produced by requests such as `redefineClasses`.
    pending_breakpoint_events: Vec<BreakpointEventBody>,
    /// Classpath provided at launch or attach (used to compile sources during HCR).
    classpath: Option<String>,
    /// Timestamp of session start or last successful Hot Code Replace.
    last_hcr_at: std::time::SystemTime,
    /// Virtual source cache for JDK / dependency frames served via DAP `source`.
    virtual_sources: VirtualSourceCache,
    /// Flight-recorder execution trace & time-travel inspection buffer.
    trace: ExecutionTrace,
}

impl Default for DebugSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DebugSession {
    pub fn new() -> Self {
        Self {
            connection: None,
            child: None,
            project_root: None,
            lines_start_at1: true,
            breakpoints: BreakpointState::default(),
            types: TypeCache::default(),
            variables: VariableState::default(),
            exceptions: ExceptionState::default(),
            output_rx: None,
            output_capture: OutputCapture::default(),
            drain_tasks: Vec::new(),
            exit_code: None,
            source_roots: Vec::new(),
            invoke_disabled: false,
            discovered_roots: None,
            stop_events_suspended: 0,
            allow_invoke: true,
            pending_logs: Vec::new(),
            vm_capabilities: None,
            pending_breakpoint_events: Vec::new(),
            classpath: None,
            last_hcr_at: std::time::SystemTime::now(),
            virtual_sources: VirtualSourceCache::default(),
            trace: ExecutionTrace::default(),
        }
    }

    pub fn conn(&self) -> Result<&JdwpConnection, String> {
        self.connection
            .as_ref()
            .ok_or_else(|| "not connected to debuggee".to_owned())
    }

    fn id_sizes(&self) -> Result<&IdSizes, String> {
        Ok(self.conn()?.id_sizes())
    }

    fn alloc_var_ref(&self) -> u64 {
        self.variables.allocate_reference()
    }

    // ---- Handler: initialize ----

    pub fn handle_initialize(&mut self, args: InitializeArguments) -> Capabilities {
        self.lines_start_at1 = args.lines_start_at1.unwrap_or(true);
        Capabilities::default()
    }

    // ---- Handler: launch ----

    pub async fn handle_launch(&mut self, args: LaunchArguments) -> Result<(), String> {
        self.project_root = args.project_root.map(PathBuf::from);
        self.classpath = args.classpath.clone().filter(|cp| !cp.trim().is_empty());
        self.last_hcr_at = std::time::SystemTime::now();
        self.exit_code = None;

        // Build the classpath.
        let classpath = args.classpath.clone().unwrap_or_default();

        // Find a free port for JDWP.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("failed to find free port: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        drop(listener);

        let cwd = args.cwd.as_deref().unwrap_or(".");

        let build_command = |java: &std::ffi::OsStr| {
            let mut cmd = tokio::process::Command::new(java);
            cmd.current_dir(cwd);
            // Kill the debuggee if the `Child` is ever dropped without an
            // explicit `disconnect` (client crash, task abort, etc.) — otherwise
            // it's orphaned and keeps running forever since tokio does not kill
            // child processes on drop by default.
            cmd.kill_on_drop(true);

            if let Some(env) = &args.env {
                cmd.envs(env);
            }

            // JVM args (before main class).
            if let Some(jvm_args) = &args.jvm_args {
                cmd.args(jvm_args);
            }

            // JDWP agent.
            cmd.arg(format!(
                "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{port}"
            ));

            // Classpath.
            if !classpath.is_empty() {
                cmd.arg("-cp").arg(&classpath);
            }

            // Main class.
            cmd.arg(&args.main_class);

            // Program args.
            if let Some(program_args) = &args.args {
                cmd.args(program_args);
            }

            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        };

        tracing::info!(
            "launching JVM: java ... -agentlib:jdwp=...address=127.0.0.1:{port} {} {} (cwd {cwd})",
            if classpath.is_empty() {
                ""
            } else {
                "-cp <classpath>"
            },
            args.main_class
        );

        let mut child = match build_command(std::ffi::OsStr::new("java")).spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // No `java` on PATH: fall back to JAVA_HOME before giving up.
                let from_java_home = std::env::var_os("JAVA_HOME")
                    .map(|home| PathBuf::from(home).join("bin").join("java"))
                    .filter(|path| path.is_file());
                let Some(java) = from_java_home else {
                    return Err(format!(
                        "failed to start the JVM: `java` was not found on PATH and JAVA_HOME is \
                         not set to a JDK ({error})"
                    ));
                };
                build_command(java.as_os_str())
                    .spawn()
                    .map_err(|e| format!("failed to start the JVM {}: {e}", java.display()))?
            }
            Err(error) => {
                return Err(format!(
                    "failed to start the JVM (working directory {cwd}): {error}"
                ));
            }
        };

        // Drain the debuggee's stdout/stderr in the background. Without this,
        // once the OS pipe buffer fills up (a few tens of KB — trivial for a
        // program that logs a lot), the JVM blocks on its next `write` and the
        // whole debug session appears to hang, even though JDWP itself is
        // fine. Each chunk is both logged and forwarded on `output_tx` so the
        // server loop can turn it into a DAP `output` event (see
        // `take_output_receiver`). A bounded channel caps memory use, while
        // the drain tasks use `try_send` so a slow/absent client cannot apply
        // backpressure to the JVM through a full OS pipe. The same text is kept
        // in `capture` so a JVM that dies before the debugger connects can be
        // reported with what it actually printed.
        let (output_tx, output_rx) = mpsc::channel::<OutputChunk>(OUTPUT_CHANNEL_CAPACITY);
        self.output_rx = Some(output_rx);
        self.output_capture = OutputCapture::default();
        self.drain_tasks.clear();
        if let Some(stdout) = child.stdout.take() {
            self.drain_tasks.push(tokio::spawn(drain_pipe(
                stdout,
                "stdout",
                output_tx.clone(),
                self.output_capture.clone(),
            )));
        }
        if let Some(stderr) = child.stderr.take() {
            self.drain_tasks.push(tokio::spawn(drain_pipe(
                stderr,
                "stderr",
                output_tx,
                self.output_capture.clone(),
            )));
        }

        self.child = Some(child);

        match self.connect_to_launched_jvm(port).await {
            Ok(connection) => {
                tracing::info!("connected to JVM JDWP agent on port {port}");
                self.connection = Some(connection);
                Ok(())
            }
            Err(message) => {
                tracing::error!("launch failed: {message}");
                // Nothing will consume the output channel after a failed launch.
                self.output_rx = None;
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill().await;
                }
                Err(message)
            }
        }
    }

    /// Connect to the JDWP agent of the JVM this session just spawned. Unlike
    /// a plain retry loop this notices the JVM dying (bad main class flags,
    /// unsupported class file version, invalid options, ...) and reports what
    /// it printed instead of waiting out the retries.
    async fn connect_to_launched_jvm(&mut self, port: u16) -> Result<JdwpConnection, String> {
        let mut last_error = String::new();
        for attempt in 1..=JDWP_CONNECT_ATTEMPTS {
            match JdwpConnection::connect(("127.0.0.1", port)).await {
                Ok(connection) => return Ok(connection),
                Err(error) => {
                    last_error = error.to_string();
                    tracing::debug!(
                        "JDWP connect attempt {attempt}/{JDWP_CONNECT_ATTEMPTS} to port {port} failed: {error}"
                    );
                }
            }
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    self.exit_code = Some(exit_code_of(status));
                    self.finish_output().await;
                    let printed = self.output_capture.text();
                    let printed = printed.trim();
                    return Err(if printed.is_empty() {
                        format!(
                            "the JVM exited with {} before the debugger could connect, and printed nothing",
                            describe_exit(status)
                        )
                    } else {
                        format!(
                            "the JVM exited with {} before the debugger could connect:\n{printed}",
                            describe_exit(status)
                        )
                    });
                }
            }
            if attempt < JDWP_CONNECT_ATTEMPTS {
                tokio::time::sleep(JDWP_CONNECT_RETRY_DELAY).await;
            }
        }
        Err(format!(
            "failed to connect to the JVM's debug agent on port {port} after {JDWP_CONNECT_ATTEMPTS} attempts: {last_error}"
        ))
    }

    /// Wait (bounded) for the debuggee's output pipes to reach EOF so every
    /// line it printed has been forwarded or captured.
    pub async fn finish_output(&mut self) {
        for task in std::mem::take(&mut self.drain_tasks) {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
        }
    }

    /// Exit code of the launched JVM, waiting briefly for it to finish.
    /// `None` for an attached session, where the process is not ours.
    pub async fn wait_exit_code(&mut self) -> Option<i32> {
        if let Some(code) = self.exit_code {
            return Some(code);
        }
        let child = self.child.as_mut()?;
        let status = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
            .await
            .ok()?
            .ok()?;
        let code = exit_code_of(status);
        self.exit_code = Some(code);
        Some(code)
    }

    // ---- Handler: terminate ----

    /// Ask the debuggee to stop. The resulting `exited`/`terminated` events
    /// arrive through the normal JDWP/process channels.
    pub async fn handle_terminate(&mut self) -> Result<(), String> {
        if let Some(child) = self.child.as_mut() {
            child
                .start_kill()
                .map_err(|e| format!("failed to terminate the debuggee: {e}"))?;
            return Ok(());
        }
        let conn = self.conn()?;
        // Attached: the process is not ours to kill, but the VM can be told to exit.
        let _ = conn.send_command(Command::vm_exit(143)).await;
        Ok(())
    }

    // ---- Handler: attach ----

    pub async fn handle_attach(&mut self, args: AttachArguments) -> Result<(), String> {
        self.project_root = args.project_root.map(PathBuf::from);
        self.classpath = args.classpath.clone().filter(|cp| !cp.trim().is_empty());
        self.last_hcr_at = std::time::SystemTime::now();

        let conn = connect_jdwp_with_retry(&args.host, args.port).await?;

        tracing::info!("attached to JVM at {}:{}", args.host, args.port);
        self.connection = Some(conn);
        Ok(())
    }

    // ---- Handler: configurationDone ----

    pub async fn handle_configuration_done(&self) -> Result<(), String> {
        // Resume all threads — the JVM was launched with suspend=y.
        self.conn()?
            .send_command(Command::vm_resume())
            .await
            .map_err(|e| format!("failed to resume VM: {e}"))?;
        Ok(())
    }

    fn clear_frame_caches(&mut self) {
        self.variables.scopes.clear();
        self.variables.cached.clear();
        self.variables.objects.clear();
        self.variables.step_in_targets.clear();
    }

    // ---- Handler: continue ----

    pub async fn handle_continue(
        &mut self,
        _args: ContinueArguments,
    ) -> Result<ContinueResponseBody, String> {
        self.trace.exit_time_travel();
        // A step that a breakpoint interrupted is still armed in the VM: left
        // there it would stop the program again at the end of that step.
        self.forget_step().await;
        self.variables.last_return_value = None;
        self.clear_frame_caches();
        self.conn()?
            .send_command(Command::vm_resume())
            .await
            .map_err(|e| format!("failed to resume: {e}"))?;
        Ok(ContinueResponseBody {
            all_threads_continued: true,
        })
    }

    // ---- Flight-recorder time-travel & runtime introspection ----

    /// Capture the current stopped thread's stack frames and top-frame local
    /// variables into the flight-recorder trace buffer. Non-fatal if JDWP
    /// inspection fails (e.g. thread resumed or VM shutting down).
    pub async fn record_trace_snapshot(
        &mut self,
        thread_id: u64,
        reason: &str,
        description: Option<&str>,
    ) {
        self.trace.exit_time_travel();
        let Ok(stack) = self
            .handle_stack_trace(StackTraceArguments {
                thread_id,
                start_frame: Some(0),
                levels: Some(24),
            })
            .await
        else {
            return;
        };

        let trace_frames: Vec<TraceFrame> = stack
            .stack_frames
            .iter()
            .map(|f| TraceFrame {
                name: f.name.clone(),
                source_name: f.source.as_ref().and_then(|s| s.name.clone()),
                source_path: f.source.as_ref().and_then(|s| s.path.clone()),
                source_reference: f.source.as_ref().and_then(|s| s.source_reference),
                line: f.line,
                column: f.column,
                presentation_hint: f.presentation_hint.clone(),
            })
            .collect();

        let mut trace_locals = Vec::new();
        if let Some(top_frame) = stack.stack_frames.first() {
            if let Ok(scopes) = self.handle_scopes(ScopesArguments {
                frame_id: top_frame.id,
            }) {
                if let Some(locals_scope) = scopes.scopes.first() {
                    if let Ok(vars) = self
                        .handle_variables(VariablesArguments {
                            variables_reference: locals_scope.variables_reference,
                            start: None,
                            count: Some(48),
                        })
                        .await
                    {
                        for v in vars.variables.into_iter().take(48) {
                            trace_locals.push(TraceVariable {
                                name: v.name,
                                value: v.value,
                                var_type: v.type_,
                            });
                        }
                    }
                }
            }
        }

        self.trace.record(
            thread_id,
            reason.to_owned(),
            description.map(str::to_owned),
            trace_frames,
            trace_locals,
        );
    }

    /// Handle DAP `stepBack` by rewinding one recorded snapshot in the flight recorder.
    pub fn handle_step_back(&mut self) -> Result<StoppedEventBody, String> {
        let total = self.trace.len();
        let (idx, snap) = self.trace.step_back()?;
        let desc = format!(
            "⏪ Time-travel snapshot #{idx}/{total} ({}:{})",
            snap.frame_name, snap.line
        );
        Ok(StoppedEventBody {
            reason: "step".to_owned(),
            thread_id: Some(snap.thread_id),
            all_threads_stopped: Some(true),
            description: Some(desc.clone()),
            text: Some(desc),
        })
    }

    /// Handle DAP `reverseContinue` by jumping to the previous breakpoint/exception snapshot.
    pub fn handle_reverse_continue(&mut self) -> Result<StoppedEventBody, String> {
        let total = self.trace.len();
        let (idx, snap) = self.trace.reverse_continue()?;
        let desc = format!(
            "⏪ Rewound to snapshot #{idx}/{total} ({} at {}:{})",
            snap.reason, snap.frame_name, snap.line
        );
        Ok(StoppedEventBody {
            reason: "step".to_owned(),
            thread_id: Some(snap.thread_id),
            all_threads_stopped: Some(true),
            description: Some(desc.clone()),
            text: Some(desc),
        })
    }

    /// If currently inspecting a historical trace snapshot, step forward one
    /// snapshot and return the resulting `StoppedEventBody`. Returns `None`
    /// when already at the live tip (caller should perform a real JDWP step).
    pub fn try_step_forward_in_trace(&mut self) -> Option<StoppedEventBody> {
        let total = self.trace.len();
        let (idx, snap, back_live) = self.trace.step_forward()?;
        let desc = if back_live {
            format!("▶ Returned to live execution (snapshot #{idx}/{total})")
        } else {
            format!(
                "⏩ Time-travel snapshot #{idx}/{total} ({}:{})",
                snap.frame_name, snap.line
            )
        };
        Some(StoppedEventBody {
            reason: "step".to_owned(),
            thread_id: Some(snap.thread_id),
            all_threads_stopped: Some(true),
            description: Some(desc.clone()),
            text: Some(desc),
        })
    }

    /// Handle additive DAP `executionTrace` request (`list` | `goto` | `clear` | `summary`).
    pub fn handle_execution_trace(
        &mut self,
        args: ExecutionTraceArguments,
    ) -> Result<(serde_json::Value, Option<StoppedEventBody>), String> {
        let action = args.action.as_deref().unwrap_or("list");
        match action {
            "clear" => {
                self.trace.clear();
                Ok((
                    serde_json::json!({
                        "total": 0,
                        "cursor": serde_json::Value::Null,
                        "isTimeTraveling": false,
                        "entries": [],
                    }),
                    None,
                ))
            }
            "goto" => {
                let target = args
                    .index
                    .ok_or_else(|| "executionTrace action 'goto' requires `index`".to_owned())?;
                let total = self.trace.len();
                let (pos, snap, is_live) = self.trace.goto(target)?;
                let thread_id = snap.thread_id;
                let frame_name = snap.frame_name.clone();
                let line = snap.line;
                let desc = if is_live {
                    format!("▶ Returned to live execution (snapshot #{pos}/{total})")
                } else {
                    format!("⏪ Time-travel snapshot #{pos}/{total} ({frame_name}:{line})")
                };
                let stopped = StoppedEventBody {
                    reason: "step".to_owned(),
                    thread_id: Some(thread_id),
                    all_threads_stopped: Some(true),
                    description: Some(desc.clone()),
                    text: Some(desc),
                };
                let body = serde_json::json!({
                    "total": total,
                    "cursor": pos,
                    "isTimeTraveling": self.trace.is_time_traveling(),
                    "active": {
                        "index": pos,
                        "frameName": frame_name,
                        "line": line,
                        "threadId": thread_id,
                    },
                });
                Ok((body, Some(stopped)))
            }
            "summary" => Ok((
                serde_json::json!({
                    "total": self.trace.len(),
                    "cursor": self.trace.active_position(),
                    "isTimeTraveling": self.trace.is_time_traveling(),
                }),
                None,
            )),
            _ => {
                let limit = args.limit.unwrap_or(50);
                let entries = self.trace.list_entries(limit);
                Ok((
                    serde_json::json!({
                        "total": self.trace.len(),
                        "cursor": self.trace.active_position(),
                        "isTimeTraveling": self.trace.is_time_traveling(),
                        "entries": entries,
                    }),
                    None,
                ))
            }
        }
    }

    /// Handle additive DAP `runtimeInfo` request: query live JVM loaded classes
    /// (optionally filtered by package/class prefix) plus thread/deadlock state
    /// to enrich static analysis and security reachability with runtime reality.
    pub async fn handle_runtime_info(
        &mut self,
        args: RuntimeInfoArguments,
    ) -> Result<serde_json::Value, String> {
        let conn = self.conn()?;
        let id_sizes = *conn.id_sizes();
        let limit = args.limit.unwrap_or(200).clamp(1, 5_000);
        let prefix = args
            .prefix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let reply = conn
            .send_command(Command::vm_all_classes_with_generic())
            .await
            .map_err(|e| format!("failed to query loaded JVM classes: {e}"))?;
        let mut data = reply.data;
        let all_classes = replies::parse_all_classes_with_generic(&mut data, &id_sizes)
            .map_err(|e| format!("failed to parse loaded classes: {e}"))?;

        let total_loaded = all_classes.len();
        let mut app_classes = Vec::new();
        for cls in all_classes {
            let fqn = jni_sig_to_display(&cls.signature);
            if let Some(pfx) = prefix {
                if !fqn.starts_with(pfx) {
                    continue;
                }
            } else if fqn.starts_with("java.")
                || fqn.starts_with("javax.")
                || fqn.starts_with("jdk.")
                || fqn.starts_with("sun.")
                || fqn.starts_with("com.sun.")
                || fqn.starts_with('[')
            {
                continue;
            }
            app_classes.push(fqn);
            if app_classes.len() >= limit {
                break;
            }
        }
        app_classes.sort();
        app_classes.dedup();

        let threads_info = if args.include_threads.unwrap_or(true) {
            self.handle_threads().await.ok()
        } else {
            None
        };

        let deadlocks = threads_info
            .as_ref()
            .map(|t| t.deadlocks.clone())
            .unwrap_or_default();
        let contended_threads: Vec<serde_json::Value> = threads_info
            .as_ref()
            .map(|t| {
                t.threads
                    .iter()
                    .filter(|th| th.contended_monitor.is_some() || th.deadlocked == Some(true))
                    .map(|th| {
                        serde_json::json!({
                            "id": th.id,
                            "name": th.name,
                            "status": th.status,
                            "contendedMonitor": th.contended_monitor,
                            "deadlocked": th.deadlocked.unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let threads: Vec<serde_json::Value> = threads_info
            .as_ref()
            .map(|t| {
                t.threads
                    .iter()
                    .map(|th| {
                        serde_json::json!({
                            "id": th.id,
                            "name": th.name,
                            "status": th.status,
                            "contendedMonitor": th.contended_monitor,
                            "deadlocked": th.deadlocked.unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(serde_json::json!({
            "totalLoadedClasses": total_loaded,
            "matchedClassesCount": app_classes.len(),
            "loadedClasses": app_classes,
            "traceSnapshots": self.trace.len(),
            "isTimeTraveling": self.trace.is_time_traveling(),
            "deadlocks": deadlocks,
            "contendedThreads": contended_threads,
            "threads": threads,
            "threadCount": threads_info.as_ref().map_or(0, |t| t.threads.len()),
        }))
    }

    // ---- Handler: pause ----

    /// Suspend all threads in the running debuggee VM and return the thread ID
    /// to report in the resulting DAP `stopped` event.
    pub async fn handle_pause(&mut self, args: PauseArguments) -> Result<u64, String> {
        self.forget_step().await;
        self.variables.last_return_value = None;
        self.clear_frame_caches();
        self.conn()?
            .send_command(Command::vm_suspend())
            .await
            .map_err(|e| format!("failed to pause VM: {e}"))?;

        if args.thread_id != 0 {
            return Ok(args.thread_id);
        }
        let threads = self.handle_threads().await?;
        let chosen = threads
            .threads
            .iter()
            .find(|t| t.name == "main")
            .or_else(|| threads.threads.first())
            .map_or(0, |t| t.id);
        Ok(chosen)
    }

    // ---- Handler: restartFrame (Drop Frame) ----

    /// Pop the specified stack frame (and any frames above it) via JDWP
    /// `StackFrame.PopFrames`, leaving the thread suspended right at the
    /// caller's invoke instruction so execution can re-enter the method
    /// (including newly hot-swapped bytecode after Hot Code Replace).
    ///
    /// Returns the `thread_id` whose frame was restarted so the caller can
    /// emit a DAP `stopped` event with `reason: "restart"`.
    pub async fn handle_restart_frame(
        &mut self,
        args: RestartFrameArguments,
    ) -> Result<u64, String> {
        let scope = *self
            .variables
            .scopes
            .get(&args.frame_id)
            .ok_or_else(|| format!("unknown frame id {}", args.frame_id))?;

        let caps = self.vm_capabilities().await?;
        if !caps.can_pop_frames {
            return Err("target JVM does not support PopFrames (canPopFrames=false)".to_owned());
        }

        let id_sizes = *self.id_sizes()?;
        self.forget_step().await;
        self.variables.last_return_value = None;

        self.conn()?
            .send_command(Command::stack_frame_pop_frames(
                scope.thread_id,
                scope.frame_id,
                &id_sizes,
            ))
            .await
            .map_err(format_pop_frames_error)?;

        self.clear_frame_caches();
        Ok(scope.thread_id)
    }

    // ---- Handler: stepInTargets ----

    /// Return the selectable method/constructor call targets on the stopped
    /// source line of `args.frame_id`.
    pub async fn handle_step_in_targets(
        &mut self,
        args: StepInTargetsArguments,
    ) -> Result<StepInTargetsResponseBody, String> {
        let scope = *self
            .variables
            .scopes
            .get(&args.frame_id)
            .ok_or_else(|| format!("unknown frame id {}", args.frame_id))?;

        let location = Location {
            type_tag: 1,
            class_id: scope.class_id,
            method_id: scope.method_id,
            index: scope.code_index,
        };
        let (_method_name, source, line) = self.resolve_frame_info(&location).await;
        let Some(path) = source.and_then(|s| s.path) else {
            return Ok(StepInTargetsResponseBody {
                targets: Vec::new(),
            });
        };
        if line == 0 {
            return Ok(StepInTargetsResponseBody {
                targets: Vec::new(),
            });
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Ok(StepInTargetsResponseBody {
                targets: Vec::new(),
            });
        };
        let Some(source_line) = content.lines().nth((line - 1) as usize) else {
            return Ok(StepInTargetsResponseBody {
                targets: Vec::new(),
            });
        };

        let parsed = step_targets::extract_call_targets(source_line);
        let mut targets = Vec::with_capacity(parsed.len());
        for call in parsed {
            let id = self.alloc_var_ref();
            self.variables.step_in_targets.insert(
                id,
                StepInTargetInfo {
                    method_name: call.method_name,
                    is_constructor: call.is_constructor,
                },
            );
            targets.push(StepInTarget {
                id,
                label: call.label,
                line: Some(line),
                column: Some(call.column),
                end_line: Some(line),
                end_column: Some(call.end_column),
            });
        }

        Ok(StepInTargetsResponseBody { targets })
    }

    /// Drop the step in progress and its JDWP requests.
    pub async fn forget_step(&mut self) {
        self.breakpoints.step = None;
        if let Err(error) = self.clear_active_step_request().await {
            tracing::warn!("{error}");
        }
        if let Err(error) = self.clear_active_method_exit_request().await {
            tracing::warn!("{error}");
        }
    }

    // ---- Handler: next (step over) ----

    pub async fn handle_next(&mut self, args: StepArguments) -> Result<(), String> {
        self.do_step(args.thread_id, commands::STEP_DEPTH_OVER, None)
            .await
    }

    // ---- Handler: stepIn ----

    pub async fn handle_step_in(&mut self, args: StepArguments) -> Result<(), String> {
        let target_method = match args.target_id {
            Some(tid) => {
                let info = self
                    .variables
                    .step_in_targets
                    .get(&tid)
                    .cloned()
                    .ok_or_else(|| format!("unknown stepIn targetId {tid}"))?;
                let _ = info.is_constructor;
                Some(info.method_name)
            }
            None => None,
        };
        self.do_step(args.thread_id, commands::STEP_DEPTH_INTO, target_method)
            .await
    }

    // ---- Handler: stepOut ----

    pub async fn handle_step_out(&mut self, args: StepArguments) -> Result<(), String> {
        self.do_step(args.thread_id, commands::STEP_DEPTH_OUT, None)
            .await
    }

    async fn do_step(
        &mut self,
        thread_id: u64,
        depth: i32,
        target_method: Option<String>,
    ) -> Result<(), String> {
        self.variables.last_return_value = None;
        // The step starts in the frame the user is looking at; when that frame
        // is itself filtered (stopped inside the JDK) nothing is filtered.
        let top_loc = self.top_frame_location(thread_id).await;
        let (filtering, start_class_id, start_method_id, start_line) = match top_loc {
            Some(location) => {
                let filtered = self.frame_is_filtered(&location).await;
                let (_, _, line) = self.resolve_frame_info(&location).await;
                (
                    !filtered,
                    Some(location.class_id),
                    Some(location.method_id),
                    (line > 0).then_some(line),
                )
            }
            None => (true, None, None, None),
        };
        self.breakpoints.step = Some(StepIntent {
            thread_id,
            depth,
            hops: 0,
            filtering,
            leaving_filtered: false,
            target_method,
            start_class_id,
            start_method_id,
            start_line,
        });
        self.arm_step(thread_id, depth).await?;

        // Capture method return values during step-over and step-out so they
        // appear as `<return value>` in Locals on the next stop.
        if matches!(depth, commands::STEP_DEPTH_OVER | commands::STEP_DEPTH_OUT) {
            if let Err(err) = self.arm_method_exit_capture(thread_id).await {
                tracing::debug!("method return value capture unavailable: {err}");
            }
        } else {
            let _ = self.clear_active_method_exit_request().await;
        }

        // Resume all threads to execute the step.
        // Using vm_resume() instead of thread_resume() avoids deadlocks when
        // other threads are suspended from SUSPEND_ALL breakpoints.
        self.clear_frame_caches();
        self.conn()?
            .send_command(Command::vm_resume())
            .await
            .map_err(|e| format!("failed to resume VM: {e}"))?;

        Ok(())
    }

    /// Install the (single) JDWP step request of `thread_id`.
    async fn arm_step(&mut self, thread_id: u64, depth: i32) -> Result<(), String> {
        let id_sizes = *self.id_sizes()?;

        // Clear any previous step request — JDWP only allows one step per thread.
        self.clear_active_step_request().await?;

        let modifier = EventModifier::Step {
            thread_id,
            size: commands::STEP_SIZE_LINE,
            depth,
        };
        let cmd = Command::event_request_set(
            commands::EVENT_KIND_SINGLE_STEP,
            SUSPEND_ALL,
            &[modifier],
            &id_sizes,
        );
        let reply = self
            .conn()?
            .send_command(cmd)
            .await
            .map_err(|e| format!("failed to set step: {e}"))?;
        let mut data = reply.data;
        let request_id = replies::parse_event_request_set(&mut data).map_err(|e| e.to_string())?;
        self.breakpoints.active_step_request = Some(request_id);
        Ok(())
    }

    /// Arm a non-suspending `MethodExitWithReturnValue` request for `thread_id`
    /// while stepping over/out so the most recent non-void user method return
    /// value is surfaced in Locals on the next stop.
    async fn arm_method_exit_capture(&mut self, thread_id: u64) -> Result<(), String> {
        let id_sizes = *self.id_sizes()?;
        self.clear_active_method_exit_request().await?;
        let cmd = Command::event_request_set(
            commands::EVENT_KIND_METHOD_EXIT_WITH_RETURN_VALUE,
            SUSPEND_NONE,
            &[EventModifier::ThreadOnly(thread_id)],
            &id_sizes,
        );
        let reply = self
            .conn()?
            .send_command(cmd)
            .await
            .map_err(|e| format!("failed to set method-exit request: {e}"))?;
        let mut data = reply.data;
        let request_id = replies::parse_event_request_set(&mut data).map_err(|e| e.to_string())?;
        self.breakpoints.active_method_exit_request = Some(request_id);
        Ok(())
    }

    /// Clear any active `MethodExitWithReturnValue` request.
    pub async fn clear_active_method_exit_request(&mut self) -> Result<(), String> {
        let Some(request_id) = self.breakpoints.active_method_exit_request else {
            return Ok(());
        };
        let command = Command::event_request_clear(
            commands::EVENT_KIND_METHOD_EXIT_WITH_RETURN_VALUE,
            request_id,
        );
        self.conn()?
            .send_command(command)
            .await
            .map_err(|error| format!("failed to clear method-exit request: {error}"))?;
        self.breakpoints.active_method_exit_request = None;
        Ok(())
    }

    /// Record a non-void return value from a user-code method exit while stepping.
    pub async fn record_method_exit(
        &mut self,
        thread_id: u64,
        location: &Location,
        value: JdwpValue,
    ) {
        if matches!(value, JdwpValue::Void) {
            return;
        }
        if let Some(signature) = self.get_class_signature(location.class_id).await {
            if step_filtered_signature(&signature) {
                return;
            }
        }
        let method_name = self
            .get_methods(location.class_id)
            .await
            .and_then(|ms| {
                ms.into_iter()
                    .find(|m| m.method_id == location.method_id)
                    .map(|m| m.name)
            })
            .unwrap_or_else(|| "<method>".to_owned());
        self.variables.last_return_value = Some(LastReturnValue {
            thread_id,
            method_name,
            value,
        });
    }

    async fn top_frame_location(&self, thread_id: u64) -> Option<Location> {
        let id_sizes = *self.id_sizes().ok()?;
        let reply = self
            .conn()
            .ok()?
            .send_command(Command::thread_frames(
                thread_id,
                0,
                1,
                id_sizes.object_id_size,
            ))
            .await
            .ok()?;
        let mut data = reply.data;
        replies::parse_thread_frames(&mut data, &id_sizes)
            .ok()?
            .into_iter()
            .next()
            .map(|frame| frame.location)
    }

    /// Frames a step never stops in: JDK and Kotlin runtime internals, and
    /// frames without a source file or line (lambda proxies, generated code).
    async fn frame_is_filtered(&mut self, location: &Location) -> bool {
        if let Some(signature) = self.get_class_signature(location.class_id).await {
            if step_filtered_signature(&signature) {
                return true;
            }
        }
        if self.source_file_of(location.class_id).await.is_none() {
            return true;
        }
        let (_, _, line) = self.resolve_frame_info(location).await;
        line == 0
    }

    /// A step event arrived: if it landed in a filtered frame (or a non-target
    /// callee during `stepIn(targetId)`), keep going (arming the next step) and
    /// return true; false means the stop is real.
    ///
    /// Step-into leaves a filtered callee (`Double.valueOf`) with a step-out
    /// and then steps into again from the caller, so the next user call on
    /// the line is entered. Step-over/out that ends in a filtered caller (the
    /// JDK frame that invoked a lambda) steps into it until user code runs
    /// again, which is the next lambda call or the end of the loop.
    pub async fn step_continues(&mut self, thread_id: u64) -> bool {
        let Some(mut intent) = self
            .breakpoints
            .step
            .clone()
            .filter(|i| i.thread_id == thread_id)
        else {
            let _ = self.clear_active_method_exit_request().await;
            return false;
        };
        if !intent.filtering || intent.hops >= MAX_STEP_HOPS {
            self.breakpoints.step = None;
            let _ = self.clear_active_method_exit_request().await;
            return false;
        }
        let Some(location) = self.top_frame_location(thread_id).await else {
            self.breakpoints.step = None;
            let _ = self.clear_active_method_exit_request().await;
            return false;
        };
        let filtered = self.frame_is_filtered(&location).await;

        let next_depth = if let Some(target_method) = intent.target_method.as_deref() {
            if filtered {
                intent.leaving_filtered = true;
                commands::STEP_DEPTH_OUT
            } else {
                let (method_name, _, line) = self.resolve_frame_info(&location).await;
                let in_start_frame = intent.start_class_id == Some(location.class_id)
                    && intent.start_method_id == Some(location.method_id);
                if in_start_frame {
                    if intent.leaving_filtered && intent.start_line == Some(line) {
                        intent.leaving_filtered = false;
                        commands::STEP_DEPTH_INTO
                    } else {
                        self.breakpoints.step = None;
                        let _ = self.clear_active_method_exit_request().await;
                        return false;
                    }
                } else if method_name == target_method {
                    self.breakpoints.step = None;
                    let _ = self.clear_active_method_exit_request().await;
                    return false;
                } else {
                    intent.leaving_filtered = true;
                    commands::STEP_DEPTH_OUT
                }
            }
        } else if filtered {
            if intent.depth == commands::STEP_DEPTH_INTO {
                intent.leaving_filtered = true;
                commands::STEP_DEPTH_OUT
            } else {
                commands::STEP_DEPTH_INTO
            }
        } else if intent.depth == commands::STEP_DEPTH_INTO && intent.leaving_filtered {
            intent.leaving_filtered = false;
            commands::STEP_DEPTH_INTO
        } else {
            self.breakpoints.step = None;
            let _ = self.clear_active_method_exit_request().await;
            return false;
        };

        intent.hops += 1;
        self.breakpoints.step = Some(intent);
        if let Err(error) = self.arm_step(thread_id, next_depth).await {
            tracing::warn!("{error}");
            self.breakpoints.step = None;
            let _ = self.clear_active_method_exit_request().await;
            return false;
        }
        true
    }

    /// Clear the active JDWP step request after its event, before execution resumes.
    /// JDWP step requests remain active until explicitly cleared.
    pub async fn clear_active_step_request(&mut self) -> Result<(), String> {
        let Some(request_id) = self.breakpoints.active_step_request else {
            return Ok(());
        };
        let command = Command::event_request_clear(commands::EVENT_KIND_SINGLE_STEP, request_id);
        self.conn()?
            .send_command(command)
            .await
            .map_err(|error| format!("failed to clear step request: {error}"))?;
        self.breakpoints.active_step_request = None;
        Ok(())
    }

    /// Decide whether a breakpoint hit stops the program: its condition must
    /// hold, then its hit condition must accept the hit count, and a logpoint
    /// logs instead of stopping. Returns `false` to auto-resume.
    pub async fn should_stop_for_breakpoint(&mut self, request_id: u32, thread_id: u64) -> bool {
        if let Some(condition) = self.breakpoints.conditions.get(&request_id).cloned() {
            match self.evaluate_in_top_frame(thread_id, &condition).await {
                Some(Ok(result)) => {
                    if !is_truthy(&result) {
                        return false;
                    }
                }
                // No frame to evaluate against, or the evaluation failed:
                // stop so the user can see what is wrong.
                Some(Err(e)) => {
                    tracing::debug!("condition evaluation failed: {e}, stopping anyway");
                    return true;
                }
                None => return true,
            }
        }

        let Some((hit_condition, log_message, hits)) = self.count_hit(request_id) else {
            return true;
        };
        if let Some(hit_condition) = hit_condition {
            if !hit_condition_met(&hit_condition, hits) {
                return false;
            }
        }
        if let Some(message) = log_message {
            let text = self.render_log_message(thread_id, &message).await;
            self.pending_logs.push(format!("{text}\n"));
            return false;
        }
        true
    }

    /// Count one hit of the breakpoint entry owning `request_id`; returns its
    /// hit condition, log message and the new count.
    fn count_hit(&mut self, request_id: u32) -> Option<(Option<String>, Option<String>, u64)> {
        let entry = self
            .breakpoints
            .sources
            .values_mut()
            .flat_map(|source| source.entries.iter_mut())
            .find(|entry| entry.request_ids.contains(&request_id))?;
        entry.hits += 1;
        if entry.hit_condition.is_none() && entry.log_message.is_none() {
            return None;
        }
        Some((
            entry.hit_condition.clone(),
            entry.log_message.clone(),
            entry.hits,
        ))
    }

    /// Logpoint messages produced since the last call.
    pub fn take_pending_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_logs)
    }

    /// Breakpoint change events queued by requests (such as `redefineClasses`).
    pub fn take_pending_breakpoint_events(&mut self) -> Vec<BreakpointEventBody> {
        std::mem::take(&mut self.pending_breakpoint_events)
    }

    /// Replace each `{expression}` of a logpoint message with its value in the
    /// top frame of the thread that hit the breakpoint. Supports `{{` and `}}`
    /// for literal braces, and ignores `}` inside quoted string/char literals.
    async fn render_log_message(&mut self, thread_id: u64, message: &str) -> String {
        let mut out = String::new();
        for segment in split_log_message(message) {
            match segment {
                LogSegment::Literal(text) => out.push_str(text),
                LogSegment::Expr(expression) => {
                    let trimmed = expression.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match self.evaluate_in_top_frame(thread_id, trimmed).await {
                        Some(Ok(value)) => out.push_str(format_log_value(&value)),
                        Some(Err(error)) => {
                            out.push('<');
                            out.push_str(&error);
                            out.push('>');
                        }
                        None => out.push_str("<no frame>"),
                    }
                }
            }
        }
        out
    }

    /// Evaluate `expression` in the top frame of `thread_id`. `None` when the
    /// frame cannot be fetched.
    async fn evaluate_in_top_frame(
        &mut self,
        thread_id: u64,
        expression: &str,
    ) -> Option<Result<String, String>> {
        let id_sizes = *self.id_sizes().ok()?;
        let reply = self
            .conn()
            .ok()?
            .send_command(Command::thread_frames(
                thread_id,
                0,
                1,
                id_sizes.object_id_size,
            ))
            .await
            .ok()?;
        let mut data = reply.data;
        let frame = replies::parse_thread_frames(&mut data, &id_sizes)
            .ok()?
            .into_iter()
            .next()?;

        // Register a temporary scope for this frame so evaluate can use it.
        let temp_frame_id = self.alloc_var_ref();
        self.variables.scopes.insert(
            temp_frame_id,
            ScopeInfo {
                thread_id,
                frame_id: frame.frame_id,
                class_id: frame.location.class_id,
                method_id: frame.location.method_id,
                code_index: frame.location.index,
                depth: 0,
            },
        );
        let result = self
            .handle_evaluate(EvaluateArguments {
                expression: expression.to_owned(),
                frame_id: Some(temp_frame_id),
                context: Some("watch".to_owned()),
            })
            .await;
        self.variables.scopes.remove(&temp_frame_id);
        Some(result.map(|body| body.result))
    }

    // ---- Handler: setExceptionBreakpoints ----

    pub async fn handle_set_exception_breakpoints(
        &mut self,
        args: SetExceptionBreakpointsArguments,
    ) -> Result<(), String> {
        // Clear any previously registered exception event request(s) before
        // installing new ones — JDWP has no "update filters" operation, and
        // draining into an owned Vec first avoids holding a borrow of
        // `self.exceptions.requests` across the `.await` below.
        let old_requests = std::mem::take(&mut self.exceptions.requests);
        for request_id in old_requests {
            let cmd = Command::event_request_clear(commands::EVENT_KIND_EXCEPTION, request_id);
            if let Err(e) = self.conn()?.send_command(cmd).await {
                tracing::warn!("failed to clear exception breakpoint: {e}");
            }
        }

        let caught = args.filters.iter().any(|f| f == "caught");
        let uncaught = args.filters.iter().any(|f| f == "uncaught");

        if !caught && !uncaught {
            // Both filters unticked — leave no exception request registered.
            self.exceptions.active = None;
            return Ok(());
        }
        self.exceptions.active = Some((caught, uncaught));
        self.install_exception_request(caught, uncaught).await
    }

    pub(super) async fn install_exception_request(
        &mut self,
        caught: bool,
        uncaught: bool,
    ) -> Result<(), String> {
        let id_sizes = *self.id_sizes()?;
        // `ref_type_id_or_null: 0` matches exceptions of any type — DAP's
        // standard "caught"/"uncaught" filters don't narrow by exception class.
        let modifier = EventModifier::ExceptionOnly {
            ref_type_id_or_null: 0,
            caught,
            uncaught,
        };
        let cmd = Command::event_request_set(
            commands::EVENT_KIND_EXCEPTION,
            SUSPEND_ALL,
            &[modifier],
            &id_sizes,
        );

        let reply = self
            .conn()?
            .send_command(cmd)
            .await
            .map_err(|e| format!("failed to set exception breakpoint: {e}"))?;

        let mut data = reply.data;
        let request_id = replies::parse_event_request_set(&mut data).map_err(|e| e.to_string())?;
        self.exceptions.requests.push(request_id);

        Ok(())
    }

    // ---- Handler: exceptionInfo ----

    /// Record which exception object a thread most recently stopped on, so a
    /// later `exceptionInfo` request (keyed only by `threadId`) can look it
    /// up. Called from the server's event loop when an `Exception` event
    /// arrives, before the `stopped` event is sent to the client.
    pub fn record_exception(&mut self, thread_id: u64, exception_id: u64, uncaught: bool) {
        self.exceptions
            .by_thread
            .insert(thread_id, (exception_id, uncaught));
    }

    /// Build a short "TypeName: message" description for a thrown exception
    /// object, for the `stopped` event's `description`/`text` fields. Best
    /// effort: returns `None` if any JDWP call along the way fails rather
    /// than propagating an error, since a missing description shouldn't stop
    /// the `stopped` event itself from being delivered.
    pub async fn describe_exception(&mut self, exception_id: u64) -> Option<String> {
        let type_id = self.exception_type(exception_id).await?;
        let signature = self.get_class_signature(type_id).await?;
        let type_name = jni_sig_to_display(&signature);
        let message = self.exception_message(exception_id, type_id).await;
        Some(match message {
            Some(msg) => format!("{type_name}: {msg}"),
            None => type_name,
        })
    }

    pub async fn handle_exception_info(
        &mut self,
        args: ExceptionInfoArguments,
    ) -> Result<ExceptionInfoResponseBody, String> {
        let (exception_id, uncaught) = *self
            .exceptions
            .by_thread
            .get(&args.thread_id)
            .ok_or("no exception recorded for this thread")?;

        let type_id = self
            .exception_type(exception_id)
            .await
            .ok_or("failed to resolve exception's runtime type")?;
        let signature = self
            .get_class_signature(type_id)
            .await
            .ok_or("failed to resolve exception's type signature")?;
        let type_name = jni_sig_to_display(&signature);
        let message = self.exception_message(exception_id, type_id).await;

        let description = Some(match &message {
            Some(msg) => format!("{type_name}: {msg}"),
            None => type_name.clone(),
        });

        Ok(ExceptionInfoResponseBody {
            exception_id: type_name.clone(),
            description,
            break_mode: if uncaught {
                "unhandled".to_owned()
            } else {
                "always".to_owned()
            },
            details: Some(ExceptionDetails {
                message,
                type_name: Some(type_name.clone()),
                full_type_name: Some(type_name),
            }),
        })
    }

    /// Get the runtime reference-type ID of an object (e.g. an exception
    /// instance) via `ObjectReference.ReferenceType`.
    async fn exception_type(&self, object_id: u64) -> Option<u64> {
        let id_sizes = *self.id_sizes().ok()?;
        let reply = self
            .conn()
            .ok()?
            .send_command(Command::object_reference_type(
                object_id,
                id_sizes.object_id_size,
            ))
            .await
            .ok()?;
        let mut data = reply.data;
        let (_tag, type_id) = replies::parse_object_reference_type(&mut data, &id_sizes).ok()?;
        Some(type_id)
    }

    /// Resolve a `Throwable`'s message via its `detailMessage` field, walking
    /// up the superclass chain from the exception's concrete type since
    /// `detailMessage` is declared on `java.lang.Throwable` itself and
    /// `ReferenceType.Fields` only returns fields declared directly on the
    /// type it's asked about.
    async fn exception_message(&mut self, object_id: u64, type_id: u64) -> Option<String> {
        let field = self
            .find_field_in_hierarchy(type_id, "detailMessage")
            .await?;
        let id_sizes = *self.id_sizes().ok()?;
        let reply = self
            .conn()
            .ok()?
            .send_command(Command::object_get_values(
                object_id,
                &[field.field_id],
                id_sizes.object_id_size,
                id_sizes.field_id_size,
            ))
            .await
            .ok()?;
        let mut data = reply.data;
        let value = replies::parse_object_get_values(&mut data, &id_sizes)
            .ok()?
            .into_iter()
            .next()?;
        match value {
            replies::JdwpValue::Object { tag, object_id }
                if tag == replies::tag::STRING && object_id != 0 =>
            {
                self.resolve_string_value(object_id).await
            }
            _ => None,
        }
    }

    /// Find a field by name, walking up the superclass chain if it's not
    /// declared directly on `type_id`. Bounded to 32 hops to guard against a
    /// malformed/cyclic hierarchy.
    async fn find_field_in_hierarchy(
        &mut self,
        mut type_id: u64,
        field_name: &str,
    ) -> Option<FieldInfo> {
        for _ in 0..32 {
            let fields = self.get_fields(type_id).await.ok()?;
            if let Some(field) = fields.iter().find(|f| f.name == field_name) {
                return Some(field.clone());
            }

            let id_sizes = *self.id_sizes().ok()?;
            let reply = self
                .conn()
                .ok()?
                .send_command(Command::class_type_superclass(
                    type_id,
                    id_sizes.reference_type_id_size,
                ))
                .await
                .ok()?;
            let mut data = reply.data;
            let superclass_id = replies::parse_class_type_superclass(&mut data, &id_sizes).ok()?;
            if superclass_id == 0 {
                return None;
            }
            type_id = superclass_id;
        }
        None
    }

    // ---- Handler: stackTrace ----

    pub async fn handle_stack_trace(
        &mut self,
        args: StackTraceArguments,
    ) -> Result<StackTraceResponseBody, String> {
        if let Some(mut hist_frames) = self.trace.historical_stack_frames() {
            let total = hist_frames.len() as u64;
            let start = args.start_frame.unwrap_or(0) as usize;
            if start < hist_frames.len() {
                hist_frames = hist_frames.split_off(start);
            } else {
                hist_frames.clear();
            }
            if let Some(levels) = args.levels.filter(|&l| l > 0) {
                hist_frames.truncate(levels as usize);
            }
            return Ok(StackTraceResponseBody {
                stack_frames: hist_frames,
                total_frames: Some(total),
            });
        }
        let conn = self.conn()?;
        let id_sizes = *conn.id_sizes();

        let start = args.start_frame.unwrap_or(0) as i32;

        // JDWP `ThreadReference.Frames` returns `INVALID_LENGTH` when `length > 0`
        // exceeds `frameCount - startFrame`, whereas DAP `levels` is an upper bound
        // ("at most N frames"). Always request all remaining frames (`-1`) and
        // slice locally so short stacks never fail.
        let reply = conn
            .send_command(Command::thread_frames(
                args.thread_id,
                start,
                -1,
                id_sizes.object_id_size,
            ))
            .await
            .map_err(|e| format!("failed to get frames: {e}"))?;

        let mut data = reply.data;
        let mut frames =
            replies::parse_thread_frames(&mut data, &id_sizes).map_err(|e| e.to_string())?;
        let total_remaining = frames.len();
        if let Some(levels) = args.levels.filter(|&l| l > 0) {
            frames.truncate(levels as usize);
        }

        let can_pop_frames = self.vm_capabilities.is_none_or(|c| c.can_pop_frames);

        // Frame/scope/variable caches are cleared on resume (continue/step), not here,
        // so inspecting a second thread or paginating stackTrace keeps earlier refs valid.
        let mut stack_frames = Vec::with_capacity(frames.len());
        for (offset, frame) in frames.iter().enumerate() {
            let (method_name, source, line) = self.resolve_frame_info(&frame.location).await;

            // Allocate a unique DAP frame ID from the same counter as var_refs
            // to avoid collisions between frame IDs and variable references.
            let dap_frame_id = self.alloc_var_ref();

            // Store ScopeInfo so handle_variables can use it directly
            // without re-fetching frames.
            self.variables.scopes.insert(
                dap_frame_id,
                ScopeInfo {
                    thread_id: args.thread_id,
                    frame_id: frame.frame_id,
                    class_id: frame.location.class_id,
                    method_id: frame.location.method_id,
                    code_index: frame.location.index,
                    depth: start + offset as i32,
                },
            );

            // JDWP `PopFrames` cannot pop the bottom-most frame (it needs a
            // caller frame to return to).
            let can_restart = if can_pop_frames {
                let is_bottom = offset + 1 == total_remaining;
                Some(!is_bottom)
            } else {
                Some(false)
            };

            let class_sig = self.get_class_signature(frame.location.class_id).await;
            let has_local_source = source.as_ref().and_then(|s| s.path.as_ref()).is_some();
            let presentation_hint = classify_frame_presentation_hint(
                class_sig.as_deref(),
                has_local_source,
                self.project_root.is_some(),
            );

            stack_frames.push(StackFrame {
                id: dap_frame_id,
                name: method_name,
                source,
                line,
                column: 0,
                can_restart,
                presentation_hint,
            });
        }

        let total = args.start_frame.unwrap_or(0) + total_remaining as u64;
        Ok(StackTraceResponseBody {
            stack_frames,
            total_frames: Some(total),
        })
    }

    // ---- Handler: scopes ----

    pub fn handle_scopes(&mut self, args: ScopesArguments) -> Result<ScopesResponseBody, String> {
        if let Some(scopes) = self.trace.historical_scopes(args.frame_id) {
            return Ok(ScopesResponseBody { scopes });
        }
        // Each frame gets a "Locals" scope. The variable_reference points to a
        // scope ref that we can use in the `variables` handler.
        let var_ref = self.alloc_var_ref();

        // Transfer the ScopeInfo mapping to the new var_ref.
        if let Some(&info) = self.variables.scopes.get(&args.frame_id) {
            self.variables.scopes.insert(var_ref, info);
        }

        Ok(ScopesResponseBody {
            scopes: vec![Scope {
                name: "Locals".to_owned(),
                variables_reference: var_ref,
                expensive: false,
            }],
        })
    }

    // ---- Handler: variables ----

    pub async fn handle_variables(
        &mut self,
        args: VariablesArguments,
    ) -> Result<VariablesResponseBody, String> {
        if self::trace::is_historical_var_ref(args.variables_reference) {
            let variables = self
                .trace
                .historical_variables(args.variables_reference)
                .unwrap_or_default();
            return Ok(VariablesResponseBody { variables });
        }
        // Showing values runs `toString()` in the debuggee; a breakpoint or
        // exception stop inside that call would deadlock the request.
        self.suspend_stopping_events().await;
        let result = self.variables_inner(args).await;
        self.resume_stopping_events().await;
        result
    }

    async fn variables_inner(
        &mut self,
        args: VariablesArguments,
    ) -> Result<VariablesResponseBody, String> {
        // Check if this is a cached expansion.
        if let Some(cached) = self.variables.cached.get(&args.variables_reference) {
            return Ok(VariablesResponseBody {
                variables: cached.clone(),
            });
        }

        // Check if this is an object/array reference to expand.
        if let Some(obj_ref) = self
            .variables
            .objects
            .get(&args.variables_reference)
            .cloned()
        {
            let variables = self.expand(&obj_ref).await?;
            self.variables
                .cached
                .insert(args.variables_reference, variables.clone());
            return Ok(VariablesResponseBody { variables });
        }

        // Must be a scope reference — look up cached ScopeInfo directly.
        let &ScopeInfo {
            thread_id,
            frame_id,
            class_id,
            method_id,
            code_index,
            depth,
        } = self
            .variables
            .scopes
            .get(&args.variables_reference)
            .ok_or("unknown variables reference")?;

        let id_sizes = *self.id_sizes()?;

        // Guard against obsolete method IDs left on the stack right after Hot
        // Code Replace: HotSpot's libjdwp aborts with JVMTI_ERROR_INVALID_METHODID
        // if queried for a variable table on an invalidated/obsolete method.
        let is_obsolete_method = method_id == 0
            || self
                .types
                .methods
                .get(&class_id)
                .is_some_and(|ms| !ms.iter().any(|m| m.method_id == method_id));

        // Get the variable table for this method.
        let var_table_reply = if is_obsolete_method {
            None
        } else {
            self.conn()?
                .send_command(Command::method_variable_table_with_generic(
                    class_id,
                    method_id,
                    id_sizes.reference_type_id_size,
                    id_sizes.method_id_size,
                ))
                .await
                .ok()
        };

        let mut variables = match var_table_reply {
            Some(reply) => {
                let mut data = reply.data;
                let (_arg_count, var_infos) = replies::parse_variable_table_with_generic(&mut data)
                    .map_err(|e| e.to_string())?;

                // Filter to variables visible at current code index.
                let visible: Vec<&VariableInfo> = var_infos
                    .iter()
                    .filter(|v| {
                        code_index >= v.code_index
                            && code_index < v.code_index + u64::from(v.length)
                    })
                    .collect();

                if visible.is_empty() {
                    Vec::new()
                } else {
                    // Build slot requests.
                    let slots: Vec<(i32, u8)> = visible
                        .iter()
                        .map(|v| (v.slot, sig_to_tag(&v.signature)))
                        .collect();

                    let values_reply = self
                        .conn()?
                        .send_command(Command::stack_frame_get_values(
                            thread_id,
                            frame_id,
                            &slots,
                            id_sizes.object_id_size,
                            id_sizes.frame_id_size,
                        ))
                        .await
                        .map_err(|e| format!("failed to get values: {e}"))?;

                    let mut values_data = values_reply.data;
                    let values = replies::parse_stack_frame_values(&mut values_data, &id_sizes)
                        .map_err(|e| e.to_string())?;

                    let mut result = Vec::with_capacity(visible.len());
                    for (var_info, value) in visible.iter().zip(values.iter()) {
                        if is_synthetic_local_name(&var_info.name) {
                            continue;
                        }
                        let presented = self.present(value, thread_id).await;
                        result.push(Variable {
                            name: var_info.name.clone(),
                            value: presented.text,
                            // The runtime type when there is one, else the declared type.
                            type_: presented
                                .type_name
                                .or_else(|| Some(jni_sig_to_display(&var_info.signature))),
                            variables_reference: presented.variables_reference,
                        });
                    }
                    result
                }
            }
            None => {
                tracing::debug!("variable table unavailable");
                Vec::new()
            }
        };

        // Surface the most recent non-void method return value from the
        // preceding step-over / step-out in the top frame's Locals.
        if depth == 0 {
            if let Some(ret) = self
                .variables
                .last_return_value
                .clone()
                .filter(|r| r.thread_id == thread_id)
            {
                let presented = self.present(&ret.value, thread_id).await;
                let type_label = match presented.type_name {
                    Some(ty) => format!("{ty} (from {}())", ret.method_name),
                    None => format!("return of {}()", ret.method_name),
                };
                variables.insert(
                    0,
                    Variable {
                        name: "<return value>".to_owned(),
                        value: presented.text,
                        type_: Some(type_label),
                        variables_reference: presented.variables_reference,
                    },
                );
            }
        }

        Ok(VariablesResponseBody { variables })
    }

    /// Get fields for a class, using cache.
    async fn get_fields(&mut self, class_id: u64) -> Result<Vec<FieldInfo>, String> {
        if let Some(fields) = self.types.fields.get(&class_id) {
            return Ok(fields.clone());
        }

        let id_sizes = *self.id_sizes()?;
        let reply = self
            .conn()?
            .send_command(Command::reference_type_fields(
                class_id,
                id_sizes.reference_type_id_size,
            ))
            .await
            .map_err(|e| format!("failed to get fields: {e}"))?;

        let mut data = reply.data;
        let fields = replies::parse_fields(&mut data, &id_sizes).map_err(|e| e.to_string())?;
        self.types.fields.insert(class_id, fields.clone());
        Ok(fields)
    }

    /// Resolve a `String` object's actual contents via `StringReference.Value`.
    async fn resolve_string_value(&self, object_id: u64) -> Option<String> {
        let conn = self.conn().ok()?;
        let id_sizes = conn.id_sizes();
        let cmd = Command::string_value(object_id, id_sizes.object_id_size);
        let reply = conn.send_command(cmd).await.ok()?;
        let mut data = reply.data;
        replies::parse_string_value(&mut data).ok()
    }

    // ---- Handler: disconnect ----

    pub async fn handle_disconnect(&mut self, args: DisconnectArguments) {
        let terminate = args.terminate_debuggee.unwrap_or(true);

        // In attach mode (including Gradle/Maven test runs launched externally),
        // `self.child` is `None`. Tell the JVM to exit when the client asked to
        // terminate the debuggee, or resume it when detaching so it isn't left
        // frozen at a breakpoint holding build locks or the debug port.
        if self.child.is_none() {
            if let Some(conn) = self.connection.as_ref() {
                let cmd = if terminate {
                    Command::vm_exit(143)
                } else {
                    Command::vm_resume()
                };
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    conn.send_command(cmd),
                )
                .await;
            }
        }

        // Drop the JDWP connection.
        self.connection = None;
        self.vm_capabilities = None;

        // Kill the child process if we launched it.
        if let Some(mut child) = self.child.take() {
            if terminate {
                let _ = child.kill().await;
            }
        }
    }

    // ---- Event handling ----

    /// Take ownership of the event receiver for use in `tokio::select!`.
    pub fn take_event_receiver(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<EventSet>> {
        let conn = self.connection.as_mut()?;
        Some(conn.take_event_receiver())
    }

    /// Take ownership of the debuggee output receiver for use in
    /// `tokio::select!`. Only set after a `launch` (attach doesn't spawn a
    /// process, so there's nothing to drain).
    pub const fn take_output_receiver(&mut self) -> Option<mpsc::Receiver<OutputChunk>> {
        self.output_rx.take()
    }

    // ---- Internal helpers ----

    async fn resolve_class(&mut self, signature: &str) -> Option<u64> {
        if let Some(&id) = self.types.by_signature.get(signature) {
            return Some(id);
        }

        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();

        let reply = conn
            .send_command(Command::vm_classes_by_signature(signature))
            .await
            .ok()?;

        let mut data = reply.data;
        let classes = replies::parse_classes_by_signature(&mut data, &id_sizes).ok()?;

        // Take the first prepared class.
        let class = classes.into_iter().find(|c| c.status & 2 != 0)?; // 2 = prepared

        self.types
            .by_signature
            .insert(signature.to_owned(), class.type_id);
        self.types
            .signature_by_id
            .insert(class.type_id, signature.to_owned());
        Some(class.type_id)
    }

    async fn get_methods(&mut self, class_id: u64) -> Option<Vec<MethodInfo>> {
        if let Some(methods) = self.types.methods.get(&class_id) {
            return Some(methods.clone());
        }

        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();

        let reply = conn
            .send_command(Command::reference_type_methods(
                class_id,
                id_sizes.reference_type_id_size,
            ))
            .await
            .ok()?;

        let mut data = reply.data;
        let methods = replies::parse_methods(&mut data, &id_sizes).ok()?;
        self.types.methods.insert(class_id, methods.clone());
        Some(methods)
    }

    async fn get_line_table(
        &mut self,
        class_id: u64,
        method_id: u64,
    ) -> Option<Vec<LineTableEntry>> {
        let key = (class_id, method_id);
        if let Some(entries) = self.types.line_tables.get(&key) {
            return Some(entries.clone());
        }

        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();

        let reply = conn
            .send_command(Command::method_line_table(
                class_id,
                method_id,
                id_sizes.reference_type_id_size,
                id_sizes.method_id_size,
            ))
            .await
            .ok()?;

        let mut data = reply.data;
        let table = replies::parse_line_table(&mut data).ok()?;
        self.types.line_tables.insert(key, table.lines.clone());
        Some(table.lines)
    }

    async fn resolve_frame_info(&mut self, location: &Location) -> (String, Option<Source>, u64) {
        let methods = self.get_methods(location.class_id).await;
        let matched_method = methods
            .as_ref()
            .and_then(|ms| ms.iter().find(|m| m.method_id == location.method_id));
        let is_obsolete =
            location.method_id == 0 || (methods.is_some() && matched_method.is_none());

        let method_name = if let Some(m) = matched_method {
            m.name.clone()
        } else if is_obsolete {
            "<obsolete method>".to_string()
        } else {
            "<unknown>".to_string()
        };

        // HotSpot's libjdwp fatally aborts the JVM with JVMTI_ERROR_INVALID_METHODID
        // if `Method.LineTable` is called on an obsolete method left on the stack
        // after `VirtualMachine.RedefineClasses`.
        let line = if is_obsolete {
            0
        } else {
            let line_table = self
                .get_line_table(location.class_id, location.method_id)
                .await;
            line_table
                .as_ref()
                .and_then(|entries| {
                    // Find the line for this code index (largest index <= location.index).
                    entries
                        .iter()
                        .filter(|e| e.line_code_index <= location.index)
                        .max_by_key(|e| e.line_code_index)
                })
                .map_or(0, |e| e.line_number as u64)
        };

        // Try to resolve source file.
        let source = self.resolve_source_file(location.class_id).await;

        (method_name, source, line)
    }

    async fn resolve_source_file(&mut self, class_id: u64) -> Option<Source> {
        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();

        let file_name = match conn
            .send_command(Command::reference_type_source_file(
                class_id,
                id_sizes.reference_type_id_size,
            ))
            .await
        {
            Ok(reply) => {
                let mut data = reply.data;
                replies::parse_source_file(&mut data).ok()
            }
            Err(_) => None,
        };

        if let Some(ref name) = file_name {
            if let Some(full_path) = self.resolve_source_path(class_id, name).await {
                return Some(Source {
                    name: Some(name.clone()),
                    path: Some(full_path.to_string_lossy().into_owned()),
                    source_reference: None,
                });
            }
        }

        // Not a local project file (JDK or dependency JAR class): register a virtual
        // sourceReference so clients can fetch real source from -sources.jar / src.zip
        // or javap bytecode disassembly via the standard DAP `source` request.
        if let Some(sig) = self.get_class_signature(class_id).await {
            let fallback_name = file_name.unwrap_or_else(|| {
                let inner = sig
                    .strip_prefix('L')
                    .and_then(|s| s.strip_suffix(';'))
                    .unwrap_or(&sig);
                let simple = inner.rsplit('/').next().unwrap_or(inner);
                let outer = simple.split('$').next().unwrap_or(simple);
                format!("{outer}.java")
            });
            return Some(self.register_virtual_source(sig, fallback_name));
        }

        file_name.map(|name| Source {
            name: Some(name),
            path: None,
            source_reference: None,
        })
    }

    /// Resolve a source file to an absolute path using the class signature
    /// to derive the package directory structure.
    async fn resolve_source_path(&mut self, class_id: u64, file_name: &str) -> Option<PathBuf> {
        // Get the JNI signature for this class to derive the package path.
        let signature = self.get_class_signature(class_id).await?;

        // Convert signature like "Lcom/example/Foo;" to package path "com/example/".
        let inner = signature.strip_prefix('L')?.strip_suffix(';')?;
        let package_path = match inner.rfind('/') {
            Some(idx) => &inner[..=idx], // "com/example/"
            None => "",                  // default package
        };

        // Roots learned from files the client set breakpoints in.
        for root in &self.source_roots {
            let candidate = root.join(package_path).join(file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }

        let project_root = self.project_root.clone()?;
        let mut roots: Vec<PathBuf> = ["main", "test"]
            .iter()
            .flat_map(|set| hyperion_layout::source_dirs(&project_root, set))
            .collect();
        roots.push(project_root.join("src"));
        roots.extend(self.discovered_source_roots(&project_root).clone());

        for root in &roots {
            let candidate = root.join(package_path).join(file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }

        // Fallback: try just the file name in the project root.
        let candidate = project_root.join(file_name);
        candidate.is_file().then_some(candidate)
    }

    /// Source roots of a multi-module project (`<module>/src/<set>/<lang>` and
    /// `<module>/src`), found once by a bounded walk of the project.
    fn discovered_source_roots(&mut self, project_root: &std::path::Path) -> &Vec<PathBuf> {
        self.discovered_roots
            .get_or_insert_with(|| hyperion_layout::discover_source_roots(project_root))
    }

    /// Get or fetch the JNI signature for a class by its reference type ID.
    async fn get_class_signature(&mut self, class_id: u64) -> Option<String> {
        if let Some(sig) = self.types.signature_by_id.get(&class_id) {
            return Some(sig.clone());
        }

        // Fetch via JDWP ReferenceType.Signature command.
        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();

        let reply = conn
            .send_command(Command::reference_type_signature(
                class_id,
                id_sizes.reference_type_id_size,
            ))
            .await
            .ok()?;

        let mut data = reply.data;
        let signature = replies::parse_reference_type_signature(&mut data).ok()?;
        self.types
            .signature_by_id
            .insert(class_id, signature.clone());
        Some(signature)
    }
}

/// Does the hit count satisfy a DAP `hitCondition`? `N` and `==N` stop on
/// exactly the Nth hit; `>N`, `>=N`, `<N`, `<=N` compare; `%N` stops on every
/// Nth hit. An unparsable condition never blocks the stop.
pub(crate) fn hit_condition_met(condition: &str, hits: u64) -> bool {
    let condition = condition.trim();
    let (operator, number) = ["==", ">=", "<=", ">", "<", "%", "="]
        .iter()
        .find_map(|op| condition.strip_prefix(op).map(|rest| (*op, rest)))
        .unwrap_or(("==", condition));
    let Ok(n) = number.trim().parse::<u64>() else {
        return true;
    };
    match operator {
        "==" | "=" => hits == n,
        ">=" => hits >= n,
        "<=" => hits <= n,
        ">" => hits > n,
        "<" => hits < n,
        "%" => n != 0 && hits.is_multiple_of(n),
        _ => true,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LogSegment<'a> {
    Literal(&'a str),
    Expr(&'a str),
}

/// Split a DAP logpoint message into literal chunks and `{expression}`
/// interpolations. `{{` and `}}` escape literal braces; `}` inside quoted
/// string or character literals does not close an interpolation early.
fn split_log_message(message: &str) -> Vec<LogSegment<'_>> {
    let bytes = message.as_bytes();
    let mut segments = Vec::new();
    let mut literal_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'{' if bytes.get(i + 1) == Some(&b'{') => {
                if literal_start < i {
                    segments.push(LogSegment::Literal(&message[literal_start..i]));
                }
                segments.push(LogSegment::Literal("{"));
                i += 2;
                literal_start = i;
            }
            b'}' if bytes.get(i + 1) == Some(&b'}') => {
                if literal_start < i {
                    segments.push(LogSegment::Literal(&message[literal_start..i]));
                }
                segments.push(LogSegment::Literal("}"));
                i += 2;
                literal_start = i;
            }
            b'{' => {
                if let Some(close) = find_interpolation_close(bytes, i + 1) {
                    if literal_start < i {
                        segments.push(LogSegment::Literal(&message[literal_start..i]));
                    }
                    segments.push(LogSegment::Expr(&message[i + 1..close]));
                    i = close + 1;
                    literal_start = i;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    if literal_start < bytes.len() {
        segments.push(LogSegment::Literal(&message[literal_start..]));
    }
    segments
}

/// Find the closing `}` for a `{expr}` starting at `start`, respecting nested
/// `{...}` and single/double quoted literals with backslash escapes.
const fn find_interpolation_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0u32;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'{' => depth += 1,
                b'}' => {
                    if depth == 0 {
                        return Some(i);
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Unquote presented string values so `user={name}` logs `user=Alice` rather
/// than `user="Alice"`.
fn format_log_value(presented: &str) -> &str {
    if presented.len() >= 2 && presented.starts_with('"') && presented.ends_with('"') {
        &presented[1..presented.len() - 1]
    } else {
        presented
    }
}

fn format_pop_frames_error(error: JdwpError) -> String {
    match error {
        JdwpError::Protocol(code) => match code.0 {
            13 => "thread must be suspended to restart a frame".to_owned(),
            30 => "frame is no longer valid; refresh stackTrace and try again".to_owned(),
            31 => "cannot restart the bottom-most frame on the call stack (no caller frame)"
                .to_owned(),
            32 | 511 => {
                "cannot restart a native or opaque frame (or a frame called from native code)"
                    .to_owned()
            }
            _ => format!("PopFrames failed: {code}"),
        },
        other => format!("PopFrames failed: {other}"),
    }
}

/// Classify whether a JVM stack frame belongs to JDK, test runner, reflection,
/// bytecode proxy, or dependency library code so DAP clients can dim or
/// collapse internal frames by default (`presentationHint: "subtle"`).
fn classify_frame_presentation_hint(
    class_sig: Option<&str>,
    has_local_source: bool,
    has_project_root: bool,
) -> Option<String> {
    if let Some(sig) = class_sig {
        if is_subtle_framework_signature(sig) {
            return Some("subtle".to_owned());
        }
    }
    if !has_local_source && has_project_root {
        return Some("subtle".to_owned());
    }
    None
}

/// JNI signatures for JDK, reflection, proxy, test-runner, and language-runtime
/// internals that rarely deserve visual parity with user frames.
fn is_subtle_framework_signature(sig: &str) -> bool {
    const SUBTLE_PREFIXES: &[&str] = &[
        "Ljava/",
        "Ljavax/",
        "Ljdk/",
        "Lsun/",
        "Lcom/sun/",
        "Lorg/junit/",
        "Lorg/opentest4j/",
        "Lorg/apiguardian/",
        "Lworker/org/gradle/",
        "Lorg/gradle/",
        "Lorg/apache/maven/surefire/",
        "Lorg/testng/",
        "Lorg/mockito/",
        "Lnet/bytebuddy/",
        "Lkotlin/coroutines/jvm/internal/",
        "Lkotlin/jvm/internal/",
        "Lscala/runtime/",
        "Lgroovy/lang/",
        "Lorg/codehaus/groovy/",
    ];
    if SUBTLE_PREFIXES.iter().any(|p| sig.starts_with(p)) {
        return true;
    }
    sig.contains("LambdaForm") || sig.contains("$$Lambda") || sig.contains("$Proxy")
}

/// Compiler-generated local variable names that add noise to the Locals pane
/// without representing user variables.
fn is_synthetic_local_name(name: &str) -> bool {
    name.starts_with("$i$")
        || name.starts_with("$$")
        || name.starts_with("$jacoco")
        || name.starts_with("$SwitchMap$")
        || matches!(
            name,
            "$assertionsDisabled" | "$completion" | "$continuation" | "$result"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_conditions_follow_the_dap_operators() {
        assert!(hit_condition_met("3", 3));
        assert!(!hit_condition_met("3", 4));
        assert!(hit_condition_met(">= 2", 5));
        assert!(!hit_condition_met("> 2", 2));
        assert!(hit_condition_met("<3", 2));
        assert!(hit_condition_met("%2", 4));
        assert!(!hit_condition_met("%2", 3));
        assert!(hit_condition_met("nonsense", 1));
    }

    #[test]
    fn log_message_splitter_handles_escapes_and_quoted_braces() {
        assert_eq!(
            split_log_message("x={x}, y={y + 1}"),
            vec![
                LogSegment::Literal("x="),
                LogSegment::Expr("x"),
                LogSegment::Literal(", y="),
                LogSegment::Expr("y + 1"),
            ]
        );
        assert_eq!(
            split_log_message("{{json: {val}}}"),
            vec![
                LogSegment::Literal("{"),
                LogSegment::Literal("json: "),
                LogSegment::Expr("val"),
                LogSegment::Literal("}"),
            ]
        );
        assert_eq!(
            split_log_message("msg={\"a}\" + x}"),
            vec![LogSegment::Literal("msg="), LogSegment::Expr("\"a}\" + x"),]
        );
        assert_eq!(
            split_log_message("unclosed {expr"),
            vec![LogSegment::Literal("unclosed {expr")]
        );
    }

    #[test]
    fn format_log_value_unquotes_strings_only() {
        assert_eq!(format_log_value("\"hello\""), "hello");
        assert_eq!(format_log_value("42"), "42");
        assert_eq!(format_log_value("null"), "null");
    }

    #[test]
    fn jdk_and_kotlin_runtime_frames_are_step_filtered() {
        assert!(step_filtered_signature("Ljava/lang/Double;"));
        assert!(step_filtered_signature("Ljdk/internal/misc/Unsafe;"));
        assert!(step_filtered_signature("Lkotlin/jvm/internal/Intrinsics;"));
        assert!(!step_filtered_signature("Lcom/example/Main;"));
        assert!(!step_filtered_signature(
            "Lkotlin/collections/CollectionsKt;"
        ));
    }

    #[test]
    fn framework_and_external_frames_get_subtle_presentation_hint() {
        assert_eq!(
            classify_frame_presentation_hint(Some("Lcom/example/CalculatorTest;"), true, true),
            None
        );
        assert_eq!(
            classify_frame_presentation_hint(
                Some("Lorg/junit/jupiter/engine/execution/InvocationInterceptorChain;"),
                false,
                true
            ),
            Some("subtle".to_owned())
        );
        assert_eq!(
            classify_frame_presentation_hint(
                Some("Lworker/org/gradle/process/internal/worker/GradleWorkerMain;"),
                false,
                true
            ),
            Some("subtle".to_owned())
        );
        assert_eq!(
            classify_frame_presentation_hint(
                Some("Ljava/lang/invoke/LambdaForm$DMH/0x00000001;"),
                false,
                false
            ),
            Some("subtle".to_owned())
        );
        assert_eq!(
            classify_frame_presentation_hint(Some("Lcom/thirdparty/Library;"), false, true),
            Some("subtle".to_owned())
        );
        // Without a project_root, non-framework classes are not falsely dimmed.
        assert_eq!(
            classify_frame_presentation_hint(Some("Lcom/example/App;"), false, false),
            None
        );
    }

    #[test]
    fn synthetic_locals_are_filtered_while_user_locals_remain() {
        assert!(is_synthetic_local_name("$i$a$-forEach-MainKt$main$1"));
        assert!(is_synthetic_local_name("$jacocoData"));
        assert!(is_synthetic_local_name("$completion"));
        assert!(is_synthetic_local_name("$$tmp"));
        assert!(!is_synthetic_local_name("this"));
        assert!(!is_synthetic_local_name("result"));
        assert!(!is_synthetic_local_name("left"));
    }
}
