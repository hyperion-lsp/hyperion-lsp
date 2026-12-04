// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Intermediate Representation for the formatter
//!
//! This module implements an Oppen-style document IR that represents
//! the structure of formatted output before actual line-breaking decisions
//! are made.

mod builder;
mod document;

pub use builder::DocumentBuilder;
pub use document::{BeginToken, BreakToken, BreakType, ConditionalToken, DocToken, Document};
