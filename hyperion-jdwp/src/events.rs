// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

use bytes::BytesMut;

use crate::commands::{IdSizes, SUSPEND_ALL, SUSPEND_EVENT_THREAD, SUSPEND_NONE};
use crate::error::{JdwpError, Result};
use crate::replies::{
    get_count, get_i32, get_id, get_string, get_tagged_value, get_u32, get_u8, JdwpValue, Location,
};

/// A set of events delivered by the JVM in a single composite event packet.
#[derive(Debug, Clone)]
pub struct EventSet {
    pub suspend_policy: u8,
    pub events: Vec<Event>,
}

/// Individual JDWP event.
#[derive(Debug, Clone)]
pub enum Event {
    VmStart {
        request_id: u32,
        thread_id: u64,
    },
    VmDeath {
        request_id: u32,
    },
    SingleStep {
        request_id: u32,
        thread_id: u64,
        location: Location,
    },
    Breakpoint {
        request_id: u32,
        thread_id: u64,
        location: Location,
    },
    Exception {
        request_id: u32,
        thread_id: u64,
        throw_location: Location,
        exception_id: u64,
        catch_location: Location,
    },
    ThreadStart {
        request_id: u32,
        thread_id: u64,
    },
    ThreadDeath {
        request_id: u32,
        thread_id: u64,
    },
    ClassPrepare {
        request_id: u32,
        thread_id: u64,
        ref_type_tag: u8,
        type_id: u64,
        signature: String,
        status: i32,
    },
    MethodExitWithReturnValue {
        request_id: u32,
        thread_id: u64,
        location: Location,
        value: JdwpValue,
    },
    FieldAccess {
        request_id: u32,
        thread_id: u64,
        location: Location,
        ref_type_tag: u8,
        type_id: u64,
        field_id: u64,
        object_id: u64,
    },
    FieldModification {
        request_id: u32,
        thread_id: u64,
        location: Location,
        ref_type_tag: u8,
        type_id: u64,
        field_id: u64,
        object_id: u64,
        value_to_be: JdwpValue,
    },
}

impl EventSet {
    /// Parse an event composite command (command_set=64, command=100).
    pub fn parse(buf: &mut BytesMut, id_sizes: &IdSizes) -> Result<Self> {
        let suspend_policy = get_u8(buf, "event suspend policy")?;
        if !matches!(
            suspend_policy,
            SUSPEND_NONE | SUSPEND_EVENT_THREAD | SUSPEND_ALL
        ) {
            return Err(JdwpError::BadReply(format!(
                "invalid event suspend policy: {suspend_policy}"
            )));
        }
        let count = get_count(buf, "event", 1)?;
        let mut events = Vec::with_capacity(count);

        for _ in 0..count {
            let event_kind = get_u8(buf, "event kind")?;
            let event = parse_event(buf, event_kind, *id_sizes)?;
            events.push(event);
        }

        Ok(Self {
            suspend_policy,
            events,
        })
    }
}

fn parse_event(buf: &mut BytesMut, kind: u8, id_sizes: IdSizes) -> Result<Event> {
    match kind {
        // VM_START = 90
        90 => {
            let request_id = get_u32(buf, "VM start request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            Ok(Event::VmStart {
                request_id,
                thread_id,
            })
        }
        // SINGLE_STEP = 1
        1 => {
            let request_id = get_u32(buf, "single-step request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let location = Location::parse(buf, &id_sizes)?;
            Ok(Event::SingleStep {
                request_id,
                thread_id,
                location,
            })
        }
        // BREAKPOINT = 2
        2 => {
            let request_id = get_u32(buf, "breakpoint request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let location = Location::parse(buf, &id_sizes)?;
            Ok(Event::Breakpoint {
                request_id,
                thread_id,
                location,
            })
        }
        // EXCEPTION = 4
        4 => {
            let request_id = get_u32(buf, "exception request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let throw_location = Location::parse(buf, &id_sizes)?;
            // Per the JDWP spec, `exception` here is a *tagged*-objectID (a
            // 1-byte type tag followed by the object ID), unlike the plain
            // objectIDs used elsewhere in this event (e.g. `thread_id`
            // above). Skipping the tag byte previously went unnoticed
            // because nothing read `exception_id`; it also silently shifted
            // every field after it (including `catch_location`) by one byte.
            let _exception_tag = get_u8(buf, "exception object tag")?;
            let exception_id = get_id(buf, id_sizes.object_id_size)?;
            let catch_location = Location::parse(buf, &id_sizes)?;
            Ok(Event::Exception {
                request_id,
                thread_id,
                throw_location,
                exception_id,
                catch_location,
            })
        }
        // THREAD_START = 6
        6 => {
            let request_id = get_u32(buf, "thread-start request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            Ok(Event::ThreadStart {
                request_id,
                thread_id,
            })
        }
        // THREAD_DEATH = 7
        7 => {
            let request_id = get_u32(buf, "thread-death request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            Ok(Event::ThreadDeath {
                request_id,
                thread_id,
            })
        }
        // CLASS_PREPARE = 8
        8 => {
            let request_id = get_u32(buf, "class-prepare request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let ref_type_tag = get_u8(buf, "class-prepare reference type tag")?;
            let type_id = get_id(buf, id_sizes.reference_type_id_size)?;
            let signature = get_string(buf)?;
            let status = get_i32(buf, "class-prepare status")?;
            Ok(Event::ClassPrepare {
                request_id,
                thread_id,
                ref_type_tag,
                type_id,
                signature,
                status,
            })
        }
        // FIELD_ACCESS = 20
        20 => {
            let request_id = get_u32(buf, "field-access request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let location = Location::parse(buf, &id_sizes)?;
            let ref_type_tag = get_u8(buf, "field-access reference type tag")?;
            let type_id = get_id(buf, id_sizes.reference_type_id_size)?;
            let field_id = get_id(buf, id_sizes.field_id_size)?;
            let _object_tag = get_u8(buf, "field-access object tag")?;
            let object_id = get_id(buf, id_sizes.object_id_size)?;
            Ok(Event::FieldAccess {
                request_id,
                thread_id,
                location,
                ref_type_tag,
                type_id,
                field_id,
                object_id,
            })
        }
        // FIELD_MODIFICATION = 21
        21 => {
            let request_id = get_u32(buf, "field-modification request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let location = Location::parse(buf, &id_sizes)?;
            let ref_type_tag = get_u8(buf, "field-modification reference type tag")?;
            let type_id = get_id(buf, id_sizes.reference_type_id_size)?;
            let field_id = get_id(buf, id_sizes.field_id_size)?;
            let _object_tag = get_u8(buf, "field-modification object tag")?;
            let object_id = get_id(buf, id_sizes.object_id_size)?;
            let value_to_be = get_tagged_value(buf, &id_sizes)?;
            Ok(Event::FieldModification {
                request_id,
                thread_id,
                location,
                ref_type_tag,
                type_id,
                field_id,
                object_id,
                value_to_be,
            })
        }
        // METHOD_EXIT_WITH_RETURN_VALUE = 42
        42 => {
            let request_id = get_u32(buf, "method-exit request ID")?;
            let thread_id = get_id(buf, id_sizes.object_id_size)?;
            let location = Location::parse(buf, &id_sizes)?;
            let value = get_tagged_value(buf, &id_sizes)?;
            Ok(Event::MethodExitWithReturnValue {
                request_id,
                thread_id,
                location,
                value,
            })
        }
        // VM_DEATH = 99
        99 => {
            let request_id = get_u32(buf, "VM death request ID")?;
            Ok(Event::VmDeath { request_id })
        }
        _ => Err(JdwpError::UnsupportedEvent(kind)),
    }
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;

    use super::*;

    #[test]
    fn event_set_rejects_negative_count() {
        let mut buf = BytesMut::new();
        buf.put_u8(0);
        buf.put_i32(-1);

        assert!(matches!(
            EventSet::parse(&mut buf, &IdSizes::default()),
            Err(JdwpError::BadReply(message)) if message.contains("negative event count")
        ));
    }

    #[test]
    fn event_set_rejects_unknown_suspend_policy() {
        let mut buf = BytesMut::new();
        buf.put_u8(3);
        buf.put_i32(0);
        assert!(matches!(
            EventSet::parse(&mut buf, &IdSizes::default()),
            Err(JdwpError::BadReply(message)) if message.contains("suspend policy")
        ));
    }

    #[test]
    fn event_set_rejects_truncated_fixed_fields_without_panicking() {
        let mut buf = BytesMut::new();
        buf.put_u8(0);
        buf.put_i32(1);
        buf.put_u8(99); // VM_DEATH requires a four-byte request ID.
        buf.put_u8(1);

        assert!(matches!(
            EventSet::parse(&mut buf, &IdSizes::default()),
            Err(JdwpError::BadReply(message)) if message.contains("VM death request ID")
        ));
    }

    #[test]
    fn event_set_parses_method_exit_with_return_value() {
        let id_sizes = IdSizes::default();
        let mut buf = BytesMut::new();
        buf.put_u8(SUSPEND_NONE);
        buf.put_i32(1);
        buf.put_u8(42);
        buf.put_u32(7);
        buf.put_u64(0x1234); // thread_id
        buf.put_u8(1); // type_tag = CLASS
        buf.put_u64(0x2000); // class_id
        buf.put_u64(0x3000); // method_id
        buf.put_u64(14); // code index
        buf.put_u8(b'I'); // tagged int
        buf.put_i32(42);

        let set = EventSet::parse(&mut buf, &id_sizes).expect("should parse method exit event");
        assert_eq!(set.suspend_policy, SUSPEND_NONE);
        assert_eq!(set.events.len(), 1);
        match &set.events[0] {
            Event::MethodExitWithReturnValue {
                request_id,
                thread_id,
                location,
                value,
            } => {
                assert_eq!(*request_id, 7);
                assert_eq!(*thread_id, 0x1234);
                assert_eq!(location.class_id, 0x2000);
                assert_eq!(location.method_id, 0x3000);
                assert_eq!(location.index, 14);
                assert!(matches!(value, JdwpValue::Int(42)));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn event_set_parses_field_access_and_modification_events() {
        let id_sizes = IdSizes::default();
        let mut buf = BytesMut::new();
        buf.put_u8(SUSPEND_ALL);
        buf.put_i32(2);

        // FieldAccess (kind = 20)
        buf.put_u8(20);
        buf.put_u32(11);
        buf.put_u64(0x100); // thread_id
        buf.put_u8(1);
        buf.put_u64(0x200);
        buf.put_u64(0x300);
        buf.put_u64(4);
        buf.put_u8(1); // ref_type_tag
        buf.put_u64(0x400); // type_id
        buf.put_u64(0x500); // field_id
        buf.put_u8(b'L'); // tagged-objectID tag
        buf.put_u64(0x600); // object_id

        // FieldModification (kind = 21)
        buf.put_u8(21);
        buf.put_u32(12);
        buf.put_u64(0x101);
        buf.put_u8(1);
        buf.put_u64(0x201);
        buf.put_u64(0x301);
        buf.put_u64(8);
        buf.put_u8(1);
        buf.put_u64(0x401);
        buf.put_u64(0x501);
        buf.put_u8(b'L');
        buf.put_u64(0); // static field
        buf.put_u8(b'I');
        buf.put_i32(99);

        let set = EventSet::parse(&mut buf, &id_sizes).expect("should parse field watch events");
        assert_eq!(set.events.len(), 2);
        match &set.events[0] {
            Event::FieldAccess {
                request_id,
                thread_id,
                type_id,
                field_id,
                object_id,
                ..
            } => {
                assert_eq!(*request_id, 11);
                assert_eq!(*thread_id, 0x100);
                assert_eq!(*type_id, 0x400);
                assert_eq!(*field_id, 0x500);
                assert_eq!(*object_id, 0x600);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &set.events[1] {
            Event::FieldModification {
                request_id,
                thread_id,
                type_id,
                field_id,
                object_id,
                value_to_be,
                ..
            } => {
                assert_eq!(*request_id, 12);
                assert_eq!(*thread_id, 0x101);
                assert_eq!(*type_id, 0x401);
                assert_eq!(*field_id, 0x501);
                assert_eq!(*object_id, 0);
                assert!(matches!(value_to_be, JdwpValue::Int(99)));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
