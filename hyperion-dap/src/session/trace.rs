// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Flight-recorder execution trace & time-travel debugger state.
//!
//! Automatically captures a lightweight ring buffer of snapshots (stack frames,
//! top-frame local variables, and per-step variable diffs) every time the JVM
//! stops. Standard DAP `stepBack`, `reverseContinue`, and the additive
//! `executionTrace` request scrub backwards/forwards through recorded history
//! while transparently serving historical `stackTrace`, `scopes`, `variables`,
//! and `evaluate` responses.

use std::collections::{HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::types::{Scope, Source, StackFrame, Variable};

/// Maximum snapshots retained in the flight-recorder ring buffer.
pub const DEFAULT_TRACE_CAPACITY: usize = 512;

/// Base ID for synthetic stack frames served while inspecting a historical trace snapshot.
pub const HISTORICAL_FRAME_ID_BASE: u64 = 0x7000_0000;
/// Base variableReference for historical snapshot locals.
pub const HISTORICAL_LOCALS_VAR_REF_BASE: u64 = 0x7100_0000;
/// Base variableReference for historical snapshot changed-variable deltas.
pub const HISTORICAL_CHANGED_VAR_REF_BASE: u64 = 0x7200_0000;

/// One local variable captured at a trace snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TraceVariable {
    pub name: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub var_type: Option<String>,
}

/// Diff of one variable between consecutive stops on the same thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TraceVariableDelta {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    pub current: String,
}

/// One stack frame captured at a trace snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceFrame {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_reference: Option<u64>,
    pub line: u64,
    pub column: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<String>,
}

/// One recorded stop in the execution flight recorder.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSnapshot {
    /// Monotonic snapshot index (0-based across session).
    pub id: u64,
    pub timestamp_ms: u64,
    pub thread_id: u64,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub frame_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub line: u64,
    pub frames: Vec<TraceFrame>,
    pub locals: Vec<TraceVariable>,
    pub changed_locals: Vec<TraceVariableDelta>,
}

/// Bounded flight-recorder ring buffer with a time-travel cursor.
#[derive(Debug)]
pub struct ExecutionTrace {
    capacity: usize,
    next_id: u64,
    snapshots: VecDeque<TraceSnapshot>,
    /// Index into `snapshots` when actively inspecting history.
    /// `None` means live execution at the latest tip.
    cursor: Option<usize>,
}

impl Default for ExecutionTrace {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_TRACE_CAPACITY)
    }
}

impl ExecutionTrace {
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(8);
        Self {
            capacity: cap,
            next_id: 0,
            snapshots: VecDeque::with_capacity(cap.min(64)),
            cursor: None,
        }
    }

    /// Record a new stop snapshot and return to live tip (`cursor = None`).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        thread_id: u64,
        reason: String,
        description: Option<String>,
        frames: Vec<TraceFrame>,
        locals: Vec<TraceVariable>,
    ) -> &TraceSnapshot {
        let changed_locals = self.compute_deltas(thread_id, &locals);
        let (frame_name, file, line) = frames.first().map_or_else(
            || ("<unknown>".to_owned(), None, 0),
            |top| {
                (
                    top.name.clone(),
                    top.source_path.clone().or_else(|| top.source_name.clone()),
                    top.line,
                )
            },
        );

        let id = self.next_id;
        self.next_id += 1;

        if self.snapshots.len() == self.capacity {
            self.snapshots.pop_front();
        }

        self.snapshots.push_back(TraceSnapshot {
            id,
            timestamp_ms: now_unix_ms(),
            thread_id,
            reason,
            description,
            frame_name,
            file,
            line,
            frames,
            locals,
            changed_locals,
        });
        self.cursor = None;
        self.snapshots.back().expect("snapshot was just pushed")
    }

    fn compute_deltas(&self, thread_id: u64, locals: &[TraceVariable]) -> Vec<TraceVariableDelta> {
        let Some(prev) = self
            .snapshots
            .iter()
            .rev()
            .find(|snap| snap.thread_id == thread_id)
        else {
            return Vec::new();
        };

        let prev_map: HashMap<&str, &str> = prev
            .locals
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect();

        let mut deltas = Vec::new();
        for var in locals {
            match prev_map.get(var.name.as_str()) {
                Some(&old) if old == var.value => {}
                Some(&old) => deltas.push(TraceVariableDelta {
                    name: var.name.clone(),
                    previous: Some(old.to_owned()),
                    current: var.value.clone(),
                }),
                None => deltas.push(TraceVariableDelta {
                    name: var.name.clone(),
                    previous: None,
                    current: var.value.clone(),
                }),
            }
        }
        deltas
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.snapshots.len()
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }

    #[must_use]
    pub const fn is_time_traveling(&self) -> bool {
        self.cursor.is_some()
    }

    #[must_use]
    pub fn active_position(&self) -> Option<usize> {
        if self.snapshots.is_empty() {
            return None;
        }
        Some(self.cursor.unwrap_or(self.snapshots.len() - 1))
    }

    #[must_use]
    pub fn active_snapshot(&self) -> Option<&TraceSnapshot> {
        let idx = self.cursor?;
        self.snapshots.get(idx)
    }

    /// Step backward one recorded snapshot.
    pub fn step_back(&mut self) -> Result<(usize, &TraceSnapshot), String> {
        if self.snapshots.is_empty() {
            return Err("no execution trace snapshots recorded yet".to_owned());
        }
        let current = self.cursor.unwrap_or(self.snapshots.len() - 1);
        if current == 0 {
            return Err("already at the earliest recorded trace snapshot (#0)".to_owned());
        }
        let next = current - 1;
        self.cursor = Some(next);
        let snap = self
            .snapshots
            .get(next)
            .ok_or_else(|| "trace snapshot index out of bounds".to_owned())?;
        Ok((next, snap))
    }

    /// Step forward one recorded snapshot when time-traveling.
    ///
    /// Returns `Some((index, snapshot, returned_to_live))` if we were in
    /// time-travel mode; returns `None` when already at the live tip (caller
    /// should execute a real JDWP step).
    pub fn step_forward(&mut self) -> Option<(usize, &TraceSnapshot, bool)> {
        let current = self.cursor?;
        let last = self.snapshots.len().checked_sub(1)?;
        if current >= last {
            self.cursor = None;
            return None;
        }
        let next = current + 1;
        let returned_to_live = next == last;
        if returned_to_live {
            self.cursor = None;
        } else {
            self.cursor = Some(next);
        }
        let snap = self.snapshots.get(next)?;
        Some((next, snap, returned_to_live))
    }

    /// Rewind to the previous breakpoint/exception/watchpoint snapshot, or to
    /// snapshot 0 if none exist before the current cursor.
    pub fn reverse_continue(&mut self) -> Result<(usize, &TraceSnapshot), String> {
        if self.snapshots.is_empty() {
            return Err("no execution trace snapshots recorded yet".to_owned());
        }
        let current = self.cursor.unwrap_or(self.snapshots.len() - 1);
        if current == 0 {
            return Err("already at the earliest recorded trace snapshot (#0)".to_owned());
        }
        let target = (0..current)
            .rev()
            .find(|&idx| {
                self.snapshots.get(idx).is_some_and(|s| {
                    matches!(
                        s.reason.as_str(),
                        "breakpoint" | "exception" | "data breakpoint"
                    )
                })
            })
            .unwrap_or(0);
        self.cursor = Some(target);
        let snap = self
            .snapshots
            .get(target)
            .ok_or_else(|| "trace snapshot index out of bounds".to_owned())?;
        Ok((target, snap))
    }

    /// Jump directly to snapshot `index` (either 0-based position in the ring
    /// buffer or monotonic snapshot `id`).
    pub fn goto(&mut self, index: usize) -> Result<(usize, &TraceSnapshot, bool), String> {
        if self.snapshots.is_empty() {
            return Err("no execution trace snapshots recorded yet".to_owned());
        }
        let pos = if index < self.snapshots.len() {
            index
        } else {
            self.snapshots
                .iter()
                .position(|s| s.id == index as u64)
                .ok_or_else(|| {
                    format!(
                        "trace snapshot #{index} out of range (0..{})",
                        self.snapshots.len()
                    )
                })?
        };
        let is_live = pos + 1 == self.snapshots.len();
        self.cursor = if is_live { None } else { Some(pos) };
        let snap = self
            .snapshots
            .get(pos)
            .ok_or_else(|| "trace snapshot index out of bounds".to_owned())?;
        Ok((pos, snap, is_live))
    }

    /// Return to live execution tip.
    pub const fn exit_time_travel(&mut self) {
        self.cursor = None;
    }

    /// Clear all recorded snapshots and reset time-travel mode.
    pub fn clear(&mut self) {
        self.snapshots.clear();
        self.cursor = None;
    }

    /// Render the active historical snapshot's stack frames in DAP format.
    #[must_use]
    pub fn historical_stack_frames(&self) -> Option<Vec<StackFrame>> {
        let idx = self.cursor?;
        let snap = self.snapshots.get(idx)?;
        let frames = snap
            .frames
            .iter()
            .enumerate()
            .map(|(frame_idx, f)| StackFrame {
                id: encode_historical_frame_id(idx, frame_idx),
                name: if frame_idx == 0 {
                    format!("{} [⏪ #{}/{}]", f.name, idx, self.snapshots.len())
                } else {
                    f.name.clone()
                },
                source: Some(Source {
                    name: f.source_name.clone(),
                    path: f.source_path.clone(),
                    source_reference: f.source_reference,
                }),
                line: f.line,
                column: f.column,
                can_restart: Some(false),
                presentation_hint: f.presentation_hint.clone(),
            })
            .collect();
        Some(frames)
    }

    /// Render DAP scopes for a synthetic historical frame ID.
    #[must_use]
    pub fn historical_scopes(&self, frame_id: u64) -> Option<Vec<Scope>> {
        let (snap_idx, frame_idx) = decode_historical_frame_id(frame_id)?;
        let snap = self.snapshots.get(snap_idx)?;
        if frame_idx != 0 {
            return Some(Vec::new());
        }
        let mut scopes = vec![Scope {
            name: format!("Locals (Snapshot #{snap_idx})"),
            variables_reference: HISTORICAL_LOCALS_VAR_REF_BASE + snap_idx as u64,
            expensive: false,
        }];
        if !snap.changed_locals.is_empty() {
            scopes.push(Scope {
                name: format!("Changed Since Prev ({})", snap.changed_locals.len()),
                variables_reference: HISTORICAL_CHANGED_VAR_REF_BASE + snap_idx as u64,
                expensive: false,
            });
        }
        Some(scopes)
    }

    /// Render DAP variables for a synthetic historical variable reference.
    #[must_use]
    pub fn historical_variables(&self, variables_reference: u64) -> Option<Vec<Variable>> {
        if (HISTORICAL_LOCALS_VAR_REF_BASE..HISTORICAL_CHANGED_VAR_REF_BASE)
            .contains(&variables_reference)
        {
            let snap_idx = (variables_reference - HISTORICAL_LOCALS_VAR_REF_BASE) as usize;
            let snap = self.snapshots.get(snap_idx)?;
            let vars = snap
                .locals
                .iter()
                .map(|v| Variable {
                    name: v.name.clone(),
                    value: v.value.clone(),
                    type_: v.var_type.clone(),
                    variables_reference: 0,
                })
                .collect();
            return Some(vars);
        }
        if variables_reference >= HISTORICAL_CHANGED_VAR_REF_BASE {
            let snap_idx = (variables_reference - HISTORICAL_CHANGED_VAR_REF_BASE) as usize;
            let snap = self.snapshots.get(snap_idx)?;
            let vars = snap
                .changed_locals
                .iter()
                .map(|d| {
                    let value = match &d.previous {
                        Some(old) => format!("{old} → {}", d.current),
                        None => format!("(new) {}", d.current),
                    };
                    Variable {
                        name: d.name.clone(),
                        value,
                        type_: Some("delta".to_owned()),
                        variables_reference: 0,
                    }
                })
                .collect();
            return Some(vars);
        }
        None
    }

    /// Evaluate a simple local-variable identifier against the active historical
    /// snapshot (powers hover & inline ghost-value rewind while time-traveling).
    #[must_use]
    pub fn evaluate_historical(&self, expression: &str) -> Option<(String, Option<String>)> {
        let snap = self.active_snapshot()?;
        let trimmed = expression.trim();
        snap.locals
            .iter()
            .find(|v| v.name == trimmed)
            .map(|v| (v.value.clone(), v.var_type.clone()))
    }

    /// Serialize trace timeline entries for the `executionTrace` DAP request.
    #[must_use]
    pub fn list_entries(&self, limit: usize) -> Vec<serde_json::Value> {
        let total = self.snapshots.len();
        let take = limit.clamp(1, self.capacity);
        let start = total.saturating_sub(take);
        let active = self.active_position();
        self.snapshots
            .iter()
            .enumerate()
            .skip(start)
            .map(|(index, snap)| {
                serde_json::json!({
                    "index": index,
                    "id": snap.id,
                    "active": active == Some(index),
                    "timestampMs": snap.timestamp_ms,
                    "threadId": snap.thread_id,
                    "reason": snap.reason,
                    "description": snap.description,
                    "frameName": snap.frame_name,
                    "file": snap.file,
                    "line": snap.line,
                    "localsCount": snap.locals.len(),
                    "changedLocals": snap.changed_locals,
                    "locals": snap.locals,
                })
            })
            .collect()
    }
}

#[must_use]
pub const fn is_historical_frame_id(frame_id: u64) -> bool {
    frame_id >= HISTORICAL_FRAME_ID_BASE && frame_id < HISTORICAL_LOCALS_VAR_REF_BASE
}

#[must_use]
pub const fn is_historical_var_ref(var_ref: u64) -> bool {
    var_ref >= HISTORICAL_LOCALS_VAR_REF_BASE
}

const fn encode_historical_frame_id(snap_idx: usize, frame_idx: usize) -> u64 {
    HISTORICAL_FRAME_ID_BASE + ((snap_idx as u64) << 8) + ((frame_idx as u64) & 0xFF)
}

const fn decode_historical_frame_id(frame_id: u64) -> Option<(usize, usize)> {
    if !is_historical_frame_id(frame_id) {
        return None;
    }
    let rel = frame_id - HISTORICAL_FRAME_ID_BASE;
    Some(((rel >> 8) as usize, (rel & 0xFF) as usize))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame(name: &str, line: u64) -> Vec<TraceFrame> {
        vec![TraceFrame {
            name: name.to_owned(),
            source_name: Some("App.java".to_owned()),
            source_path: Some("/src/App.java".to_owned()),
            source_reference: None,
            line,
            column: 1,
            presentation_hint: None,
        }]
    }

    #[test]
    fn records_deltas_and_scrubs_back_and_forward() {
        let mut trace = ExecutionTrace::with_capacity(16);
        trace.record(
            1,
            "breakpoint".to_owned(),
            None,
            sample_frame("App.main", 10),
            vec![TraceVariable {
                name: "x".to_owned(),
                value: "1".to_owned(),
                var_type: Some("int".to_owned()),
            }],
        );
        trace.record(
            1,
            "step".to_owned(),
            None,
            sample_frame("App.main", 11),
            vec![
                TraceVariable {
                    name: "x".to_owned(),
                    value: "2".to_owned(),
                    var_type: Some("int".to_owned()),
                },
                TraceVariable {
                    name: "y".to_owned(),
                    value: "10".to_owned(),
                    var_type: Some("int".to_owned()),
                },
            ],
        );
        trace.record(
            1,
            "step".to_owned(),
            None,
            sample_frame("App.main", 12),
            vec![
                TraceVariable {
                    name: "x".to_owned(),
                    value: "3".to_owned(),
                    var_type: Some("int".to_owned()),
                },
                TraceVariable {
                    name: "y".to_owned(),
                    value: "10".to_owned(),
                    var_type: Some("int".to_owned()),
                },
            ],
        );

        assert!(!trace.is_time_traveling());
        assert_eq!(trace.len(), 3);

        // Step back from tip (#2) -> #1
        let (idx, snap) = trace.step_back().unwrap();
        assert_eq!(idx, 1);
        assert_eq!(snap.line, 11);
        assert_eq!(snap.changed_locals.len(), 2);
        assert!(trace.is_time_traveling());
        assert_eq!(
            trace.evaluate_historical("x"),
            Some(("2".to_owned(), Some("int".to_owned())))
        );

        // Inspect historical frames, scopes, and variables
        let frames = trace.historical_stack_frames().unwrap();
        assert_eq!(frames.len(), 1);
        assert!(is_historical_frame_id(frames[0].id));
        let scopes = trace.historical_scopes(frames[0].id).unwrap();
        assert_eq!(scopes.len(), 2); // Locals + Changed Since Prev
        let locals = trace
            .historical_variables(scopes[0].variables_reference)
            .unwrap();
        assert_eq!(locals[0].value, "2");
        let deltas = trace
            .historical_variables(scopes[1].variables_reference)
            .unwrap();
        assert_eq!(deltas[0].value, "1 → 2");

        // Step back again -> #0
        let (idx, snap) = trace.step_back().unwrap();
        assert_eq!(idx, 0);
        assert_eq!(snap.line, 10);
        assert!(trace.step_back().is_err());

        // Step forward -> #1 -> #2 (returns to live)
        let (idx, _, back_live) = trace.step_forward().unwrap();
        assert_eq!(idx, 1);
        assert!(!back_live);
        let (idx, _, back_live) = trace.step_forward().unwrap();
        assert_eq!(idx, 2);
        assert!(back_live);
        assert!(!trace.is_time_traveling());
    }

    #[test]
    fn reverse_continue_jumps_to_previous_breakpoint() {
        let mut trace = ExecutionTrace::with_capacity(16);
        trace.record(
            1,
            "breakpoint".to_owned(),
            None,
            sample_frame("m", 5),
            vec![],
        );
        trace.record(1, "step".to_owned(), None, sample_frame("m", 6), vec![]);
        trace.record(1, "step".to_owned(), None, sample_frame("m", 7), vec![]);

        let (idx, snap) = trace.reverse_continue().unwrap();
        assert_eq!(idx, 0);
        assert_eq!(snap.reason, "breakpoint");
    }
}
