// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! DAP `setVariable` request handling.
//!
//! Supports mutating local variables (`StackFrame.SetValues`), instance and
//! static fields (`ObjectReference.SetValues` / `ClassType.SetValues`), and
//! array elements (`ArrayReference.SetValues`) using the same expression
//! evaluator as `evaluate`.

use hyperion_jdwp::commands::Command;
use hyperion_jdwp::replies::{self, JdwpValue, VariableInfo};

use super::evaluate::EvalValue;
use super::expr::{self, Expr};
use super::presentation::jni_sig_to_display;
use super::state::{ObjectKind, ObjectRefInfo, ScopeInfo};
use super::DebugSession;
use crate::types::{SetVariableArguments, SetVariableResponseBody};

const ACC_STATIC: i32 = 0x0008;

impl DebugSession {
    /// Handle a DAP `setVariable` request.
    pub async fn handle_set_variable(
        &mut self,
        args: SetVariableArguments,
    ) -> Result<SetVariableResponseBody, String> {
        let expression = expr::parse(&args.value)?;
        self.allow_invoke = true;
        self.suspend_stopping_events().await;
        let outcome = self.set_variable_inner(&args, &expression).await;
        self.resume_stopping_events().await;
        let body = outcome?;
        // Invalidate cached variable expansions so subsequent `variables` calls
        // reflect the updated value everywhere.
        self.variables.cached.clear();
        Ok(body)
    }

    async fn set_variable_inner(
        &mut self,
        args: &SetVariableArguments,
        expression: &Expr,
    ) -> Result<SetVariableResponseBody, String> {
        if self
            .variables
            .scopes
            .contains_key(&args.variables_reference)
        {
            return self
                .set_local_variable(args.variables_reference, &args.name, expression)
                .await;
        }
        if let Some(obj_ref) = self
            .variables
            .objects
            .get(&args.variables_reference)
            .cloned()
        {
            return match obj_ref.kind {
                ObjectKind::Plain => {
                    self.set_object_field(&obj_ref, &args.name, expression)
                        .await
                }
                ObjectKind::Array => {
                    self.set_array_element(&obj_ref, &args.name, expression)
                        .await
                }
                ObjectKind::Collection | ObjectKind::Map => Err(
                    "cannot modify collection or map entries directly; use the debug console"
                        .to_owned(),
                ),
            };
        }
        Err("unknown variables reference".to_owned())
    }

    async fn set_local_variable(
        &mut self,
        scope_key: u64,
        name: &str,
        expression: &Expr,
    ) -> Result<SetVariableResponseBody, String> {
        if name == "this" {
            return Err("cannot reassign 'this'".to_owned());
        }
        let scope = self.scope(scope_key)?;
        let id_sizes = *self.id_sizes()?;

        let reply = self
            .conn()?
            .send_command(Command::method_variable_table_with_generic(
                scope.class_id,
                scope.method_id,
                id_sizes.reference_type_id_size,
                id_sizes.method_id_size,
            ))
            .await
            .map_err(|e| format!("variable table unavailable: {e}"))?;
        let mut data = reply.data;
        let (_arg_count, var_infos) =
            replies::parse_variable_table_with_generic(&mut data).map_err(|e| e.to_string())?;

        let target: VariableInfo = var_infos
            .into_iter()
            .find(|v| {
                v.name == name
                    && scope.code_index >= v.code_index
                    && scope.code_index < v.code_index + u64::from(v.length)
            })
            .ok_or_else(|| format!("local variable '{name}' is not in scope"))?;

        let evaluated = self.eval(expression, scope_key).await?;
        let jdwp_value = self
            .coerce_for_assignment(evaluated, &target.signature, scope.thread_id)
            .await?;

        // Re-fetch the scope after evaluation/coercion because any debuggee
        // method invocation refreshes the thread's frame IDs.
        let scope = self.scope(scope_key)?;
        self.conn()?
            .send_command(Command::stack_frame_set_values(
                scope.thread_id,
                scope.frame_id,
                &[(target.slot, jdwp_value.clone())],
                &id_sizes,
            ))
            .await
            .map_err(|e| format!("failed to set local variable '{name}': {e}"))?;

        let presented = self.present(&jdwp_value, scope.thread_id).await;
        Ok(SetVariableResponseBody {
            value: presented.text,
            type_: presented
                .type_name
                .or_else(|| Some(jni_sig_to_display(&target.signature))),
            variables_reference: presented.variables_reference,
        })
    }

    async fn set_object_field(
        &mut self,
        obj_ref: &ObjectRefInfo,
        name: &str,
        expression: &Expr,
    ) -> Result<SetVariableResponseBody, String> {
        let type_id = self
            .runtime_type(obj_ref.object_id)
            .await
            .ok_or("failed to get the object's type")?;
        let (declaring_class, field) = self
            .lookup_field(type_id, name)
            .await
            .ok_or_else(|| format!("field '{name}' not found"))?;

        let evaluated = self.eval_for_thread(obj_ref.thread_id, expression).await?;
        let jdwp_value = self
            .coerce_for_assignment(evaluated, &field.signature, obj_ref.thread_id)
            .await?;

        let id_sizes = *self.id_sizes()?;
        let cmd = if field.mod_bits & ACC_STATIC != 0 {
            Command::class_type_set_values(
                declaring_class,
                &[(field.field_id, jdwp_value.clone())],
                &id_sizes,
            )
        } else {
            Command::object_set_values(
                obj_ref.object_id,
                &[(field.field_id, jdwp_value.clone())],
                &id_sizes,
            )
        };
        self.conn()?
            .send_command(cmd)
            .await
            .map_err(|e| format!("failed to set field '{name}': {e}"))?;

        let presented = self.present(&jdwp_value, obj_ref.thread_id).await;
        Ok(SetVariableResponseBody {
            value: presented.text,
            type_: presented
                .type_name
                .or_else(|| Some(jni_sig_to_display(&field.signature))),
            variables_reference: presented.variables_reference,
        })
    }

    async fn set_array_element(
        &mut self,
        obj_ref: &ObjectRefInfo,
        name: &str,
        expression: &Expr,
    ) -> Result<SetVariableResponseBody, String> {
        if name == "length" {
            return Err("cannot modify array length".to_owned());
        }
        let index = parse_array_index(name)
            .ok_or_else(|| format!("expected an array element like '[0]', got '{name}'"))?;
        let length = self.array_length(obj_ref.object_id).await?;
        if index < 0 || index >= length {
            return Err(format!("index {index} out of bounds for length {length}"));
        }

        let type_id = self
            .runtime_type(obj_ref.object_id)
            .await
            .ok_or("failed to get the array's type")?;
        let signature = self
            .get_class_signature(type_id)
            .await
            .ok_or("failed to read the array's signature")?;
        let elem_sig = signature
            .strip_prefix('[')
            .ok_or("object is not an array")?;

        let evaluated = self.eval_for_thread(obj_ref.thread_id, expression).await?;
        let jdwp_value = self
            .coerce_for_assignment(evaluated, elem_sig, obj_ref.thread_id)
            .await?;

        let id_sizes = *self.id_sizes()?;
        self.conn()?
            .send_command(Command::array_set_values(
                obj_ref.object_id,
                index,
                std::slice::from_ref(&jdwp_value),
                &id_sizes,
            ))
            .await
            .map_err(|e| format!("failed to set array element {name}: {e}"))?;

        let presented = self.present(&jdwp_value, obj_ref.thread_id).await;
        Ok(SetVariableResponseBody {
            value: presented.text,
            type_: presented
                .type_name
                .or_else(|| Some(jni_sig_to_display(elem_sig))),
            variables_reference: presented.variables_reference,
        })
    }

    /// Evaluate `expression` in the topmost known scope for `thread_id`,
    /// falling back to fetching the thread's top frame temporarily.
    async fn eval_for_thread(
        &mut self,
        thread_id: u64,
        expression: &Expr,
    ) -> Result<EvalValue, String> {
        if let Some((&scope_key, _)) = self
            .variables
            .scopes
            .iter()
            .filter(|(_, info)| info.thread_id == thread_id)
            .min_by_key(|(_, info)| info.depth)
        {
            return self.eval(expression, scope_key).await;
        }

        let id_sizes = *self.id_sizes()?;
        let reply = self
            .conn()?
            .send_command(Command::thread_frames(
                thread_id,
                0,
                1,
                id_sizes.object_id_size,
            ))
            .await
            .map_err(|e| format!("failed to fetch frame for evaluation: {e}"))?;
        let mut data = reply.data;
        let frame = replies::parse_thread_frames(&mut data, &id_sizes)
            .map_err(|e| e.to_string())?
            .into_iter()
            .next()
            .ok_or("thread has no stack frames")?;

        let temp_key = self.alloc_var_ref();
        self.variables.scopes.insert(
            temp_key,
            ScopeInfo {
                thread_id,
                frame_id: frame.frame_id,
                class_id: frame.location.class_id,
                method_id: frame.location.method_id,
                code_index: frame.location.index,
                depth: 0,
            },
        );
        let result = self.eval(expression, temp_key).await;
        self.variables.scopes.remove(&temp_key);
        result
    }

    /// Coerce `evaluated` to fit a variable/field/element with JNI signature `target_sig`.
    ///
    /// Permits Java's narrowing primitive conversion for `int` values into
    /// `byte`, `short`, and `char` when in range (e.g. `setVariable("b", "42")`),
    /// then falls back to `argument_score` + `coerce`.
    async fn coerce_for_assignment(
        &mut self,
        evaluated: EvalValue,
        target_sig: &str,
        thread_id: u64,
    ) -> Result<JdwpValue, String> {
        if let EvalValue::Jdwp(JdwpValue::Int(i)) = &evaluated {
            match target_sig {
                "B" => {
                    return i8::try_from(*i)
                        .map(JdwpValue::Byte)
                        .map_err(|_| format!("value {i} is out of range for byte (-128..=127)"));
                }
                "S" => {
                    return i16::try_from(*i).map(JdwpValue::Short).map_err(|_| {
                        format!("value {i} is out of range for short (-32768..=32767)")
                    });
                }
                "C" => {
                    return u16::try_from(*i)
                        .map(JdwpValue::Char)
                        .map_err(|_| format!("value {i} is out of range for char (0..=65535)"));
                }
                _ => {}
            }
        }
        if self.argument_score(&evaluated, target_sig).await.is_none() {
            return Err(format!(
                "cannot assign value to {}",
                jni_sig_to_display(target_sig)
            ));
        }
        self.coerce(evaluated, target_sig, thread_id).await
    }
}

fn parse_array_index(name: &str) -> Option<i32> {
    let inner = name.strip_prefix('[')?.strip_suffix(']')?;
    inner.trim().parse::<i32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_index_parser_handles_valid_and_invalid_names() {
        assert_eq!(parse_array_index("[0]"), Some(0));
        assert_eq!(parse_array_index("[42]"), Some(42));
        assert_eq!(parse_array_index("[ 7 ]"), Some(7));
        assert_eq!(parse_array_index("0"), None);
        assert_eq!(parse_array_index("length"), None);
        assert_eq!(parse_array_index("[abc]"), None);
    }
}
