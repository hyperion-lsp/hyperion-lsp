// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Reads the declarations of a class file without building the whole class.
//!
//! Indexing a JDK or a dependency reads tens of thousands of classes and keeps
//! only their declarations: names, descriptors, signatures and flags. A general
//! class-file parser resolves every constant and decodes every attribute first.
//! This reader notes where the constants are and decodes the ones a declaration
//! names.
//!
//! It only answers for classes it reads with certainty. For a Kotlin class,
//! whose declarations live in a metadata annotation, and for anything it finds
//! malformed or unusual, it returns [`None`] and the caller uses the general
//! parser, which stays the authority on what is an error. The contents of
//! method bodies and of attributes that carry no declaration are bounded but
//! not inspected, so damage confined to them does not hide a class.

use crate::descriptor::{DescriptorType, MethodDescriptor};
use crate::extractor::{
    parameter_names_from_slots, ClassSymbols, FieldSymbol, GenericSupertype, MethodSymbol,
    SignatureParts,
};
use crate::parser::{extract_package, internal_name_to_binary_name, member_source_name, InnerName};

const MAGIC: u32 = 0xCAFE_BABE;
const KOTLIN_METADATA: &[u8] = b"Lkotlin/Metadata;";

const ACC_PUBLIC: u16 = 0x0001;
const ACC_PRIVATE: u16 = 0x0002;
const ACC_PROTECTED: u16 = 0x0004;
const ACC_STATIC: u16 = 0x0008;
const ACC_FINAL: u16 = 0x0010;
const ACC_BRIDGE: u16 = 0x0040;
const ACC_VARARGS: u16 = 0x0080;
const ACC_NATIVE: u16 = 0x0100;
const ACC_INTERFACE: u16 = 0x0200;
const ACC_ABSTRACT: u16 = 0x0400;
const ACC_SYNTHETIC: u16 = 0x1000;
const ACC_MODULE: u16 = 0x8000;

/// The declarations of one class that source code can name.
#[derive(Debug, Clone)]
pub struct ClassDeclarations {
    /// Source form of the class name (`java.util.Map.Entry`).
    pub source_name: String,
    /// Whether the class is a static member of another class.
    pub is_static_member: bool,
    /// Parameterized supertypes from the class signature.
    pub generic_supertypes: Vec<GenericSupertype>,
    /// The class and its members. Bridges and synthetic methods are left out:
    /// they are linkage, not declarations.
    pub symbols: ClassSymbols,
}

/// What a class file declares.
#[derive(Debug, Clone)]
pub enum DeclaredClass {
    /// A class with a name other source files can use.
    Named(Box<ClassDeclarations>),
    /// An anonymous or local class.
    Unnameable,
}

/// Read the declarations of `bytes`, or `None` when the general parser must
/// decide what the class holds.
#[must_use]
pub fn read_declared_class(bytes: &[u8]) -> Option<DeclaredClass> {
    let mut reader = Reader { bytes, at: 0 };
    if reader.u4()? != MAGIC {
        return None;
    }
    reader.skip(2)?;
    let major_version = reader.u2()?;
    let pool = ConstantPool::read(&mut reader, major_version)?;

    let access = reader.u2()?;
    if access & ACC_MODULE != 0 {
        return None;
    }
    let this_class = pool.class_name(reader.u2()?)?;
    let super_class = match reader.u2()? {
        0 => None,
        index => Some(pool.class_name(index)?),
    };
    let interface_count = reader.u2()?;
    let mut interfaces = Vec::with_capacity(interface_count.into());
    for _ in 0..interface_count {
        interfaces.push(internal_name_to_binary_name(pool.class_name(reader.u2()?)?));
    }

    // The class attributes follow the members, but decide whether the members
    // are wanted at all.
    let members = reader;
    reader.skip_members()?;
    reader.skip_members()?;
    let attributes = ClassAttributes::read(&mut reader, &pool)?;
    if reader.at != bytes.len() {
        return None;
    }
    if attributes.is_local {
        return Some(DeclaredClass::Unnameable);
    }
    let Some(source_name) = member_source_name(this_class, &|name| {
        attributes
            .inner_classes
            .iter()
            .find(|entry| entry.inner == name)
            .map(|entry| InnerName {
                outer: entry.outer,
                name: entry.name,
            })
    }) else {
        return Some(DeclaredClass::Unnameable);
    };

    let mut reader = members;
    let fields = read_fields(&mut reader, &pool)?;
    let methods = read_methods(&mut reader, &pool, access & ACC_INTERFACE != 0)?;
    let signature = attributes.signature.map(SignatureParts::new);
    let fqn = internal_name_to_binary_name(this_class);
    Some(DeclaredClass::Named(Box::new(ClassDeclarations {
        source_name,
        is_static_member: attributes
            .inner_classes
            .iter()
            .any(|entry| entry.inner == this_class && entry.access & ACC_STATIC != 0),
        generic_supertypes: signature
            .as_ref()
            .map(SignatureParts::generic_supertypes)
            .unwrap_or_default(),
        symbols: ClassSymbols {
            package: extract_package(&fqn),
            fqn,
            super_class: super_class.map(internal_name_to_binary_name),
            interfaces,
            methods,
            fields,
            type_parameters: signature
                .as_ref()
                .map(SignatureParts::type_parameters)
                .unwrap_or_default(),
            is_interface: access & ACC_INTERFACE != 0,
            is_abstract: access & ACC_ABSTRACT != 0,
            is_final: access & ACC_FINAL != 0,
            is_public: access & ACC_PUBLIC != 0,
            is_deprecated: attributes.is_deprecated,
        },
    })))
}

fn read_fields<'a>(reader: &mut Reader<'a>, pool: &ConstantPool<'a>) -> Option<Vec<FieldSymbol>> {
    let count = reader.u2()?;
    let mut fields = Vec::with_capacity(count.into());
    for _ in 0..count {
        let access = reader.u2()?;
        let name = pool.utf8(reader.u2()?)?;
        if !is_unqualified_name(name) {
            return None;
        }
        let field_type =
            crate::descriptor::parse_field_descriptor(pool.utf8(reader.u2()?)?).ok()?;
        let mut is_deprecated = false;
        reader.attributes(pool, |attribute, body| {
            if attribute == b"Deprecated" {
                is_deprecated = true;
                return body.is_empty().then_some(());
            }
            Some(())
        })?;
        fields.push(FieldSymbol {
            name: name.to_owned(),
            field_type,
            is_public: access & ACC_PUBLIC != 0,
            is_private: access & ACC_PRIVATE != 0,
            is_protected: access & ACC_PROTECTED != 0,
            is_static: access & ACC_STATIC != 0,
            is_final: access & ACC_FINAL != 0,
            is_deprecated,
        });
    }
    Some(fields)
}

fn read_methods<'a>(
    reader: &mut Reader<'a>,
    pool: &ConstantPool<'a>,
    in_interface: bool,
) -> Option<Vec<MethodSymbol>> {
    let count = reader.u2()?;
    let mut methods = Vec::with_capacity(count.into());
    for _ in 0..count {
        let access = reader.u2()?;
        let name = pool.utf8(reader.u2()?)?;
        let descriptor = pool.utf8(reader.u2()?)?;
        if access & (ACC_BRIDGE | ACC_SYNTHETIC) != 0 {
            reader.skip_attributes()?;
            continue;
        }
        if !is_method_name(name, in_interface) {
            return None;
        }
        let MethodDescriptor {
            parameters,
            return_type,
        } = MethodDescriptor::parse(descriptor).ok()?;
        if name.starts_with('<')
            && (return_type != DescriptorType::Void
                || (name == "<clinit>" && !parameters.is_empty()))
        {
            return None;
        }

        let mut attributes = MethodAttributes::default();
        reader.attributes(pool, |attribute, body| {
            attributes.accept(pool, attribute, body)
        })?;
        let is_static = access & ACC_STATIC != 0;
        let parameter_names = match attributes.code {
            Some(code) if !parameters.is_empty() => {
                let mut slots = Vec::new();
                read_parameter_slots(code, pool, &mut slots)?;
                parameter_names_from_slots(&parameters, is_static, |slot| {
                    // A later entry for the same slot replaces an earlier one.
                    slots
                        .iter()
                        .rev()
                        .find(|(index, _)| *index == slot)
                        .map(|(_, name)| (*name).to_owned())
                })
            }
            _ => vec![None; parameters.len()],
        };
        let signature = attributes.signature.map(SignatureParts::new);
        let (type_parameters, generic_parameter_types) = signature
            .as_ref()
            .map(SignatureParts::method_parameters)
            .unwrap_or_default();
        let mut exceptions = attributes.exceptions;
        if let Some(signature) = &signature {
            signature.name_thrown_type_variables(&mut exceptions);
        }
        methods.push(MethodSymbol {
            name: name.to_owned(),
            parameters,
            parameter_names,
            return_type,
            generic_return_type: signature.as_ref().and_then(SignatureParts::return_type),
            generic_parameter_types,
            type_parameters,
            exceptions,
            is_public: access & ACC_PUBLIC != 0,
            is_private: access & ACC_PRIVATE != 0,
            is_protected: access & ACC_PROTECTED != 0,
            is_static,
            is_final: access & ACC_FINAL != 0,
            is_abstract: access & ACC_ABSTRACT != 0,
            is_native: access & ACC_NATIVE != 0,
            is_bridge: false,
            is_synthetic: false,
            is_varargs: access & ACC_VARARGS != 0,
            is_deprecated: attributes.is_deprecated,
        });
    }
    Some(methods)
}

/// The names of the variables live from the first instruction, with the slot
/// each occupies, from the first `LocalVariableTable` of a `Code` attribute.
fn read_parameter_slots<'a>(
    code: &'a [u8],
    pool: &ConstantPool<'a>,
    slots: &mut Vec<(u16, &'a str)>,
) -> Option<()> {
    let mut reader = Reader { bytes: code, at: 4 };
    let code_length = reader.u4()?;
    reader.skip(usize::try_from(code_length).ok()?)?;
    let handlers = reader.u2()?;
    reader.skip(usize::from(handlers) * 8)?;
    let mut seen = false;
    reader.attributes(pool, |attribute, body| {
        if seen || attribute != b"LocalVariableTable" {
            return Some(());
        }
        seen = true;
        let mut table = Reader { bytes: body, at: 0 };
        for _ in 0..table.u2()? {
            let start = table.u2()?;
            table.skip(2)?;
            let name = table.u2()?;
            table.skip(2)?;
            let slot = table.u2()?;
            if start == 0 {
                let name = pool.utf8(name)?;
                if !is_unqualified_name(name) {
                    return None;
                }
                slots.push((slot, name));
            }
        }
        table.finish()
    })?;
    reader.finish()
}

#[derive(Default)]
struct MethodAttributes<'a> {
    code: Option<&'a [u8]>,
    signature: Option<&'a str>,
    exceptions: Vec<String>,
    has_exceptions: bool,
    is_deprecated: bool,
}

impl<'a> MethodAttributes<'a> {
    fn accept(&mut self, pool: &ConstantPool<'a>, attribute: &[u8], body: &'a [u8]) -> Option<()> {
        match attribute {
            b"Code" if self.code.is_none() => self.code = Some(body),
            b"Signature" if self.signature.is_none() => {
                self.signature = Some(pool.signature(body)?);
            }
            b"Exceptions" if !self.has_exceptions => {
                self.has_exceptions = true;
                let mut names = Reader { bytes: body, at: 0 };
                for _ in 0..names.u2()? {
                    self.exceptions
                        .push(internal_name_to_binary_name(pool.class_name(names.u2()?)?));
                }
                names.finish()?;
            }
            b"Deprecated" => {
                self.is_deprecated = true;
                return body.is_empty().then_some(());
            }
            _ => {}
        }
        Some(())
    }
}

struct InnerClass<'a> {
    inner: &'a str,
    outer: Option<&'a str>,
    name: Option<&'a str>,
    access: u16,
}

#[derive(Default)]
struct ClassAttributes<'a> {
    inner_classes: Vec<InnerClass<'a>>,
    signature: Option<&'a str>,
    is_local: bool,
    is_deprecated: bool,
}

impl<'a> ClassAttributes<'a> {
    fn read(reader: &mut Reader<'a>, pool: &ConstantPool<'a>) -> Option<Self> {
        let mut found = Self::default();
        let mut has_inner_classes = false;
        reader.attributes(pool, |attribute, body| {
            match attribute {
                b"Signature" if found.signature.is_none() => {
                    found.signature = Some(pool.signature(body)?);
                }
                b"EnclosingMethod" => {
                    found.is_local = true;
                    return (body.len() == 4).then_some(());
                }
                b"Deprecated" => {
                    found.is_deprecated = true;
                    return body.is_empty().then_some(());
                }
                b"InnerClasses" => {
                    // The format allows one table; leave a second to the parser.
                    if std::mem::replace(&mut has_inner_classes, true) {
                        return None;
                    }
                    let mut table = Reader { bytes: body, at: 0 };
                    for _ in 0..table.u2()? {
                        let inner = pool.class_name(table.u2()?)?;
                        let outer = match table.u2()? {
                            0 => None,
                            index => Some(pool.class_name(index)?),
                        };
                        let name = match table.u2()? {
                            0 => None,
                            index => Some(pool.utf8(index)?),
                        };
                        found.inner_classes.push(InnerClass {
                            inner,
                            outer,
                            name,
                            access: table.u2()?,
                        });
                    }
                    table.finish()?;
                }
                _ => {}
            }
            Some(())
        })?;
        Some(found)
    }
}

/// Where each constant starts. Only text and class references can be read back.
struct ConstantPool<'a> {
    bytes: &'a [u8],
    /// Offset of each entry's tag; 0 for the unusable indices.
    offsets: Vec<u32>,
}

impl<'a> ConstantPool<'a> {
    fn read(reader: &mut Reader<'a>, major_version: u16) -> Option<Self> {
        let count = usize::from(reader.u2()?);
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0);
        while offsets.len() < count {
            let start = reader.at;
            offsets.push(u32::try_from(start).ok()?);
            let size = match reader.u1()? {
                1 => {
                    let length = usize::from(reader.u2()?);
                    let text = reader.take(length)?;
                    if text == KOTLIN_METADATA {
                        return None;
                    }
                    continue;
                }
                3 | 4 | 9 | 10 | 11 | 12 => 4,
                5 | 6 => {
                    offsets.push(0);
                    8
                }
                7 | 8 => 2,
                15 if major_version >= 51 => 3,
                16 if major_version >= 51 => 2,
                17 if major_version >= 55 => 4,
                18 if major_version >= 51 => 4,
                19 | 20 if major_version >= 53 => 2,
                _ => return None,
            };
            reader.skip(size)?;
        }
        Some(Self {
            bytes: reader.bytes,
            offsets,
        })
    }

    /// Reader placed after the tag of entry `index`, which must be `tag`.
    fn entry(&self, index: u16, tag: u8) -> Option<Reader<'a>> {
        let at = *self.offsets.get(usize::from(index))?;
        let mut reader = Reader {
            bytes: self.bytes,
            at: usize::try_from(at).ok()?,
        };
        (at != 0 && reader.u1()? == tag).then_some(reader)
    }

    fn utf8_bytes(&self, index: u16) -> Option<&'a [u8]> {
        let mut entry = self.entry(index, 1)?;
        let length = entry.u2()?;
        entry.take(length.into())
    }

    /// The text at `index`. The class-file encoding differs from UTF-8 only for
    /// NUL and supplementary characters, whose encodings are not valid UTF-8.
    fn utf8(&self, index: u16) -> Option<&'a str> {
        std::str::from_utf8(self.utf8_bytes(index)?).ok()
    }

    fn class_name(&self, index: u16) -> Option<&'a str> {
        let name = self.utf8(self.entry(index, 7)?.u2()?)?;
        is_binary_name(name).then_some(name)
    }

    fn signature(&self, body: &[u8]) -> Option<&'a str> {
        let mut reader = Reader { bytes: body, at: 0 };
        let signature = self.utf8(reader.u2()?)?;
        reader.finish()?;
        Some(signature)
    }
}

#[derive(Clone, Copy)]
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(length)?;
        let taken = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }

    fn skip(&mut self, length: usize) -> Option<()> {
        self.take(length).map(|_| ())
    }

    fn finish(&self) -> Option<()> {
        (self.at == self.bytes.len()).then_some(())
    }

    fn u1(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn u2(&mut self) -> Option<u16> {
        self.take(2)
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u4(&mut self) -> Option<u32> {
        self.take(4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn skip_attributes(&mut self) -> Option<()> {
        for _ in 0..self.u2()? {
            self.skip(2)?;
            let length = self.u4()?;
            self.skip(usize::try_from(length).ok()?)?;
        }
        Some(())
    }

    fn skip_members(&mut self) -> Option<()> {
        for _ in 0..self.u2()? {
            self.skip(6)?;
            self.skip_attributes()?;
        }
        Some(())
    }

    /// Pass each attribute's name and body to `accept`, until it returns `None`.
    fn attributes(
        &mut self,
        pool: &ConstantPool<'a>,
        mut accept: impl FnMut(&'a [u8], &'a [u8]) -> Option<()>,
    ) -> Option<()> {
        for _ in 0..self.u2()? {
            let name = pool.utf8_bytes(self.u2()?)?;
            let length = self.u4()?;
            let body = self.take(usize::try_from(length).ok()?)?;
            accept(name, body)?;
        }
        Some(())
    }
}

fn is_binary_name(name: &str) -> bool {
    let mut previous = b'/';
    for byte in name.bytes() {
        if matches!(byte, b'.' | b';' | b'[') || (byte == b'/' && previous == b'/') {
            return false;
        }
        previous = byte;
    }
    previous != b'/'
}

fn is_unqualified_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .bytes()
            .any(|byte| matches!(byte, b'.' | b';' | b'[' | b'/'))
}

fn is_method_name(name: &str, in_interface: bool) -> bool {
    match name {
        "<init>" => !in_interface,
        "<clinit>" => true,
        _ => is_unqualified_name(name) && !name.bytes().any(|byte| matches!(byte, b'<' | b'>')),
    }
}
