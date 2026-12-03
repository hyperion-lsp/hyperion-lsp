// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Bytecode verification
//!
//! This module implements bytecode verification per JVMS Chapter 4.10.
//! It validates that bytecode is structurally correct before execution.
//!
//! The verifier currently performs structural verification:
//!    - Instruction encodings are valid
//!    - Branch targets are within bounds
//!    - Exception table PC ranges are valid
//!
//! It does not verify stack maps or JVM type safety. Passing this verifier is
//! therefore not equivalent to passing a conforming JVM verifier.

use crate::interpreter::errors::{VMError, VMResult};
use crate::interpreter::executor::Opcode;
use crate::interpreter::frame::ExceptionTableEntry;

/// Bytecode verifier for JVM method code
pub struct BytecodeVerifier<'a> {
    /// The bytecode to verify
    code: &'a [u8],
    /// Exception table entries
    exception_table: &'a [ExceptionTableEntry],
}

/// Result of bytecode verification
#[derive(Debug)]
pub struct VerificationResult {
    /// Whether verification passed
    pub valid: bool,
    /// List of errors found (empty if valid)
    pub errors: Vec<VerificationError>,
}

/// A single verification error
#[derive(Debug, Clone)]
pub struct VerificationError {
    /// Byte offset where the error was detected
    pub offset: usize,
    /// Description of the error
    pub message: String,
}

impl<'a> BytecodeVerifier<'a> {
    /// Create a new verifier for the given bytecode
    pub fn new(code: &'a [u8], exception_table: &'a [ExceptionTableEntry]) -> Self {
        Self {
            code,
            exception_table,
        }
    }

    /// Verify the bytecode and return the result
    pub fn verify(&self) -> VerificationResult {
        let mut errors = Vec::new();

        // Structural verification is the complete contract of this verifier.
        self.verify_instruction_structure(&mut errors);
        self.verify_exception_table(&mut errors);

        VerificationResult {
            valid: errors.is_empty(),
            errors,
        }
    }

    /// Verify that all instructions are structurally valid
    fn verify_instruction_structure(&self, errors: &mut Vec<VerificationError>) {
        let mut pc = 0;

        while pc < self.code.len() {
            let opcode_byte = self.code[pc];

            // Try to decode the opcode
            let opcode = match Opcode::from_u8(opcode_byte) {
                Some(op) => op,
                None => {
                    errors.push(VerificationError {
                        offset: pc,
                        message: format!("Invalid opcode: 0x{:02x}", opcode_byte),
                    });
                    pc += 1;
                    continue;
                }
            };

            // Get instruction size and validate operands
            match self.validate_instruction(pc, opcode) {
                Ok(size) => {
                    pc += size;
                }
                Err(e) => {
                    errors.push(e);
                    // Skip to next byte and continue checking
                    pc += 1;
                }
            }
        }
    }

    /// Validate a single instruction and return its size
    fn validate_instruction(&self, pc: usize, opcode: Opcode) -> Result<usize, VerificationError> {
        // Variable-length instructions determine their own total byte length
        match opcode {
            Opcode::Tableswitch => return self.validate_tableswitch(pc),
            Opcode::Lookupswitch => return self.validate_lookupswitch(pc),
            Opcode::Wide => return self.validate_wide(pc),
            _ => {}
        }

        let size = opcode.size();

        // Check instruction doesn't extend past end of bytecode
        if pc.checked_add(size).is_none_or(|end| end > self.code.len()) {
            return Err(VerificationError {
                offset: pc,
                message: format!(
                    "Truncated instruction {:?}: needs {} bytes but only {} available",
                    opcode,
                    size,
                    self.code.len() - pc
                ),
            });
        }

        // Validate branch targets for control flow instructions
        match opcode {
            // 2-byte branch offset instructions
            Opcode::Ifeq
            | Opcode::Ifne
            | Opcode::Iflt
            | Opcode::Ifge
            | Opcode::Ifgt
            | Opcode::Ifle
            | Opcode::IfIcmpeq
            | Opcode::IfIcmpne
            | Opcode::IfIcmplt
            | Opcode::IfIcmpge
            | Opcode::IfIcmpgt
            | Opcode::IfIcmple
            | Opcode::IfAcmpeq
            | Opcode::IfAcmpne
            | Opcode::Goto
            | Opcode::Ifnull
            | Opcode::Ifnonnull => {
                self.validate_branch_offset(pc, 2)?;
            }

            // 4-byte branch offset instructions (jsr/jsr_w deprecated since JDK 7)
            Opcode::GotoW => {
                self.validate_branch_offset_wide(pc)?;
            }

            _ => {}
        }

        Ok(size)
    }

    /// Compute and bounds-check a branch target without signed integer overflow.
    fn checked_branch_target(&self, pc: usize, offset: i32) -> Result<usize, i64> {
        let pc_i64 = i64::try_from(pc).unwrap_or(i64::MAX);
        let target = pc_i64.saturating_add(i64::from(offset));
        if target < 0 {
            return Err(target);
        }
        match usize::try_from(target) {
            Ok(target_usize) if target_usize < self.code.len() => Ok(target_usize),
            _ => Err(target),
        }
    }

    /// Validate a `wide` prefixed instruction and return its total byte length (4 or 6).
    fn validate_wide(&self, pc: usize) -> Result<usize, VerificationError> {
        if pc + 2 > self.code.len() {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated wide instruction".to_string(),
            });
        }
        let inner = self.code[pc + 1];
        let size = match inner {
            // iinc: wide + opcode + 2-byte index + 2-byte const = 6 bytes
            0x84 => 6,
            // iload/lload/fload/dload/aload, istore/lstore/fstore/dstore/astore, ret = 4 bytes
            0x15..=0x19 | 0x36..=0x3a | 0xa9 => 4,
            _ => {
                return Err(VerificationError {
                    offset: pc,
                    message: format!("Invalid wide target opcode: 0x{:02x}", inner),
                });
            }
        };
        if pc.checked_add(size).is_none_or(|end| end > self.code.len()) {
            return Err(VerificationError {
                offset: pc,
                message: format!(
                    "Truncated wide instruction: needs {} bytes but only {} available",
                    size,
                    self.code.len() - pc
                ),
            });
        }
        Ok(size)
    }

    /// Validate a 2-byte or 4-byte branch offset
    fn validate_branch_offset(
        &self,
        pc: usize,
        offset_size: usize,
    ) -> Result<(), VerificationError> {
        if pc
            .checked_add(1 + offset_size)
            .is_none_or(|end| end > self.code.len())
        {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated branch offset".to_string(),
            });
        }

        let offset = if offset_size == 2 {
            i32::from(i16::from_be_bytes([self.code[pc + 1], self.code[pc + 2]]))
        } else {
            i32::from_be_bytes([
                self.code[pc + 1],
                self.code[pc + 2],
                self.code[pc + 3],
                self.code[pc + 4],
            ])
        };

        if let Err(target) = self.checked_branch_target(pc, offset) {
            return Err(VerificationError {
                offset: pc,
                message: format!(
                    "Branch target {} out of bounds (code length: {})",
                    target,
                    self.code.len()
                ),
            });
        }

        Ok(())
    }

    /// Validate a 4-byte wide branch offset
    fn validate_branch_offset_wide(&self, pc: usize) -> Result<(), VerificationError> {
        self.validate_branch_offset(pc, 4)
    }

    /// Validate tableswitch instruction and return its total byte length
    fn validate_tableswitch(&self, pc: usize) -> Result<usize, VerificationError> {
        // Calculate padding to 4-byte boundary
        let padding = (4 - ((pc + 1) % 4)) % 4;
        let base = pc + 1 + padding;

        // Check we have room for default, low, high (3 x 4 bytes = 12)
        let Some(jump_table_start) = base.checked_add(12) else {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated tableswitch instruction".to_string(),
            });
        };
        if jump_table_start > self.code.len() {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated tableswitch instruction".to_string(),
            });
        }

        // Read default offset
        let default_offset = i32::from_be_bytes([
            self.code[base],
            self.code[base + 1],
            self.code[base + 2],
            self.code[base + 3],
        ]);

        // Validate default target
        if let Err(default_target) = self.checked_branch_target(pc, default_offset) {
            return Err(VerificationError {
                offset: pc,
                message: format!(
                    "tableswitch default target {} out of bounds",
                    default_target
                ),
            });
        }

        // Read low and high
        let low = i32::from_be_bytes([
            self.code[base + 4],
            self.code[base + 5],
            self.code[base + 6],
            self.code[base + 7],
        ]);
        let high = i32::from_be_bytes([
            self.code[base + 8],
            self.code[base + 9],
            self.code[base + 10],
            self.code[base + 11],
        ]);

        if high < low {
            return Err(VerificationError {
                offset: pc,
                message: format!("tableswitch high ({}) < low ({})", high, low),
            });
        }

        let num_offsets_i64 = i64::from(high) - i64::from(low) + 1;
        let Ok(num_offsets) = usize::try_from(num_offsets_i64) else {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated tableswitch jump table".to_string(),
            });
        };

        // Check we have room for all jump offsets without overflow
        let Some(end) = num_offsets
            .checked_mul(4)
            .and_then(|bytes| jump_table_start.checked_add(bytes))
        else {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated tableswitch jump table".to_string(),
            });
        };
        if end > self.code.len() {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated tableswitch jump table".to_string(),
            });
        }

        // Validate each jump target
        for i in 0..num_offsets {
            let offset_pos = jump_table_start + i * 4;
            let offset = i32::from_be_bytes([
                self.code[offset_pos],
                self.code[offset_pos + 1],
                self.code[offset_pos + 2],
                self.code[offset_pos + 3],
            ]);

            if let Err(target) = self.checked_branch_target(pc, offset) {
                return Err(VerificationError {
                    offset: pc,
                    message: format!(
                        "tableswitch case {} target {} out of bounds",
                        i64::from(low) + i as i64,
                        target
                    ),
                });
            }
        }

        Ok(end - pc)
    }

    /// Validate lookupswitch instruction and return its total byte length
    fn validate_lookupswitch(&self, pc: usize) -> Result<usize, VerificationError> {
        // Calculate padding to 4-byte boundary
        let padding = (4 - ((pc + 1) % 4)) % 4;
        let base = pc + 1 + padding;

        // Check we have room for default and npairs (2 x 4 bytes = 8)
        let Some(pairs_start) = base.checked_add(8) else {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated lookupswitch instruction".to_string(),
            });
        };
        if pairs_start > self.code.len() {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated lookupswitch instruction".to_string(),
            });
        }

        // Read default offset
        let default_offset = i32::from_be_bytes([
            self.code[base],
            self.code[base + 1],
            self.code[base + 2],
            self.code[base + 3],
        ]);

        // Validate default target
        if let Err(default_target) = self.checked_branch_target(pc, default_offset) {
            return Err(VerificationError {
                offset: pc,
                message: format!(
                    "lookupswitch default target {} out of bounds",
                    default_target
                ),
            });
        }

        // Read npairs (must be >= 0 per JVMS §6.5)
        let npairs_i32 = i32::from_be_bytes([
            self.code[base + 4],
            self.code[base + 5],
            self.code[base + 6],
            self.code[base + 7],
        ]);
        if npairs_i32 < 0 {
            return Err(VerificationError {
                offset: pc,
                message: format!("lookupswitch has negative npairs ({})", npairs_i32),
            });
        }
        let npairs = npairs_i32 as usize;

        // Check we have room for all pairs (8 bytes each: match + offset) without overflow
        let Some(end) = npairs
            .checked_mul(8)
            .and_then(|bytes| pairs_start.checked_add(bytes))
        else {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated lookupswitch match-offset pairs".to_string(),
            });
        };
        if end > self.code.len() {
            return Err(VerificationError {
                offset: pc,
                message: "Truncated lookupswitch match-offset pairs".to_string(),
            });
        }

        // Validate each jump target and check match values are sorted
        let mut last_match: Option<i32> = None;
        for i in 0..npairs {
            let pair_pos = pairs_start + i * 8;
            let match_val = i32::from_be_bytes([
                self.code[pair_pos],
                self.code[pair_pos + 1],
                self.code[pair_pos + 2],
                self.code[pair_pos + 3],
            ]);

            // Check match values are sorted (JVMS 4.9.1)
            if let Some(last) = last_match {
                if match_val <= last {
                    return Err(VerificationError {
                        offset: pc,
                        message: format!(
                            "lookupswitch match values not sorted: {} after {}",
                            match_val, last
                        ),
                    });
                }
            }
            last_match = Some(match_val);

            let offset = i32::from_be_bytes([
                self.code[pair_pos + 4],
                self.code[pair_pos + 5],
                self.code[pair_pos + 6],
                self.code[pair_pos + 7],
            ]);

            if let Err(target) = self.checked_branch_target(pc, offset) {
                return Err(VerificationError {
                    offset: pc,
                    message: format!(
                        "lookupswitch case {} target {} out of bounds",
                        match_val, target
                    ),
                });
            }
        }

        Ok(end - pc)
    }

    /// Verify exception table entries
    fn verify_exception_table(&self, errors: &mut Vec<VerificationError>) {
        for (i, entry) in self.exception_table.iter().enumerate() {
            let start_pc = entry.start_pc as usize;
            let end_pc = entry.end_pc as usize;
            let handler_pc = entry.handler_pc as usize;

            // Validate start_pc
            if start_pc >= self.code.len() {
                errors.push(VerificationError {
                    offset: 0,
                    message: format!(
                        "Exception handler {} start_pc {} out of bounds (code length: {})",
                        i,
                        start_pc,
                        self.code.len()
                    ),
                });
            }

            // Validate end_pc (exclusive, so can equal code.len())
            if end_pc > self.code.len() {
                errors.push(VerificationError {
                    offset: 0,
                    message: format!(
                        "Exception handler {} end_pc {} out of bounds (code length: {})",
                        i,
                        end_pc,
                        self.code.len()
                    ),
                });
            }

            // Validate start_pc < end_pc
            if start_pc >= end_pc {
                errors.push(VerificationError {
                    offset: 0,
                    message: format!(
                        "Exception handler {} has invalid range: start_pc {} >= end_pc {}",
                        i, start_pc, end_pc
                    ),
                });
            }

            // Validate handler_pc
            if handler_pc >= self.code.len() {
                errors.push(VerificationError {
                    offset: 0,
                    message: format!(
                        "Exception handler {} handler_pc {} out of bounds (code length: {})",
                        i,
                        handler_pc,
                        self.code.len()
                    ),
                });
            }
        }
    }
}

/// Quick verification function that returns VMResult
pub fn verify_bytecode(code: &[u8], exception_table: &[ExceptionTableEntry]) -> VMResult<()> {
    let verifier = BytecodeVerifier::new(code, exception_table);
    let result = verifier.verify();

    if result.valid {
        Ok(())
    } else {
        let error_msg = result
            .errors
            .iter()
            .map(|e| format!("@{}: {}", e.offset, e.message))
            .collect::<Vec<_>>()
            .join("; ");
        Err(VMError::VerifyError(error_msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_simple_bytecode() {
        // iconst_0, ireturn
        let code = vec![0x03, 0xac];
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(result.valid, "Expected valid: {:?}", result.errors);
    }

    #[test]
    fn test_invalid_opcode() {
        // 0xff is invalid in current JVM
        let code = vec![0xff];
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(!result.valid);
        assert!(result.errors[0].message.contains("Invalid opcode"));
    }

    #[test]
    fn test_truncated_instruction() {
        // sipush needs 2 operand bytes
        let code = vec![0x11, 0x00]; // Missing second byte
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(!result.valid);
        assert!(result.errors[0].message.contains("Truncated"));
    }

    #[test]
    fn test_valid_branch() {
        // goto +3 (to position 5), nop, nop, nop, return
        let code = vec![0xa7, 0x00, 0x05, 0x00, 0x00, 0xb1];
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(result.valid, "Expected valid: {:?}", result.errors);
    }

    #[test]
    fn test_invalid_branch_target() {
        // goto +100 (way past end)
        let code = vec![0xa7, 0x00, 0x64, 0xb1];
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(!result.valid);
        assert!(result.errors[0].message.contains("out of bounds"));
    }

    #[test]
    fn test_exception_table_valid() {
        let code = vec![0x03, 0x03, 0x03, 0xac]; // 4 bytes
        let exception_table = vec![ExceptionTableEntry {
            start_pc: 0,
            end_pc: 3,
            handler_pc: 3,
            catch_type: None,
        }];
        let result = BytecodeVerifier::new(&code, &exception_table).verify();
        assert!(result.valid, "Expected valid: {:?}", result.errors);
    }

    #[test]
    fn test_exception_table_invalid_range() {
        let code = vec![0x03, 0xac]; // 2 bytes
        let exception_table = vec![ExceptionTableEntry {
            start_pc: 1,
            end_pc: 1, // Invalid: start >= end
            handler_pc: 0,
            catch_type: None,
        }];
        let result = BytecodeVerifier::new(&code, &exception_table).verify();
        assert!(!result.valid);
        assert!(result.errors[0].message.contains("invalid range"));
    }

    #[test]
    fn test_valid_tableswitch_followed_by_instructions() {
        // pc 0: tableswitch (0xaa)
        // pc 1..4: 3 bytes padding -> base = 4
        // pc 4..8: default = +24 (target = 24)
        // pc 8..12: low = 0
        // pc 12..16: high = 1
        // pc 16..20: case 0 = +24 (target = 24)
        // pc 20..24: case 1 = +25 (target = 25)
        // pc 24: iconst_0 (0x03)
        // pc 25: ireturn (0xac)
        let mut code = vec![0xaa, 0x00, 0x00, 0x00];
        code.extend_from_slice(&24i32.to_be_bytes());
        code.extend_from_slice(&0i32.to_be_bytes());
        code.extend_from_slice(&1i32.to_be_bytes());
        code.extend_from_slice(&24i32.to_be_bytes());
        code.extend_from_slice(&25i32.to_be_bytes());
        code.push(0x03);
        code.push(0xac);
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(
            result.valid,
            "Expected valid tableswitch: {:?}",
            result.errors
        );
    }

    #[test]
    fn test_valid_lookupswitch_followed_by_instructions() {
        // pc 0: lookupswitch (0xab)
        // pc 1..4: 3 bytes padding -> base = 4
        // pc 4..8: default = +20 (target = 20)
        // pc 8..12: npairs = 1
        // pc 12..16: match = 42
        // pc 16..20: offset = +20 (target = 20)
        // pc 20: return (0xb1)
        let mut code = vec![0xab, 0x00, 0x00, 0x00];
        code.extend_from_slice(&20i32.to_be_bytes());
        code.extend_from_slice(&1i32.to_be_bytes());
        code.extend_from_slice(&42i32.to_be_bytes());
        code.extend_from_slice(&20i32.to_be_bytes());
        code.push(0xb1);
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(
            result.valid,
            "Expected valid lookupswitch: {:?}",
            result.errors
        );
    }

    #[test]
    fn test_valid_wide_iinc_followed_by_return() {
        // pc 0..6: wide (0xc4), iinc (0x84), index = 0x0100, const = 0xfffe (-2)
        // Note: 0xff is an invalid opcode if verifier wrongly advances by 4 instead of 6!
        // pc 6: return (0xb1)
        let code = vec![0xc4, 0x84, 0x01, 0x00, 0xff, 0xfe, 0xb1];
        let result = BytecodeVerifier::new(&code, &[]).verify();
        assert!(
            result.valid,
            "Expected valid wide iinc: {:?}",
            result.errors
        );
    }

    #[test]
    fn test_tableswitch_overflow_and_lookupswitch_negative_npairs_do_not_panic() {
        // tableswitch with low = i32::MIN, high = i32::MAX (overflows i32 high - low + 1)
        let mut ts = vec![0xaa, 0x00, 0x00, 0x00];
        ts.extend_from_slice(&0i32.to_be_bytes());
        ts.extend_from_slice(&i32::MIN.to_be_bytes());
        ts.extend_from_slice(&i32::MAX.to_be_bytes());
        let ts_res = BytecodeVerifier::new(&ts, &[]).verify();
        assert!(!ts_res.valid);

        // lookupswitch with npairs = -1 (would wrap usize::MAX * 8 in release)
        let mut ls = vec![0xab, 0x00, 0x00, 0x00];
        ls.extend_from_slice(&0i32.to_be_bytes());
        ls.extend_from_slice(&(-1i32).to_be_bytes());
        let ls_res = BytecodeVerifier::new(&ls, &[]).verify();
        assert!(!ls_res.valid);
        assert!(ls_res.errors[0].message.contains("negative npairs"));

        // goto_w with i32::MAX offset (would overflow pc as i32 + offset)
        let mut gw = vec![0x00, 0xc8]; // nop, goto_w at pc = 1
        gw.extend_from_slice(&i32::MAX.to_be_bytes());
        let gw_res = BytecodeVerifier::new(&gw, &[]).verify();
        assert!(!gw_res.valid);
        assert!(gw_res.errors[0].message.contains("out of bounds"));
    }
}
