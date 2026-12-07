// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! JVM field watchpoints (DAP `dataBreakpointInfo` + `setDataBreakpoints`) backed
//! by JDWP `FieldAccess` (20) and `FieldModification` (21) event requests.

use hyperion_jdwp::commands::{
    self, Command, EventModifier, EVENT_KIND_FIELD_ACCESS, EVENT_KIND_FIELD_MODIFICATION,
    SUSPEND_ALL,
};
use hyperion_jdwp::replies::{self, FieldInfo, JdwpValue};

use super::expr::is_truthy;
use super::presentation::{format_jdwp_value, jni_sig_to_display};
use super::state::DataWatchpointEntry;
use super::{hit_condition_met, DebugSession};
use crate::types::{
    Breakpoint, DataBreakpointAccessType, DataBreakpointInfoArguments,
    DataBreakpointInfoResponseBody, SetDataBreakpointsArguments, SetDataBreakpointsResponseBody,
};

const ACC_STATIC: i32 = 0x0008;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedDataId {
    class_signature: String,
    field_name: String,
    instance_object_id: Option<u64>,
}

fn encode_data_id(
    class_signature: &str,
    field_name: &str,
    instance_object_id: Option<u64>,
) -> String {
    match instance_object_id {
        Some(obj_id) if obj_id != 0 => {
            format!("field:{class_signature}:{field_name}:obj:{obj_id}")
        }
        _ => format!("field:{class_signature}:{field_name}"),
    }
}

fn parse_data_id(raw: &str) -> Option<ParsedDataId> {
    let rest = raw.strip_prefix("field:")?;
    let (body, instance_object_id) = match rest.rsplit_once(":obj:") {
        Some((prefix, obj_str)) => {
            let obj_id = obj_str.parse::<u64>().ok()?;
            (prefix, (obj_id != 0).then_some(obj_id))
        }
        None => (rest, None),
    };
    let (class_signature, field_name) = body.rsplit_once(':')?;
    if class_signature.is_empty() || field_name.is_empty() {
        return None;
    }
    Some(ParsedDataId {
        class_signature: class_signature.to_owned(),
        field_name: field_name.to_owned(),
        instance_object_id,
    })
}

fn jni_sig_to_simple_class_name(signature: &str) -> String {
    let trimmed = signature
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(signature);
    trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .replace('$', ".")
}

fn class_query_matches_signature(query: &str, signature: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return false;
    }
    if signature == query {
        return true;
    }
    let internal = signature
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(signature);
    let dotted = internal.replace('/', ".");
    if dotted == query {
        return true;
    }
    let normalized_query = query.replace('.', "/");
    if internal == normalized_query {
        return true;
    }
    // Simple name match (e.g., `Counter` matches `Lcom/example/Counter;` or `LCounter;`).
    internal
        .rsplit('/')
        .next()
        .is_some_and(|simple| simple == query || simple.replace('$', ".") == query)
}

impl DebugSession {
    /// Available `DataBreakpointAccessType` modes advertised for this VM.
    fn supported_watchpoint_access_types(&self) -> Vec<DataBreakpointAccessType> {
        let (can_read, can_write) = self.vm_capabilities.map_or((true, true), |caps| {
            (
                caps.can_watch_field_access,
                caps.can_watch_field_modification,
            )
        });
        let mut out = Vec::new();
        if can_read {
            out.push(DataBreakpointAccessType::Read);
        }
        if can_write {
            out.push(DataBreakpointAccessType::Write);
        }
        if can_read && can_write {
            out.push(DataBreakpointAccessType::ReadWrite);
        }
        out
    }

    /// Find a field and its declaring class ID by walking up superclasses.
    async fn find_declaring_field_in_hierarchy(
        &mut self,
        mut type_id: u64,
        field_name: &str,
    ) -> Option<(u64, FieldInfo)> {
        for _ in 0..32 {
            let fields = self.get_fields(type_id).await.ok()?;
            if let Some(field) = fields.iter().find(|f| f.name == field_name) {
                return Some((type_id, field.clone()));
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

    /// Find a loaded class matching either a JNI signature, FQN (`com.example.Foo`),
    /// or simple class name (`Foo`).
    async fn resolve_class_by_query(&mut self, query: &str) -> Option<(u64, String)> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Try direct JNI signature lookup first.
        let direct_sig = if trimmed.starts_with('L') && trimmed.ends_with(';') {
            trimmed.to_owned()
        } else {
            format!("L{};", trimmed.replace('.', "/"))
        };
        if let Some(type_id) = self.resolve_class(&direct_sig).await {
            return Some((type_id, direct_sig));
        }

        // Fall back to scanning loaded classes (handles simple names like `Counter`).
        let loaded = self.fetch_all_loaded_classes().await?;
        let matched = loaded.into_iter().find(|c| {
            (c.status & 2) != 0 && class_query_matches_signature(trimmed, &c.signature)
        })?;
        self.types
            .by_signature
            .insert(matched.signature.clone(), matched.type_id);
        self.types
            .signature_by_id
            .insert(matched.type_id, matched.signature.clone());
        Some((matched.type_id, matched.signature))
    }

    async fn fetch_all_loaded_classes(&mut self) -> Option<Vec<replies::LoadedClass>> {
        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();
        let reply = conn
            .send_command(Command::vm_all_classes_with_generic())
            .await
            .ok()?;
        let mut data = reply.data;
        let classes = replies::parse_all_classes_with_generic(&mut data, &id_sizes).ok()?;
        self.types.all_classes = Some(classes.clone());
        Some(classes)
    }

    /// Resolve the `this` object of a stopped frame (returns `None` for static frames).
    async fn frame_this_object(&self, thread_id: u64, frame_id: u64) -> Option<u64> {
        let conn = self.connection.as_ref()?;
        let id_sizes = *conn.id_sizes();
        let reply = conn
            .send_command(Command::stack_frame_this_object(
                thread_id,
                frame_id,
                id_sizes.object_id_size,
                id_sizes.frame_id_size,
            ))
            .await
            .ok()?;
        let mut data = reply.data;
        match replies::get_tagged_value(&mut data, &id_sizes).ok()? {
            JdwpValue::Object { object_id, .. } if object_id != 0 => Some(object_id),
            _ => None,
        }
    }

    // ---- Handler: dataBreakpointInfo ----

    pub async fn handle_data_breakpoint_info(
        &mut self,
        args: DataBreakpointInfoArguments,
    ) -> Result<DataBreakpointInfoResponseBody, String> {
        let access_types = self.supported_watchpoint_access_types();
        if access_types.is_empty() {
            return Ok(DataBreakpointInfoResponseBody {
                data_id: None,
                description: "Target JVM does not support field watchpoints".to_owned(),
                access_types: None,
                can_persist: Some(false),
            });
        }

        let name = args.name.trim();
        if name.is_empty() {
            return Ok(DataBreakpointInfoResponseBody {
                data_id: None,
                description: "Field name cannot be empty".to_owned(),
                access_types: None,
                can_persist: Some(false),
            });
        }

        // Case 1: variablesReference points to an expanded object.
        if let Some(var_ref) = args.variables_reference.filter(|&r| r != 0) {
            if let Some(obj_ref) = self.variables.objects.get(&var_ref).cloned() {
                if let Some(type_id) = self.runtime_type(obj_ref.object_id).await {
                    if let Some((decl_id, field)) =
                        self.find_declaring_field_in_hierarchy(type_id, name).await
                    {
                        if let Some(decl_sig) = self.get_class_signature(decl_id).await {
                            let is_static = (field.mod_bits & ACC_STATIC) != 0;
                            let instance_id = (!is_static).then_some(obj_ref.object_id);
                            return Ok(Self::build_data_bp_info(
                                &decl_sig,
                                &field,
                                instance_id,
                                access_types,
                            ));
                        }
                    }
                }
            }

            // Or variablesReference is a Locals scope: look for a field on `this` or the frame's class.
            if let Some(&scope) = self.variables.scopes.get(&var_ref) {
                if let Some(info) = self
                    .resolve_field_in_scope(
                        scope.thread_id,
                        scope.frame_id,
                        scope.class_id,
                        name,
                        &access_types,
                    )
                    .await
                {
                    return Ok(info);
                }
            }
        }

        // Case 2: Qualified `ClassName.fieldName` or `this.fieldName` (works even without variablesReference).
        if let Some((qualifier, field_name)) = name.rsplit_once('.') {
            let qualifier = qualifier.trim();
            let field_name = field_name.trim();
            if !field_name.is_empty() {
                if qualifier == "this" {
                    if let Some(scope) = args
                        .frame_id
                        .and_then(|fid| self.variables.scopes.get(&fid).copied())
                    {
                        if let Some(info) = self
                            .resolve_field_in_scope(
                                scope.thread_id,
                                scope.frame_id,
                                scope.class_id,
                                field_name,
                                &access_types,
                            )
                            .await
                        {
                            return Ok(info);
                        }
                    }
                }

                if let Some((type_id, _sig)) = self.resolve_class_by_query(qualifier).await {
                    if let Some((decl_id, field)) = self
                        .find_declaring_field_in_hierarchy(type_id, field_name)
                        .await
                    {
                        if let Some(decl_sig) = self.get_class_signature(decl_id).await {
                            return Ok(Self::build_data_bp_info(
                                &decl_sig,
                                &field,
                                None,
                                access_types,
                            ));
                        }
                    }
                }
            }
        }

        // Case 3: Unqualified field name with frameId -> resolve against frame's `this` / class.
        if let Some(scope) = args
            .frame_id
            .and_then(|fid| self.variables.scopes.get(&fid).copied())
        {
            if let Some(info) = self
                .resolve_field_in_scope(
                    scope.thread_id,
                    scope.frame_id,
                    scope.class_id,
                    name,
                    &access_types,
                )
                .await
            {
                return Ok(info);
            }
        }

        Ok(DataBreakpointInfoResponseBody {
            data_id: None,
            description: format!("Cannot set watchpoint on '{name}' (not a resolved JVM field)"),
            access_types: None,
            can_persist: Some(false),
        })
    }

    async fn resolve_field_in_scope(
        &mut self,
        thread_id: u64,
        frame_id: u64,
        class_id: u64,
        field_name: &str,
        access_types: &[DataBreakpointAccessType],
    ) -> Option<DataBreakpointInfoResponseBody> {
        let this_id = self.frame_this_object(thread_id, frame_id).await;
        let search_type_id = match this_id {
            Some(obj_id) => self.runtime_type(obj_id).await.unwrap_or(class_id),
            None => class_id,
        };
        let (decl_id, field) = self
            .find_declaring_field_in_hierarchy(search_type_id, field_name)
            .await?;
        let decl_sig = self.get_class_signature(decl_id).await?;
        let is_static = (field.mod_bits & ACC_STATIC) != 0;
        let instance_id = (!is_static).then_some(this_id).flatten();
        Some(Self::build_data_bp_info(
            &decl_sig,
            &field,
            instance_id,
            access_types.to_vec(),
        ))
    }

    fn build_data_bp_info(
        decl_sig: &str,
        field: &FieldInfo,
        instance_id: Option<u64>,
        access_types: Vec<DataBreakpointAccessType>,
    ) -> DataBreakpointInfoResponseBody {
        let data_id = encode_data_id(decl_sig, &field.name, instance_id);
        let simple_class = jni_sig_to_simple_class_name(decl_sig);
        let field_type = jni_sig_to_display(&field.signature);
        let description = match instance_id {
            Some(obj_id) => {
                format!(
                    "{simple_class}.{} ({field_type}, instance #{obj_id:x})",
                    field.name
                )
            }
            None => format!("{simple_class}.{} ({field_type})", field.name),
        };
        DataBreakpointInfoResponseBody {
            data_id: Some(data_id),
            description,
            access_types: Some(access_types),
            can_persist: Some(instance_id.is_none()),
        }
    }

    // ---- Handler: setDataBreakpoints ----

    pub async fn handle_set_data_breakpoints(
        &mut self,
        args: SetDataBreakpointsArguments,
    ) -> Result<SetDataBreakpointsResponseBody, String> {
        let _ = self.conn()?;
        self.clear_all_data_watchpoints().await;

        let mut response_breakpoints = Vec::with_capacity(args.breakpoints.len());
        for bp in args.breakpoints {
            let id = self.breakpoints.next_id;
            self.breakpoints.next_id += 1;

            let Some(parsed) = parse_data_id(&bp.data_id) else {
                response_breakpoints.push(Breakpoint {
                    id: Some(id),
                    verified: false,
                    message: Some(format!("Invalid data breakpoint id: {}", bp.data_id)),
                    line: None,
                    source: None,
                });
                continue;
            };

            let Some(type_id) = self.resolve_class(&parsed.class_signature).await else {
                response_breakpoints.push(Breakpoint {
                    id: Some(id),
                    verified: false,
                    message: Some(format!(
                        "Class not loaded: {}",
                        jni_sig_to_simple_class_name(&parsed.class_signature)
                    )),
                    line: None,
                    source: None,
                });
                continue;
            };

            let Some((decl_id, field)) = self
                .find_declaring_field_in_hierarchy(type_id, &parsed.field_name)
                .await
            else {
                response_breakpoints.push(Breakpoint {
                    id: Some(id),
                    verified: false,
                    message: Some(format!(
                        "Field '{}' not found on {}",
                        parsed.field_name,
                        jni_sig_to_simple_class_name(&parsed.class_signature)
                    )),
                    line: None,
                    source: None,
                });
                continue;
            };

            let access_type = bp.access_type.unwrap_or(DataBreakpointAccessType::Write);
            let display_name = format!(
                "{}.{}",
                jni_sig_to_simple_class_name(&parsed.class_signature),
                field.name
            );

            match self
                .install_data_watchpoint_requests(
                    decl_id,
                    field.field_id,
                    parsed.instance_object_id,
                    access_type,
                )
                .await
            {
                Ok(requests) => {
                    self.breakpoints.data_watchpoints.push(DataWatchpointEntry {
                        display_name: display_name.clone(),
                        ref_type_id: decl_id,
                        field_id: field.field_id,
                        instance_object_id: parsed.instance_object_id,
                        access_type,
                        condition: bp.condition.filter(|c| !c.trim().is_empty()),
                        hit_condition: bp.hit_condition.filter(|c| !c.trim().is_empty()),
                        hits: 0,
                        requests,
                    });
                    response_breakpoints.push(Breakpoint {
                        id: Some(id),
                        verified: true,
                        message: Some(format!("Watching {display_name} ({access_type:?})")),
                        line: None,
                        source: None,
                    });
                }
                Err(error) => {
                    response_breakpoints.push(Breakpoint {
                        id: Some(id),
                        verified: false,
                        message: Some(error),
                        line: None,
                        source: None,
                    });
                }
            }
        }

        Ok(SetDataBreakpointsResponseBody {
            breakpoints: response_breakpoints,
        })
    }

    async fn install_data_watchpoint_requests(
        &self,
        ref_type_id: u64,
        field_id: u64,
        instance_object_id: Option<u64>,
        access_type: DataBreakpointAccessType,
    ) -> Result<Vec<(u8, u32)>, String> {
        let conn = self.conn()?;
        let id_sizes = *conn.id_sizes();
        let kinds: &[u8] = match access_type {
            DataBreakpointAccessType::Read => &[EVENT_KIND_FIELD_ACCESS],
            DataBreakpointAccessType::Write => &[EVENT_KIND_FIELD_MODIFICATION],
            DataBreakpointAccessType::ReadWrite => {
                &[EVENT_KIND_FIELD_ACCESS, EVENT_KIND_FIELD_MODIFICATION]
            }
        };

        let mut modifiers = vec![EventModifier::FieldOnly {
            ref_type_id,
            field_id,
        }];
        if let Some(obj_id) = instance_object_id {
            modifiers.push(EventModifier::InstanceOnly(obj_id));
        }

        let mut installed = Vec::with_capacity(kinds.len());
        for &kind in kinds {
            let reply = conn
                .send_command(Command::event_request_set(
                    kind,
                    SUSPEND_ALL,
                    &modifiers,
                    &id_sizes,
                ))
                .await;
            match reply {
                Ok(r) => {
                    let mut data = r.data;
                    let req_id =
                        replies::parse_event_request_set(&mut data).map_err(|e| e.to_string())?;
                    installed.push((kind, req_id));
                }
                Err(error) => {
                    for (prev_kind, prev_id) in installed {
                        let _ = conn
                            .send_command(Command::event_request_clear(prev_kind, prev_id))
                            .await;
                    }
                    return Err(format!("failed to install JDWP watchpoint: {error}"));
                }
            }
        }
        Ok(installed)
    }

    async fn clear_all_data_watchpoints(&mut self) {
        let existing = std::mem::take(&mut self.breakpoints.data_watchpoints);
        let Ok(conn) = self.conn() else {
            return;
        };
        for entry in existing {
            for (kind, req_id) in entry.requests {
                let _ = conn
                    .send_command(Command::event_request_clear(kind, req_id))
                    .await;
            }
        }
    }

    /// Temporarily clear active field watchpoint JDWP requests while evaluating
    /// expressions or formatting `toString()` to avoid re-entrant deadlocks.
    pub(super) async fn suspend_data_watchpoints(&mut self) {
        let mut to_clear = Vec::new();
        for entry in &mut self.breakpoints.data_watchpoints {
            to_clear.append(&mut entry.requests);
        }
        let Ok(conn) = self.conn() else {
            return;
        };
        for (kind, req_id) in to_clear {
            if let Err(error) = conn
                .send_command(Command::event_request_clear(kind, req_id))
                .await
            {
                tracing::warn!("failed to suspend data watchpoint {req_id}: {error}");
            }
        }
    }

    /// Re-install field watchpoint JDWP requests after evaluation completes.
    pub(super) async fn resume_data_watchpoints(&mut self) {
        if self.connection.is_none() || self.breakpoints.data_watchpoints.is_empty() {
            return;
        }
        let specs: Vec<(usize, u64, u64, Option<u64>, DataBreakpointAccessType)> = self
            .breakpoints
            .data_watchpoints
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                (
                    idx,
                    e.ref_type_id,
                    e.field_id,
                    e.instance_object_id,
                    e.access_type,
                )
            })
            .collect();
        for (idx, ref_type_id, field_id, instance_object_id, access_type) in specs {
            match self
                .install_data_watchpoint_requests(
                    ref_type_id,
                    field_id,
                    instance_object_id,
                    access_type,
                )
                .await
            {
                Ok(reqs) => {
                    if let Some(entry) = self.breakpoints.data_watchpoints.get_mut(idx) {
                        entry.requests = reqs;
                    }
                }
                Err(error) => {
                    tracing::warn!("failed to restore data watchpoint: {error}");
                }
            }
        }
    }

    /// Evaluate optional condition/hitCondition on a field watchpoint event.
    /// Returns `Some(description)` when the debuggee should stay stopped, or
    /// `None` when the event should auto-resume.
    pub async fn should_stop_for_watchpoint(
        &mut self,
        request_id: u32,
        thread_id: u64,
        value_to_be: Option<&JdwpValue>,
    ) -> Option<String> {
        let Some(entry_idx) = self
            .breakpoints
            .data_watchpoints
            .iter()
            .position(|e| e.requests.iter().any(|&(_, rid)| rid == request_id))
        else {
            return Some("Field watchpoint hit".to_owned());
        };

        let condition = self.breakpoints.data_watchpoints[entry_idx]
            .condition
            .clone();
        if let Some(cond) = condition {
            if let Some(Ok(result)) = self.evaluate_in_top_frame(thread_id, &cond).await {
                if !is_truthy(&result) {
                    return None;
                }
            }
        }

        let entry = &mut self.breakpoints.data_watchpoints[entry_idx];
        entry.hits += 1;
        let hits = entry.hits;
        let hit_condition = entry.hit_condition.clone();
        let display_name = entry.display_name.clone();
        if let Some(hc) = hit_condition {
            if !hit_condition_met(&hc, hits) {
                return None;
            }
        }

        let description = match value_to_be {
            Some(val) => {
                let formatted = match val {
                    JdwpValue::Object {
                        tag: replies::tag::STRING,
                        object_id,
                    } if *object_id != 0 => self
                        .resolve_string_value(*object_id)
                        .await
                        .map_or_else(|| format_jdwp_value(val), |s| format!("\"{s}\"")),
                    _ => format_jdwp_value(val),
                };
                format!("Watchpoint modified: {display_name} = {formatted}")
            }
            None => format!("Watchpoint accessed: {display_name}"),
        };

        Some(description)
    }

    /// Helper used by `commands::EVENT_KIND_FIELD_*` consumers (unused-import guard).
    #[allow(dead_code)]
    const fn _watchpoint_kinds() -> (u8, u8) {
        (
            commands::EVENT_KIND_FIELD_ACCESS,
            commands::EVENT_KIND_FIELD_MODIFICATION,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_id_round_trips_for_static_and_instance_fields() {
        let static_id = encode_data_id("Lcom/example/Counter;", "total", None);
        assert_eq!(static_id, "field:Lcom/example/Counter;:total");
        assert_eq!(
            parse_data_id(&static_id),
            Some(ParsedDataId {
                class_signature: "Lcom/example/Counter;".to_owned(),
                field_name: "total".to_owned(),
                instance_object_id: None,
            })
        );

        let inst_id = encode_data_id("Lcom/example/Counter;", "count", Some(42));
        assert_eq!(inst_id, "field:Lcom/example/Counter;:count:obj:42");
        assert_eq!(
            parse_data_id(&inst_id),
            Some(ParsedDataId {
                class_signature: "Lcom/example/Counter;".to_owned(),
                field_name: "count".to_owned(),
                instance_object_id: Some(42),
            })
        );

        assert_eq!(parse_data_id("invalid"), None);
    }

    #[test]
    fn class_query_matches_fqn_jni_and_simple_names() {
        assert!(class_query_matches_signature(
            "Counter",
            "Lcom/example/Counter;"
        ));
        assert!(class_query_matches_signature(
            "com.example.Counter",
            "Lcom/example/Counter;"
        ));
        assert!(class_query_matches_signature(
            "Lcom/example/Counter;",
            "Lcom/example/Counter;"
        ));
        assert!(!class_query_matches_signature(
            "Other",
            "Lcom/example/Counter;"
        ));
    }
}
