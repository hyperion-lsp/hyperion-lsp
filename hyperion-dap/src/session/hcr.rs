// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Hot Code Replace (`VirtualMachine.RedefineClasses`).
//!
//! Redefines already-loaded classes in a live debuggee JVM from updated
//! `.class` files or base64-encoded bytecode, invalidates cached metadata and
//! line tables for the redefined classes, and rebinds breakpoints to the new
//! line numbers.

use hyperion_jdwp::commands::Command;
use hyperion_jdwp::error::JdwpError;
use hyperion_jdwp::replies::{self, VmCapabilities};

use super::presentation::jni_sig_to_display;
use super::DebugSession;
use crate::types::{RedefineClassInput, RedefineClassesArguments, RedefineClassesResponseBody};

impl DebugSession {
    /// Query and cache `VirtualMachine.CapabilitiesNew` from the debuggee.
    pub(super) async fn vm_capabilities(&mut self) -> Result<VmCapabilities, String> {
        if let Some(caps) = self.vm_capabilities {
            return Ok(caps);
        }
        let reply = self
            .conn()?
            .send_command(Command::vm_capabilities_new())
            .await
            .map_err(|e| format!("failed to query VM capabilities: {e}"))?;
        let mut data = reply.data;
        let caps = replies::parse_vm_capabilities_new(&mut data)
            .map_err(|e| format!("failed to decode VM capabilities: {e}"))?;
        self.vm_capabilities = Some(caps);
        Ok(caps)
    }

    /// Handle a DAP `redefineClasses` / `hotCodeReplace` request.
    pub async fn handle_redefine_classes(
        &mut self,
        args: RedefineClassesArguments,
    ) -> Result<RedefineClassesResponseBody, String> {
        let mut inputs = args.classes;
        for path in args.class_files {
            inputs.push(RedefineClassInput {
                class_name: None,
                class_file_path: Some(path),
                bytecode_base64: None,
            });
        }
        if inputs.is_empty() {
            return Err("redefineClasses requires at least one class file or bytecode entry".into());
        }

        let caps = self.vm_capabilities().await?;
        if !caps.can_redefine_classes {
            return Err(
                "target JVM does not support class redefinition (canRedefineClasses=false)".into(),
            );
        }

        let id_sizes = *self.id_sizes()?;
        let mut to_redefine: Vec<(u64, u8, String, Vec<u8>)> = Vec::new();
        let mut not_loaded_classes: Vec<String> = Vec::new();

        for input in inputs {
            let bytecode = load_class_bytes(&input)?;
            let signature = match input.class_name.as_deref() {
                Some(name) if !name.trim().is_empty() => normalize_class_signature(name),
                _ => {
                    let internal = parse_class_file_internal_name(&bytecode)?;
                    format!("L{internal};")
                }
            };
            let display = jni_sig_to_display(&signature);

            let reply = self
                .conn()?
                .send_command(Command::vm_classes_by_signature(&signature))
                .await
                .map_err(|e| format!("failed to look up loaded class {display}: {e}"))?;
            let mut data = reply.data;
            let loaded = replies::parse_classes_by_signature(&mut data, &id_sizes)
                .map_err(|e| format!("failed to decode classes for {display}: {e}"))?;

            let prepared: Vec<_> = loaded.into_iter().filter(|c| c.status & 2 != 0).collect();
            if prepared.is_empty() {
                not_loaded_classes.push(display);
                continue;
            }
            for class in prepared {
                self.types
                    .by_signature
                    .insert(signature.clone(), class.type_id);
                self.types
                    .signature_by_id
                    .insert(class.type_id, signature.clone());
                to_redefine.push((
                    class.type_id,
                    class.ref_type_tag,
                    display.clone(),
                    bytecode.clone(),
                ));
            }
        }

        if to_redefine.is_empty() {
            return Ok(RedefineClassesResponseBody {
                changed_classes: Vec::new(),
                not_loaded_classes,
            });
        }

        let wire_pairs: Vec<(u64, &[u8])> = to_redefine
            .iter()
            .map(|(type_id, _, _, bytes)| (*type_id, bytes.as_slice()))
            .collect();
        self.conn()?
            .send_command(Command::vm_redefine_classes(&wire_pairs, &id_sizes))
            .await
            .map_err(format_redefine_error)?;

        let mut changed_classes = Vec::with_capacity(to_redefine.len());
        let mut redefined_ids = Vec::with_capacity(to_redefine.len());
        for (class_id, ref_type_tag, display, _) in to_redefine {
            self.invalidate_class_metadata(class_id);
            redefined_ids.push((class_id, ref_type_tag));
            if !changed_classes.contains(&display) {
                changed_classes.push(display);
            }
        }
        self.variables.cached.clear();

        let bp_events = self.rebind_classes_after_redefine(&redefined_ids).await;
        self.pending_breakpoint_events.extend(bp_events);

        Ok(RedefineClassesResponseBody {
            changed_classes,
            not_loaded_classes,
        })
    }

    fn invalidate_class_metadata(&mut self, class_id: u64) {
        self.types.methods.remove(&class_id);
        self.types.fields.remove(&class_id);
        self.types.supertypes.remove(&class_id);
        self.types.source_files.remove(&class_id);
        self.types.line_tables.retain(|&(cid, _), _| cid != class_id);
    }
}

fn load_class_bytes(input: &RedefineClassInput) -> Result<Vec<u8>, String> {
    if let Some(b64) = input.bytecode_base64.as_deref() {
        return decode_base64(b64);
    }
    if let Some(path) = input.class_file_path.as_deref() {
        return std::fs::read(path)
            .map_err(|e| format!("failed to read class file '{path}': {e}"));
    }
    Err("each redefineClasses entry must provide classFilePath or bytecodeBase64".to_owned())
}

fn format_redefine_error(error: JdwpError) -> String {
    match error {
        JdwpError::Protocol(hyperion_jdwp::error::JdwpErrorCode(code)) => {
            let detail = match code {
                60 => "invalid class file format",
                61 => "circular class definition",
                62 => "new bytecode failed JVM verification",
                63 => "adding methods is not supported by this JVM",
                64 => "adding or removing fields (schema change) is not supported by this JVM",
                66 => "changing class hierarchy is not supported by this JVM",
                67 => "deleting methods is not supported by this JVM",
                68 => "unsupported class file version",
                69 => "class name in bytecode does not match the loaded class",
                70 => "changing class modifiers is not supported by this JVM",
                71 => "changing method modifiers is not supported by this JVM",
                99 => "RedefineClasses is not implemented by this JVM",
                _ => return format!("Hot Code Replace failed (JDWP error {code})"),
            };
            format!("Hot Code Replace failed: {detail} (JDWP error {code})")
        }
        other => format!("Hot Code Replace failed: {other}"),
    }
}

/// Normalize a class name (`com.example.Foo`, `com/example/Foo`, or
/// `Lcom/example/Foo;`) into a JNI signature (`Lcom/example/Foo;`).
pub(crate) fn normalize_class_signature(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.starts_with('L') && trimmed.ends_with(';') {
        return trimmed.replace('.', "/");
    }
    format!("L{};", trimmed.replace('.', "/"))
}

/// Parse the JVM internal name (`com/example/Foo`) of `this_class` directly
/// from a `.class` file's constant pool header.
pub(crate) fn parse_class_file_internal_name(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() < 10 || &bytes[..4] != b"\xCA\xFE\xBA\xBE" {
        return Err("invalid .class file: missing 0xCAFEBABE magic header".to_owned());
    }
    let cp_count = read_u16(bytes, 8)? as usize;
    if cp_count == 0 {
        return Err("invalid .class file: empty constant pool".to_owned());
    }

    let mut utf8s: Vec<Option<String>> = vec![None; cp_count];
    let mut class_name_indices: Vec<Option<u16>> = vec![None; cp_count];

    let mut pos = 10usize;
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = *bytes
            .get(pos)
            .ok_or("truncated constant pool in .class file")?;
        pos += 1;
        match tag {
            1 => {
                // CONSTANT_Utf8
                let len = read_u16(bytes, pos)? as usize;
                pos += 2;
                let slice = bytes
                    .get(pos..pos + len)
                    .ok_or("truncated Utf8 entry in .class file")?;
                utf8s[idx] = Some(String::from_utf8_lossy(slice).into_owned());
                pos += len;
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                // Integer, Float, Fieldref, Methodref, InterfaceMethodref, NameAndType, Dynamic, InvokeDynamic
                pos += 4;
            }
            5 | 6 => {
                // Long, Double take two constant pool slots
                pos += 8;
                idx += 1;
            }
            7 => {
                // CONSTANT_Class
                let name_index = read_u16(bytes, pos)?;
                class_name_indices[idx] = Some(name_index);
                pos += 2;
            }
            8 | 16 | 19 | 20 => {
                // String, MethodType, Module, Package
                pos += 2;
            }
            15 => {
                // MethodHandle
                pos += 3;
            }
            other => {
                return Err(format!(
                    "unsupported constant pool tag {other} in .class file"
                ));
            }
        }
        idx += 1;
    }

    // access_flags (u2), this_class (u2)
    let this_class_index = read_u16(bytes, pos + 2)? as usize;
    let name_index = class_name_indices
        .get(this_class_index)
        .and_then(|v| *v)
        .ok_or("invalid this_class index in .class file")? as usize;
    utf8s
        .get(name_index)
        .and_then(Clone::clone)
        .ok_or_else(|| "invalid this_class Utf8 entry in .class file".to_owned())
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or("unexpected end of .class file")?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

/// Standard RFC 4648 base64 decoder (ignores ASCII whitespace).
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !filtered.len().is_multiple_of(4) {
        return Err("invalid base64 bytecode length".to_owned());
    }
    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    for chunk in filtered.as_chunks::<4>().0 {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = b64_val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = b64_val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding".to_owned());
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(format!("invalid base64 character '{}'", byte as char)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dotted_slashed_and_jni_class_names() {
        assert_eq!(
            normalize_class_signature("com.example.App"),
            "Lcom/example/App;"
        );
        assert_eq!(
            normalize_class_signature("com/example/App"),
            "Lcom/example/App;"
        );
        assert_eq!(
            normalize_class_signature("Lcom/example/App;"),
            "Lcom/example/App;"
        );
    }

    #[test]
    fn parses_this_class_name_with_two_slot_cp_entry() {
        let mut class_bytes = Vec::new();
        class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        class_bytes.extend_from_slice(&0u16.to_be_bytes()); // minor
        class_bytes.extend_from_slice(&65u16.to_be_bytes()); // major
        class_bytes.extend_from_slice(&5u16.to_be_bytes()); // cp_count = 5 (indices 1..4)
        // #1: Long (takes #1 and #2)
        class_bytes.push(5);
        class_bytes.extend_from_slice(&42i64.to_be_bytes());
        // #3: Utf8 "com/example/Reloaded"
        let name = b"com/example/Reloaded";
        class_bytes.push(1);
        class_bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        class_bytes.extend_from_slice(name);
        // #4: Class -> #3
        class_bytes.push(7);
        class_bytes.extend_from_slice(&3u16.to_be_bytes());
        // access_flags = 0x0021, this_class = #4
        class_bytes.extend_from_slice(&0x0021u16.to_be_bytes());
        class_bytes.extend_from_slice(&4u16.to_be_bytes());

        assert_eq!(
            parse_class_file_internal_name(&class_bytes).unwrap(),
            "com/example/Reloaded"
        );
    }

    #[test]
    fn decodes_standard_base64() {
        assert_eq!(decode_base64("yv66vg==").unwrap(), b"\xCA\xFE\xBA\xBE");
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert!(decode_base64("not!valid").is_err());
    }
}
