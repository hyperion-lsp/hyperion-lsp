// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Shared report formatters (Text, JSON, SARIF 2.1.0) for Hyperion SAST scans.
//!
//! Used by `hyperion-lsp scan`, `hyperion-security`, and CI pipelines. SARIF 2.1.0
//! output includes full rule metadata, CWE tags, confidence scores, and interactive
//! `codeFlows` / `threadFlows` for taint traces and reachable-CVE call chains.

use crate::finding::{group_findings, Finding, Severity};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Render findings as human-readable plain text (grouped or individual).
#[must_use]
pub fn render_text(findings: &[Finding], grouped: bool) -> String {
    if findings.is_empty() {
        return "No security issues found.\n".to_string();
    }

    let mut out = String::new();
    if grouped {
        let groups = group_findings(findings);
        let _ = writeln!(
            out,
            "\n{} security issue(s) found ({} unique patterns):\n",
            findings.len(),
            groups.len()
        );
        let _ = writeln!(out, "{}", "=".repeat(80));
        for (i, group) in groups.iter().enumerate() {
            let _ = writeln!(
                out,
                "\n[{}] {} - {} ({} occurrence{})",
                i + 1,
                group.severity,
                group.vuln_type,
                group.count,
                if group.count == 1 { "" } else { "s" }
            );
            let _ = writeln!(out, "    {}", group.example_finding.message);
            let _ = writeln!(out, "    CWE: {}", group.vuln_type.cwe_id());
            let _ = writeln!(out, "\n    Locations:");
            let show_count = 10.min(group.count);
            for loc in &group.locations[..show_count] {
                let _ = writeln!(out, "      - {}:{}", loc.file.display(), loc.line);
            }
            if group.count > show_count {
                let _ = writeln!(out, "      ... ({} more)", group.count - show_count);
            }
            if !group.example_finding.dataflow.is_empty() {
                let _ = writeln!(out, "\n    Dataflow / Reachability:");
                for (step_idx, step) in group.example_finding.dataflow.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "      {}. {}:{} - {}",
                        step_idx + 1,
                        step.location.file.display(),
                        step.location.line,
                        step.description
                    );
                }
            }
            let _ = writeln!(out, "\n    Remediation:");
            for line in group.example_finding.remediation.lines() {
                let _ = writeln!(out, "      {line}");
            }
            let _ = writeln!(out, "{}", "-".repeat(80));
        }
    } else {
        let _ = writeln!(out, "\n{} security issue(s) found:\n", findings.len());
        let _ = writeln!(out, "{}", "=".repeat(80));
        for (i, f) in findings.iter().enumerate() {
            let loc = f.display_location();
            let _ = writeln!(
                out,
                "\n[{}] {} - {} ({})",
                i + 1,
                f.severity,
                f.vuln_type,
                f.vuln_type.cwe_id()
            );
            let _ = writeln!(out, "    Location: {}:{}", loc.file.display(), loc.line);
            let _ = writeln!(out, "    Message:  {}", f.message);
            if !f.dataflow.is_empty() {
                let _ = writeln!(out, "    Dataflow:");
                for (step_idx, step) in f.dataflow.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "      {}. {}:{} - {}",
                        step_idx + 1,
                        step.location.file.display(),
                        step.location.line,
                        step.description
                    );
                }
            }
            let _ = writeln!(out, "    Remediation: {}", f.remediation);
            let _ = writeln!(out, "{}", "-".repeat(80));
        }
    }
    out
}

/// Render findings as pretty-printed JSON.
pub fn render_json(findings: &[Finding]) -> serde_json::Result<String> {
    serde_json::to_string_pretty(findings)
}

/// Build a SARIF 2.1.0 JSON value with rules, CWE tags, and `codeFlows` taint traces.
#[must_use]
pub fn build_sarif_value(findings: &[Finding], tool_name: &str) -> Value {
    let rules = build_sarif_rules(findings);
    let results: Vec<Value> = findings
        .iter()
        .map(|f| {
            let loc = f.display_location();
            let rule_id = f
                .rule_id
                .as_deref()
                .unwrap_or_else(|| f.vuln_type.cwe_id());
            let mut result = json!({
                "ruleId": rule_id,
                "level": sarif_level(f.severity),
                "message": {
                    "text": f.message
                },
                "properties": {
                    "cwe": f.vuln_type.cwe_id(),
                    "vuln_type": f.vuln_type.as_str(),
                    "confidence": f.confidence,
                    "source_kind": f.source_kind,
                    "sink_kind": f.sink_kind,
                    "sanitizers": f.sanitizers,
                    "remediation": f.remediation
                },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": {
                            "uri": loc.file.display().to_string()
                        },
                        "region": {
                            "startLine": loc.line.max(1),
                            "startColumn": loc.column.max(1),
                            "endLine": loc.end_line.max(loc.line.max(1)),
                            "endColumn": loc.end_column.max(1)
                        }
                    }
                }]
            });

            if !f.dataflow.is_empty() {
                let thread_flow_locations: Vec<Value> = f
                    .dataflow
                    .iter()
                    .map(|step| {
                        json!({
                            "location": {
                                "physicalLocation": {
                                    "artifactLocation": {
                                        "uri": step.location.file.display().to_string()
                                    },
                                    "region": {
                                        "startLine": step.location.line.max(1),
                                        "startColumn": step.location.column.max(1),
                                        "endLine": step.location.end_line.max(step.location.line.max(1)),
                                        "endColumn": step.location.end_column.max(1)
                                    }
                                },
                                "message": {
                                    "text": step.description
                                }
                            }
                        })
                    })
                    .collect();

                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "codeFlows".to_string(),
                        json!([{
                            "threadFlows": [{
                                "locations": thread_flow_locations
                            }]
                        }]),
                    );
                }
            }

            result
        })
        .collect();

    json!({
        "$schema": "https://raw.githubusercontent.com/oasis-tcs/sarif-spec/master/Schemata/sarif-schema-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": tool_name,
                    "version": env!("CARGO_PKG_VERSION"),
                    "informationUri": "https://github.com/hyperion-lsp/hyperion-lsp",
                    "rules": rules
                }
            },
            "results": results
        }]
    })
}

/// Render findings as pretty-printed SARIF 2.1.0 JSON.
pub fn render_sarif(findings: &[Finding], tool_name: &str) -> serde_json::Result<String> {
    serde_json::to_string_pretty(&build_sarif_value(findings, tool_name))
}

fn build_sarif_rules(findings: &[Finding]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    for f in findings {
        let rule_id = f
            .rule_id
            .clone()
            .unwrap_or_else(|| f.vuln_type.cwe_id().to_string());
        if !seen.insert(rule_id.clone()) {
            continue;
        }
        let cwe = f.vuln_type.cwe_id();
        rules.push(json!({
            "id": rule_id,
            "name": format!("{:?}", f.vuln_type),
            "shortDescription": {
                "text": f.vuln_type.description()
            },
            "helpUri": format!(
                "https://cwe.mitre.org/data/definitions/{}.html",
                cwe.trim_start_matches("CWE-")
            ),
            "defaultConfiguration": {
                "level": sarif_level(f.vuln_type.default_severity())
            },
            "properties": {
                "tags": ["security", format!("external/cwe/{}", cwe.to_lowercase())]
            }
        }));
    }
    rules
}

const fn sarif_level(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical | Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low | Severity::Info => "note",
    }
}
