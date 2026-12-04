// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Taint tracking for data flow analysis

pub mod state;
pub mod tracker;

pub use state::{FlowStep, TaintState, TrustLevel, VulnTypes};
pub use tracker::TaintTracker;
