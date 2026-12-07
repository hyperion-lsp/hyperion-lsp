// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Readable Java stubs rendered from class files.
//!
//! Go-to-definition into a library without a `-sources` archive (and into a JDK
//! without `src.zip`) needs *something* to open. A stub lists a type's
//! declaration, fields (with constant values) and method signatures with the
//! generic information the class file keeps, and no bodies or documentation.
//! Nested member types are rendered inside their outer type, so one stub covers
//! everything that lives in the top-level class file's family.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use cafebabe::attributes::{AttributeData, InnerClassAccessFlags};
use cafebabe::constant_pool::LiteralConstant;
use cafebabe::{ClassAccessFlags, ClassFile, FieldAccessFlags};

use crate::extractor::{
    extract_generic_supertypes, extract_symbols, parse_jvm_type_to_string, MethodSymbol,
};

/// One class file of a top-level type's family (the type itself or one of its
/// nested member types).
struct Member<'a> {
    class: ClassFile<'a>,
    /// Simple name and enclosing binary name for member types.
    inner: Option<(String, String, InnerClassAccessFlags)>,
}

/// Render `top_level` and the member types found in `nested` (the class files
/// named `Outer$Member...`) as a Java source stub. `None` when the top-level
/// class file cannot be parsed.
#[must_use]
pub fn render_class_stub(top_level: &[u8], nested: &[Vec<u8>]) -> Option<String> {
    let top = crate::parser::parse_class_file(top_level).ok()?;
    let top_name = top.this_class.to_string();
    let mut members: BTreeMap<String, Member<'_>> = BTreeMap::new();
    members.insert(
        top_name.clone(),
        Member {
            class: top,
            inner: None,
        },
    );
    for bytes in nested {
        let Ok(class) = crate::parser::parse_class_file(bytes) else {
            continue;
        };
        let name = class.this_class.to_string();
        if name == top_name {
            continue;
        }
        let Some(inner) = inner_class_entry(&class, &name) else {
            // Anonymous and local classes have no member entry.
            continue;
        };
        members.insert(
            name,
            Member {
                class,
                inner: Some(inner),
            },
        );
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated from the compiled class {top_name}.class: signatures only.\n// No source is available for this type; bodies are placeholders and documentation is omitted."
    );
    let package = top_name.rsplit_once('/').map(|(package, _)| package);
    if let Some(package) = package {
        let _ = writeln!(out, "package {};\n", package.replace('/', "."));
    }
    let mut visited = std::collections::HashSet::new();
    render_type(&mut out, &members, &top_name, 0, &mut visited);
    Some(out)
}

fn inner_class_entry(
    class: &ClassFile<'_>,
    name: &str,
) -> Option<(String, String, InnerClassAccessFlags)> {
    class.attributes.iter().find_map(|attribute| {
        let AttributeData::InnerClasses(entries) = &attribute.data else {
            return None;
        };
        entries.iter().find_map(|entry| {
            if entry.inner_class_info.as_ref() != name {
                return None;
            }
            let simple = entry.inner_name.as_ref()?.to_string();
            let outer = entry.outer_class_info.as_ref()?.to_string();
            Some((simple, outer, entry.access_flags))
        })
    })
}

const MAX_STUB_NESTING_DEPTH: usize = 64;

fn render_type(
    out: &mut String,
    members: &BTreeMap<String, Member<'_>>,
    name: &str,
    depth: usize,
    visited: &mut std::collections::HashSet<String>,
) {
    if depth >= MAX_STUB_NESTING_DEPTH || !visited.insert(name.to_owned()) {
        return;
    }
    let Some(member) = members.get(name) else {
        return;
    };
    let class = &member.class;
    let Ok(symbols) = extract_symbols(class) else {
        return;
    };
    let indent = "    ".repeat(depth);
    let simple = member.inner.as_ref().map_or_else(
        || name.rsplit('/').next().unwrap_or(name).to_owned(),
        |(simple, _, _)| simple.clone(),
    );
    let flags = member.inner.as_ref().map(|(_, _, flags)| *flags);
    let is_interface = class.access_flags.contains(ClassAccessFlags::INTERFACE);
    let is_annotation = class.access_flags.contains(ClassAccessFlags::ANNOTATION);
    let is_enum = class.access_flags.contains(ClassAccessFlags::ENUM);

    let mut header = String::new();
    let public = flags.map_or_else(
        || class.access_flags.contains(ClassAccessFlags::PUBLIC),
        |flags| flags.contains(InnerClassAccessFlags::PUBLIC),
    );
    let protected = flags.is_some_and(|flags| flags.contains(InnerClassAccessFlags::PROTECTED));
    let private = flags.is_some_and(|flags| flags.contains(InnerClassAccessFlags::PRIVATE));
    if public {
        header.push_str("public ");
    } else if protected {
        header.push_str("protected ");
    } else if private {
        header.push_str("private ");
    }
    if flags.is_some_and(|flags| flags.contains(InnerClassAccessFlags::STATIC))
        && !is_interface
        && !is_enum
    {
        header.push_str("static ");
    }
    if class.access_flags.contains(ClassAccessFlags::ABSTRACT) && !is_interface {
        header.push_str("abstract ");
    }
    if class.access_flags.contains(ClassAccessFlags::FINAL) && !is_enum {
        header.push_str("final ");
    }
    let kind = if is_annotation {
        "@interface"
    } else if is_interface {
        "interface"
    } else if is_enum {
        "enum"
    } else {
        "class"
    };
    let _ = write!(header, "{kind} {simple}");
    if !symbols.type_parameters.is_empty() {
        let _ = write!(header, "<{}>", symbols.type_parameters.join(", "));
    }
    // The erased supertype table loses type arguments; the Signature
    // attribute keeps them.
    let generic_supertypes = extract_generic_supertypes(class);
    let with_arguments = |name: &str| -> String {
        generic_supertypes
            .iter()
            .find(|supertype| supertype.target == name)
            .map_or_else(
                || source_name(name),
                |supertype| {
                    format!(
                        "{}<{}>",
                        source_name(name),
                        supertype
                            .arguments
                            .iter()
                            .map(|argument| source_name(argument))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
            )
    };
    if let Some(super_class) = &symbols.super_class {
        let skip =
            matches!(super_class.as_str(), "java.lang.Object" | "java.lang.Enum") || is_interface;
        if !skip {
            let _ = write!(header, " extends {}", with_arguments(super_class));
        }
    }
    let interfaces: Vec<String> = symbols
        .interfaces
        .iter()
        .filter(|interface| {
            !(is_annotation && interface.as_str() == "java.lang.annotation.Annotation")
        })
        .map(|interface| with_arguments(interface))
        .collect();
    if !interfaces.is_empty() {
        let keyword = if is_interface {
            "extends"
        } else {
            "implements"
        };
        let _ = write!(header, " {keyword} {}", interfaces.join(", "));
    }
    let _ = writeln!(out, "{indent}{header} {{");

    let body = "    ".repeat(depth + 1);
    // Enum constants first, as the language requires.
    let constants: Vec<&str> = class
        .fields
        .iter()
        .filter(|field| field.access_flags.contains(FieldAccessFlags::ENUM))
        .map(|field| field.name.as_ref())
        .collect();
    if is_enum {
        let _ = writeln!(out, "{body}{};", constants.join(", "));
    }

    for (field, symbol) in class.fields.iter().zip(&symbols.fields) {
        if field.access_flags.contains(FieldAccessFlags::SYNTHETIC)
            || field.access_flags.contains(FieldAccessFlags::ENUM)
            || symbol.is_private
        {
            continue;
        }
        let mut line = String::new();
        push_modifiers(
            &mut line,
            symbol.is_public,
            symbol.is_protected,
            symbol.is_static,
            symbol.is_final,
            is_interface,
        );
        let ty = field_type_text(field, &symbol.field_type.to_string());
        let _ = write!(line, "{ty} {}", field.name);
        if symbol.is_final && symbol.is_static {
            if let Some(value) = constant_value_text(field) {
                let _ = write!(line, " = {value}");
            }
        }
        let _ = writeln!(out, "{body}{line};");
    }

    for (method, symbol) in class.methods.iter().zip(&symbols.methods) {
        if symbol.is_synthetic
            || symbol.is_bridge
            || symbol.is_private
            || method.name.starts_with('<') && method.name.as_ref() != "<init>"
            || (is_enum && is_implicit_enum_method(symbol))
        {
            continue;
        }
        let _ = writeln!(out, "{body}{}", method_text(symbol, &simple, is_interface));
    }

    // Member types, in a stable order.
    for (child_name, child) in members {
        if child
            .inner
            .as_ref()
            .is_some_and(|(_, outer, _)| outer == name)
        {
            render_type(out, members, child_name, depth + 1, visited);
        }
    }
    let _ = writeln!(out, "{indent}}}");
}

fn is_implicit_enum_method(method: &MethodSymbol) -> bool {
    (method.name == "values" && method.parameters.is_empty())
        || (method.name == "valueOf" && method.parameters.len() == 1 && method.is_static)
}

fn push_modifiers(
    line: &mut String,
    public: bool,
    protected: bool,
    is_static: bool,
    is_final: bool,
    in_interface: bool,
) {
    if public && !in_interface {
        line.push_str("public ");
    } else if protected {
        line.push_str("protected ");
    }
    if is_static && !in_interface {
        line.push_str("static ");
    }
    if is_final && !in_interface {
        line.push_str("final ");
    }
}

fn method_text(method: &MethodSymbol, class_simple_name: &str, in_interface: bool) -> String {
    let mut line = String::new();
    push_modifiers(
        &mut line,
        method.is_public,
        method.is_protected,
        method.is_static,
        false,
        in_interface,
    );
    if method.is_final && !in_interface {
        line.push_str("final ");
    }
    if method.is_abstract && !in_interface {
        line.push_str("abstract ");
    }
    if method.is_native {
        line.push_str("native ");
    }
    if in_interface && !method.is_abstract && !method.is_static {
        line.push_str("default ");
    } else if in_interface && method.is_static {
        line.push_str("static ");
    }
    if !method.type_parameters.is_empty() {
        let _ = write!(line, "<{}> ", method.type_parameters.join(", "));
    }
    let constructor = method.name == "<init>";
    if constructor {
        line.push_str(class_simple_name);
    } else {
        let return_type = method
            .generic_return_type
            .clone()
            .unwrap_or_else(|| method.return_type.to_string());
        let _ = write!(line, "{} {}", source_name(&return_type), method.name);
    }
    line.push('(');
    let parameter_count = method.parameters.len();
    // Constructors of inner classes and enums carry synthetic leading
    // parameters in the descriptor that the generic signature does not.
    let use_generic = method.generic_parameter_types.len() == parameter_count;
    for (index, parameter) in method.parameters.iter().enumerate() {
        if index > 0 {
            line.push_str(", ");
        }
        let mut ty = if use_generic {
            method.generic_parameter_types[index].clone()
        } else {
            parameter.to_string()
        };
        if method.is_varargs && index + 1 == parameter_count {
            if let Some(element) = ty.strip_suffix("[]") {
                ty = format!("{element}...");
            }
        }
        let name = method
            .parameter_names
            .get(index)
            .and_then(Clone::clone)
            .filter(|name| !name.is_empty() && !name.starts_with('<'))
            .unwrap_or_else(|| format!("arg{index}"));
        let _ = write!(line, "{} {name}", source_name(&ty));
    }
    line.push(')');
    if !method.exceptions.is_empty() {
        let thrown: Vec<String> = method.exceptions.iter().map(|ty| source_name(ty)).collect();
        let _ = write!(line, " throws {}", thrown.join(", "));
    }
    if method.is_abstract || method.is_native {
        line.push(';');
    } else if constructor || matches!(method.return_type, crate::descriptor::DescriptorType::Void) {
        line.push_str(" { }");
    } else {
        // A valid body for any return type: the stub must not show a
        // `missing return statement` on every method.
        line.push_str(" { throw null; }");
    }
    line
}

/// Binary class names use `$` for nesting; source spells that with dots.
fn source_name(name: &str) -> String {
    name.replace('$', ".")
}

fn field_type_text(field: &cafebabe::FieldInfo<'_>, erased: &str) -> String {
    field
        .attributes
        .iter()
        .find_map(|attribute| {
            if let AttributeData::Signature(signature) = &attribute.data {
                parse_jvm_type_to_string(signature)
            } else {
                None
            }
        })
        .map_or_else(|| source_name(erased), |generic| source_name(&generic))
}

fn constant_value_text(field: &cafebabe::FieldInfo<'_>) -> Option<String> {
    field.attributes.iter().find_map(|attribute| {
        let AttributeData::ConstantValue(value) = &attribute.data else {
            return None;
        };
        Some(match value {
            LiteralConstant::Integer(value) => {
                use cafebabe::descriptors::FieldType;
                match &field.descriptor.field_type {
                    FieldType::Boolean => (*value != 0).to_string(),
                    FieldType::Char => char::from_u32(*value as u32)
                        .map_or_else(|| value.to_string(), |c| format!("{c:?}")),
                    _ => value.to_string(),
                }
            }
            LiteralConstant::Long(value) => format!("{value}L"),
            LiteralConstant::Float(value) => format!("{value:?}f"),
            LiteralConstant::Double(value) => format!("{value:?}"),
            LiteralConstant::String(value) => format!("{:?}", value.as_ref()),
            _ => return None,
        })
    })
}

/// Pure-Rust structured bytecode decompiler for debugging classes without
/// `-sources.jar` or JDK `src.zip`.
///
/// Renders clean Java class/field/method declarations (including private
/// members) with `LineNumberTable` source-line markers, `LocalVariableTable`
/// variable names, and readable decoded instructions.
#[must_use]
pub fn decompile_class_for_debug(bytes: &[u8]) -> Option<String> {
    let class = crate::parser::parse_class_file(bytes).ok()?;
    let symbols = extract_symbols(&class).ok()?;
    let internal_name: &str = class.this_class.as_ref();
    let simple = internal_name.rsplit('/').next().unwrap_or(internal_name);
    let source_file = class.attributes.iter().find_map(|attr| {
        if let AttributeData::SourceFile(name) = &attr.data {
            Some(name.as_ref().to_owned())
        } else {
            None
        }
    });

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Decompiled by Hyperion from {internal_name}.class{}",
        source_file
            .as_deref()
            .map_or_else(String::new, |sf| format!(" (SourceFile: {sf})"))
    );
    if let Some((pkg, _)) = internal_name.rsplit_once('/') {
        let _ = writeln!(out, "package {};\n", pkg.replace('/', "."));
    }

    let is_interface = class.access_flags.contains(ClassAccessFlags::INTERFACE);
    let is_enum = class.access_flags.contains(ClassAccessFlags::ENUM);
    let is_annotation = class.access_flags.contains(ClassAccessFlags::ANNOTATION);

    let mut header = String::new();
    if class.access_flags.contains(ClassAccessFlags::PUBLIC) {
        header.push_str("public ");
    }
    if class.access_flags.contains(ClassAccessFlags::ABSTRACT) && !is_interface {
        header.push_str("abstract ");
    }
    if class.access_flags.contains(ClassAccessFlags::FINAL) && !is_enum {
        header.push_str("final ");
    }
    header.push_str(if is_annotation {
        "@interface "
    } else if is_interface {
        "interface "
    } else if is_enum {
        "enum "
    } else {
        "class "
    });
    header.push_str(simple);
    if !symbols.type_parameters.is_empty() {
        let _ = write!(header, "<{}>", symbols.type_parameters.join(", "));
    }
    if let Some(super_cls) = &symbols.super_class {
        if super_cls != "java.lang.Object" && !is_interface && !is_enum {
            let _ = write!(header, " extends {}", source_name(super_cls));
        }
    }
    if !symbols.interfaces.is_empty() {
        let kw = if is_interface {
            "extends"
        } else {
            "implements"
        };
        let ifaces: Vec<String> = symbols.interfaces.iter().map(|i| source_name(i)).collect();
        let _ = write!(header, " {kw} {}", ifaces.join(", "));
    }
    let _ = writeln!(out, "{header} {{");

    // Fields (including private fields for debugging)
    for (field, symbol) in class.fields.iter().zip(&symbols.fields) {
        if field.access_flags.contains(FieldAccessFlags::SYNTHETIC) {
            continue;
        }
        let mut line = String::new();
        if symbol.is_public {
            line.push_str("public ");
        } else if symbol.is_protected {
            line.push_str("protected ");
        } else if symbol.is_private {
            line.push_str("private ");
        }
        if symbol.is_static {
            line.push_str("static ");
        }
        if symbol.is_final {
            line.push_str("final ");
        }
        let ty = field_type_text(field, &symbol.field_type.to_string());
        let _ = write!(line, "{ty} {}", field.name);
        if let Some(val) = constant_value_text(field) {
            let _ = write!(line, " = {val}");
        }
        let _ = writeln!(out, "    {line};");
    }

    if !class.fields.is_empty() {
        out.push('\n');
    }

    // Methods with structured line-annotated bytecode bodies
    for (method, symbol) in class.methods.iter().zip(&symbols.methods) {
        if symbol.is_synthetic || symbol.is_bridge {
            continue;
        }
        let sig = debug_method_header(symbol, simple, is_interface);
        let code_attr = method.attributes.iter().find_map(|attr| {
            if let AttributeData::Code(code) = &attr.data {
                Some(code)
            } else {
                None
            }
        });

        let Some(code) = code_attr else {
            let _ = writeln!(out, "    {sig};\n");
            continue;
        };

        let _ = writeln!(out, "    {sig} {{");

        // Build pc -> line number and slot -> local name lookup tables
        let mut line_by_pc: BTreeMap<usize, u16> = BTreeMap::new();
        let mut local_by_slot: BTreeMap<u16, String> = BTreeMap::new();
        for attr in &code.attributes {
            match &attr.data {
                AttributeData::LineNumberTable(entries) => {
                    for entry in entries {
                        line_by_pc.insert(usize::from(entry.start_pc), entry.line_number);
                    }
                }
                AttributeData::LocalVariableTable(entries) => {
                    for entry in entries {
                        local_by_slot
                            .entry(entry.index)
                            .or_insert_with(|| entry.name.as_ref().to_owned());
                    }
                }
                _ => {}
            }
        }

        if let Some(bytecode) = &code.bytecode {
            let mut last_line: Option<u16> = None;
            for (pc, opcode) in &bytecode.opcodes {
                if let Some(&src_line) = line_by_pc.get(pc) {
                    if last_line != Some(src_line) {
                        let _ = writeln!(out, "        // line {src_line}");
                        last_line = Some(src_line);
                    }
                }
                let formatted = format_debug_opcode(opcode, &local_by_slot);
                let _ = writeln!(out, "        /* {pc:4} */ {formatted}");
            }
        } else {
            let _ = writeln!(out, "        // <bytecode unavailable>");
        }

        let _ = writeln!(out, "    }}\n");
    }

    let _ = writeln!(out, "}}");
    Some(out)
}

fn debug_method_header(
    method: &MethodSymbol,
    class_simple_name: &str,
    in_interface: bool,
) -> String {
    let mut line = String::new();
    if method.name == "<clinit>" {
        return "static".to_owned();
    }
    if method.is_public && !in_interface {
        line.push_str("public ");
    } else if method.is_protected {
        line.push_str("protected ");
    } else if method.is_private {
        line.push_str("private ");
    }
    if method.is_static {
        line.push_str("static ");
    }
    if method.is_final && !in_interface {
        line.push_str("final ");
    }
    if method.is_abstract && !in_interface {
        line.push_str("abstract ");
    }
    if method.is_native {
        line.push_str("native ");
    }
    if !method.type_parameters.is_empty() {
        let _ = write!(line, "<{}> ", method.type_parameters.join(", "));
    }
    if method.name == "<init>" {
        line.push_str(class_simple_name);
    } else {
        let ret = method
            .generic_return_type
            .clone()
            .unwrap_or_else(|| method.return_type.to_string());
        let _ = write!(line, "{} {}", source_name(&ret), method.name);
    }
    line.push('(');
    let use_generic = method.generic_parameter_types.len() == method.parameters.len();
    for (idx, param) in method.parameters.iter().enumerate() {
        if idx > 0 {
            line.push_str(", ");
        }
        let ty = if use_generic {
            method.generic_parameter_types[idx].clone()
        } else {
            param.to_string()
        };
        let name = method
            .parameter_names
            .get(idx)
            .and_then(Clone::clone)
            .filter(|n| !n.is_empty() && !n.starts_with('<'))
            .unwrap_or_else(|| format!("arg{idx}"));
        let _ = write!(line, "{} {name}", source_name(&ty));
    }
    line.push(')');
    if !method.exceptions.is_empty() {
        let thrown: Vec<String> = method.exceptions.iter().map(|e| source_name(e)).collect();
        let _ = write!(line, " throws {}", thrown.join(", "));
    }
    line
}

fn format_debug_opcode(
    opcode: &cafebabe::bytecode::Opcode<'_>,
    locals: &BTreeMap<u16, String>,
) -> String {
    use cafebabe::bytecode::Opcode;

    let slot_label = |slot: u16| -> String {
        locals.get(&slot).map_or_else(
            || format!("local#{slot}"),
            |name| format!("{name} (#{slot})"),
        )
    };

    match opcode {
        Opcode::Aload(s) => format!("load {}", slot_label(*s)),
        Opcode::Iload(s) => format!("iload {}", slot_label(*s)),
        Opcode::Lload(s) => format!("lload {}", slot_label(*s)),
        Opcode::Fload(s) => format!("fload {}", slot_label(*s)),
        Opcode::Dload(s) => format!("dload {}", slot_label(*s)),
        Opcode::Astore(s) => format!("store {}", slot_label(*s)),
        Opcode::Istore(s) => format!("istore {}", slot_label(*s)),
        Opcode::Lstore(s) => format!("lstore {}", slot_label(*s)),
        Opcode::Fstore(s) => format!("fstore {}", slot_label(*s)),
        Opcode::Dstore(s) => format!("dstore {}", slot_label(*s)),
        Opcode::Invokevirtual(m) => format!(
            "call {}.{}{}",
            m.class_name.replace('/', "."),
            m.name_and_type.name,
            m.name_and_type.descriptor
        ),
        Opcode::Invokestatic(m) => format!(
            "staticCall {}.{}{}",
            m.class_name.replace('/', "."),
            m.name_and_type.name,
            m.name_and_type.descriptor
        ),
        Opcode::Invokespecial(m) => format!(
            "specialCall {}.{}{}",
            m.class_name.replace('/', "."),
            m.name_and_type.name,
            m.name_and_type.descriptor
        ),
        Opcode::Invokeinterface(m, _) => format!(
            "interfaceCall {}.{}{}",
            m.class_name.replace('/', "."),
            m.name_and_type.name,
            m.name_and_type.descriptor
        ),
        Opcode::Getfield(f) => format!(
            "getField {}.{}",
            f.class_name.replace('/', "."),
            f.name_and_type.name
        ),
        Opcode::Putfield(f) => format!(
            "putField {}.{}",
            f.class_name.replace('/', "."),
            f.name_and_type.name
        ),
        Opcode::Getstatic(f) => format!(
            "getStatic {}.{}",
            f.class_name.replace('/', "."),
            f.name_and_type.name
        ),
        Opcode::Putstatic(f) => format!(
            "putStatic {}.{}",
            f.class_name.replace('/', "."),
            f.name_and_type.name
        ),
        Opcode::New(c) => format!("new {}", c.replace('/', ".")),
        Opcode::Return => "return;".to_owned(),
        Opcode::Ireturn | Opcode::Lreturn | Opcode::Freturn | Opcode::Dreturn | Opcode::Areturn => {
            "return <top>;".to_owned()
        }
        Opcode::Athrow => "throw <top>;".to_owned(),
        other => format!("{other:?}"),
    }
}
