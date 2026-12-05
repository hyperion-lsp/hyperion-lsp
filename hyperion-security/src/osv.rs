// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! OSV (Open Source Vulnerability) advisory database and Maven version matcher.
//!
//! Combines Hyperion's built-in curated JVM CVE catalog with offline/cached or
//! opt-in online OSV JSON advisories (<https://ossf.github.io/osv-schema/>).
//!
//! Supported OSV inputs:
//! - Single OSV JSON advisory object (`{"id": "GHSA-...", "affected": [...]}`)
//! - JSON array of OSV advisory objects (`[{...}, {...}]`)
//! - OSV API `/v1/query` response (`{"vulns": [...]}`)
//! - OSV API `/v1/querybatch` response (`{"results": [{"vulns": [...]}]}`)
//! - Directory trees of `.json` advisory files (e.g. a local OSV/GHSA mirror or cache)

use crate::finding::Severity;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Raw OSV advisory JSON record (subset required for JVM/Maven matching and reachability).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvAdvisory {
    pub id: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub severity: Vec<OsvSeverity>,
    #[serde(default)]
    pub affected: Vec<OsvAffected>,
    #[serde(default)]
    pub database_specific: Option<Value>,
}

/// Severity score entry in an OSV record (e.g. `CVSS_V3`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvSeverity {
    #[serde(rename = "type", default)]
    pub severity_type: String,
    #[serde(default)]
    pub score: String,
}

/// Affected package specification in an OSV record.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvAffected {
    #[serde(default)]
    pub package: Option<OsvPackage>,
    #[serde(default)]
    pub ranges: Vec<OsvRange>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub ecosystem_specific: Option<Value>,
}

/// Package identifier in an OSV affected block.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvPackage {
    #[serde(default)]
    pub ecosystem: String,
    #[serde(default)]
    pub name: String,
}

/// Version range in an OSV affected block.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvRange {
    #[serde(rename = "type", default)]
    pub range_type: String,
    #[serde(default)]
    pub events: Vec<OsvRangeEvent>,
}

/// Event marker inside an OSV version range.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsvRangeEvent {
    #[serde(default)]
    pub introduced: Option<String>,
    #[serde(default)]
    pub fixed: Option<String>,
    #[serde(default)]
    pub last_affected: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
}

/// Version matching strategy for a normalized advisory entry.
#[derive(Debug, Clone)]
pub enum VersionMatcher {
    /// Legacy curated pattern (`"2.0-2.14.1"`, `"1.*"`, or exact version).
    RangePattern(String),
    /// Structured OSV version list and range events.
    Osv {
        versions: Vec<String>,
        ranges: Vec<OsvRange>,
    },
}

/// Normalized JVM vulnerability advisory stored in [`AdvisoryDatabase`].
#[derive(Debug, Clone)]
pub struct AdvisoryEntry {
    /// Primary identifier (CVE if known, otherwise GHSA/OSV ID).
    pub id: String,
    /// Explicit `CVE-...` identifier if present in `id` or `aliases`.
    pub cve: Option<String>,
    /// All known aliases (e.g. GHSA + CVE).
    pub aliases: Vec<String>,
    /// Maven `groupId`.
    pub group_id: String,
    /// Maven `artifactId`.
    pub artifact_id: String,
    /// Severity level.
    pub severity: Severity,
    /// Human-readable summary/description.
    pub summary: String,
    /// First known patched version, if available.
    pub fixed_version: Option<String>,
    /// Version predicate.
    pub matcher: VersionMatcher,
    /// Optional JVM package prefixes extracted from OSV `ecosystem_specific`.
    pub package_hints: Vec<String>,
    /// Optional symbol/method names extracted from OSV `ecosystem_specific`.
    pub symbol_hints: Vec<String>,
}

impl AdvisoryEntry {
    /// Returns `true` if `version` is affected by this advisory.
    #[must_use]
    pub fn matches_version(&self, version: &str) -> bool {
        let trimmed = version.trim();
        if trimmed.is_empty() || trimmed.starts_with("${") {
            return false;
        }
        match &self.matcher {
            VersionMatcher::RangePattern(pat) => legacy_version_matches(trimmed, pat),
            VersionMatcher::Osv { versions, ranges } => {
                if versions.iter().any(|v| {
                    v.eq_ignore_ascii_case(trimmed) || compare_maven_versions(trimmed, v) == 0
                }) {
                    return true;
                }
                ranges.iter().any(|r| osv_range_matches(trimmed, r))
            }
        }
    }

    /// Canonical identifier for deduplication and display (prefers CVE when available).
    #[must_use]
    pub fn canonical_id(&self) -> &str {
        self.cve.as_deref().unwrap_or(&self.id)
    }
}

/// Combined built-in + OSV advisory database indexed by `(group_id, artifact_id)`.
#[derive(Debug, Clone, Default)]
pub struct AdvisoryDatabase {
    by_coordinate: HashMap<(String, String), Vec<AdvisoryEntry>>,
    osv_records_loaded: usize,
}

impl AdvisoryDatabase {
    /// Create an empty advisory database.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Create an advisory database pre-populated with Hyperion's built-in curated JVM CVEs.
    #[must_use]
    pub fn with_builtin() -> Self {
        let mut db = Self::default();
        for &(group, artifact, range, cve, severity, summary, fixed) in BUILTIN_ADVISORIES {
            db.insert_entry(AdvisoryEntry {
                id: cve.to_string(),
                cve: Some(cve.to_string()),
                aliases: vec![cve.to_string()],
                group_id: group.to_string(),
                artifact_id: artifact.to_string(),
                severity,
                summary: summary.to_string(),
                fixed_version: fixed.map(ToString::to_string),
                matcher: VersionMatcher::RangePattern(range.to_string()),
                package_hints: Vec::new(),
                symbol_hints: Vec::new(),
            });
        }
        db
    }

    /// Number of OSV records ingested from JSON files or online queries.
    #[must_use]
    pub const fn osv_records_loaded(&self) -> usize {
        self.osv_records_loaded
    }

    /// Total number of advisory entries indexed.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.by_coordinate.values().map(Vec::len).sum()
    }

    /// Insert a single normalized advisory entry.
    pub fn insert_entry(&mut self, entry: AdvisoryEntry) {
        let key = (entry.group_id.clone(), entry.artifact_id.clone());
        let bucket = self.by_coordinate.entry(key).or_default();
        let incoming_canon = entry.canonical_id().to_string();
        // Avoid duplicating an identical (coordinate, CVE/ID, matcher) while allowing
        // OSV records to enrich package/symbol hints and fixed versions.
        if let Some(existing) = bucket.iter_mut().find(|e| {
            e.canonical_id() == incoming_canon
                && matches!(
                    (&e.matcher, &entry.matcher),
                    (VersionMatcher::Osv { .. }, VersionMatcher::Osv { .. })
                )
        }) {
            if existing.fixed_version.is_none() {
                existing.fixed_version = entry.fixed_version;
            }
            for hint in entry.package_hints {
                if !existing.package_hints.contains(&hint) {
                    existing.package_hints.push(hint);
                }
            }
            for hint in entry.symbol_hints {
                if !existing.symbol_hints.contains(&hint) {
                    existing.symbol_hints.push(hint);
                }
            }
            return;
        }
        bucket.push(entry);
    }

    /// Ingest a single parsed [`OsvAdvisory`]. Returns the number of Maven package entries added.
    pub fn add_osv_advisory(&mut self, advisory: &OsvAdvisory) -> usize {
        let cve = find_cve_id(&advisory.id, &advisory.aliases);
        let severity = infer_osv_severity(advisory);
        let summary = advisory
            .summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                advisory
                    .details
                    .as_deref()
                    .and_then(|d| d.lines().find(|l| !l.trim().is_empty()))
            })
            .unwrap_or("Known vulnerability in Maven dependency")
            .trim()
            .to_string();

        let mut added = 0usize;
        for affected in &advisory.affected {
            let Some(pkg) = &affected.package else {
                continue;
            };
            if !pkg.ecosystem.eq_ignore_ascii_case("Maven") {
                continue;
            }
            let Some((group_id, artifact_id)) = pkg.name.split_once(':') else {
                continue;
            };
            let group_id = group_id.trim();
            let artifact_id = artifact_id.trim();
            if group_id.is_empty() || artifact_id.is_empty() {
                continue;
            }

            let fixed_version = affected
                .ranges
                .iter()
                .flat_map(|r| r.events.iter())
                .find_map(|e| e.fixed.as_deref())
                .map(ToString::to_string);

            let (package_hints, symbol_hints) =
                extract_ecosystem_hints(affected.ecosystem_specific.as_ref());

            self.insert_entry(AdvisoryEntry {
                id: advisory.id.clone(),
                cve: cve.clone(),
                aliases: advisory.aliases.clone(),
                group_id: group_id.to_string(),
                artifact_id: artifact_id.to_string(),
                severity,
                summary: summary.clone(),
                fixed_version,
                matcher: VersionMatcher::Osv {
                    versions: affected.versions.clone(),
                    ranges: affected.ranges.clone(),
                },
                package_hints,
                symbol_hints,
            });
            added += 1;
        }

        if added > 0 {
            self.osv_records_loaded += 1;
        }
        added
    }

    /// Parse OSV JSON content (single object, array, `{"vulns":[...]}`, or `{"results":[...]}`).
    pub fn load_osv_json_str(&mut self, raw: &str) -> Result<usize, String> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid OSV JSON: {e}"))?;
        let mut advisories = Vec::new();

        if let Some(arr) = value.as_array() {
            for item in arr {
                if let Ok(adv) = serde_json::from_value::<OsvAdvisory>(item.clone()) {
                    advisories.push(adv);
                }
            }
        } else if let Some(obj) = value.as_object() {
            if let Some(vulns) = obj.get("vulns").and_then(Value::as_array) {
                for item in vulns {
                    if let Ok(adv) = serde_json::from_value::<OsvAdvisory>(item.clone()) {
                        advisories.push(adv);
                    }
                }
            } else if let Some(results) = obj.get("results").and_then(Value::as_array) {
                for result in results {
                    if let Some(vulns) = result.get("vulns").and_then(Value::as_array) {
                        for item in vulns {
                            if let Ok(adv) = serde_json::from_value::<OsvAdvisory>(item.clone()) {
                                advisories.push(adv);
                            }
                        }
                    }
                }
            } else if obj.contains_key("id") {
                let adv: OsvAdvisory = serde_json::from_value(value)
                    .map_err(|e| format!("invalid OSV advisory object: {e}"))?;
                advisories.push(adv);
            } else {
                return Err(
                    "unrecognized OSV JSON shape (expected advisory object, array, or vulns wrapper)"
                        .to_string(),
                );
            }
        } else {
            return Err("OSV JSON root must be an object or array".to_string());
        }

        let mut entries_added = 0usize;
        for adv in &advisories {
            entries_added += self.add_osv_advisory(adv);
        }
        Ok(entries_added)
    }

    /// Load OSV JSON advisory records from a single `.json` file or recursively from a directory.
    pub fn load_path(&mut self, path: &Path) -> Result<usize, String> {
        if !path.exists() {
            return Err(format!("advisory path does not exist: {}", path.display()));
        }
        if path.is_file() {
            let content = std::fs::read_to_string(path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            return self.load_osv_json_str(&content);
        }

        let mut total = 0usize;
        for entry in WalkDir::new(path).into_iter().flatten() {
            let entry_path = entry.path();
            if entry_path.is_file()
                && entry_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                if let Ok(content) = std::fs::read_to_string(entry_path) {
                    if let Ok(added) = self.load_osv_json_str(&content) {
                        total += added;
                    }
                }
            }
        }
        Ok(total)
    }

    /// Load cached OSV advisories from the default local cache directory if it exists.
    ///
    /// Resolves `HYPERION_OSV_CACHE_DIR` first, otherwise `$HOME/.cache/hyperion/osv`.
    pub fn load_default_cache(&mut self) -> usize {
        let Some(cache_dir) = default_osv_cache_dir() else {
            return 0;
        };
        if !cache_dir.is_dir() {
            return 0;
        }
        self.load_path(&cache_dir).unwrap_or(0)
    }

    /// Query the public OSV API (`https://api.osv.dev/v1/querybatch`) for Maven coordinates,
    /// caching full advisory JSON files locally for subsequent offline scans.
    ///
    /// Uses the system `curl` binary with bounded timeouts to avoid adding HTTP crate weight.
    pub fn query_osv_online(
        &mut self,
        coordinates: &[(String, String, String)],
        cache_dir: Option<&Path>,
    ) -> Result<usize, String> {
        if coordinates.is_empty() {
            return Ok(0);
        }

        let mut unique_coords: Vec<(&str, &str, &str)> = Vec::new();
        let mut seen = HashSet::new();
        for (g, a, v) in coordinates {
            if g.is_empty() || a.is_empty() || v.is_empty() || v.starts_with("${") {
                continue;
            }
            if seen.insert((g.as_str(), a.as_str(), v.as_str())) {
                unique_coords.push((g.as_str(), a.as_str(), v.as_str()));
            }
        }
        if unique_coords.is_empty() {
            return Ok(0);
        }

        let queries: Vec<Value> = unique_coords
            .iter()
            .take(500)
            .map(|(g, a, v)| {
                serde_json::json!({
                    "version": v,
                    "package": {
                        "name": format!("{g}:{a}"),
                        "ecosystem": "Maven"
                    }
                })
            })
            .collect();
        let payload = serde_json::json!({ "queries": queries }).to_string();

        let output = std::process::Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "15",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "-d",
                &payload,
                "https://api.osv.dev/v1/querybatch",
            ])
            .output()
            .map_err(|e| format!("failed to invoke curl for OSV query: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("OSV API querybatch failed: {}", stderr.trim()));
        }

        let body = String::from_utf8(output.stdout)
            .map_err(|e| format!("OSV API returned invalid UTF-8: {e}"))?;
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| format!("invalid OSV batch response: {e}"))?;

        // Collect unique vulnerability IDs returned by querybatch (querybatch omits `affected`
        // details, so we fetch full records via `/v1/vulns/<id>` and cache them).
        let mut vuln_ids = Vec::new();
        let mut seen_ids = HashSet::new();
        if let Some(results) = parsed.get("results").and_then(Value::as_array) {
            for result in results {
                if let Some(vulns) = result.get("vulns").and_then(Value::as_array) {
                    for vuln in vulns {
                        if let Some(id) = vuln.get("id").and_then(Value::as_str) {
                            if seen_ids.insert(id.to_string()) {
                                vuln_ids.push(id.to_string());
                            }
                        }
                    }
                }
            }
        }

        if let Some(dir) = cache_dir {
            let _ = std::fs::create_dir_all(dir);
        }

        let mut added = 0usize;
        for vuln_id in vuln_ids.iter().take(100) {
            let safe_name: String = vuln_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let cached_file = cache_dir.map(|dir| dir.join(format!("{safe_name}.json")));

            if let Some(ref cf) = cached_file {
                if cf.is_file() {
                    if let Ok(raw) = std::fs::read_to_string(cf) {
                        if let Ok(count) = self.load_osv_json_str(&raw) {
                            added += count;
                            continue;
                        }
                    }
                }
            }

            let url = format!("https://api.osv.dev/v1/vulns/{vuln_id}");
            let vuln_out = std::process::Command::new("curl")
                .args(["-fsSL", "--max-time", "10", &url])
                .output();
            if let Ok(out) = vuln_out {
                if out.status.success() {
                    if let Ok(raw) = String::from_utf8(out.stdout) {
                        if let Some(ref cf) = cached_file {
                            let _ = std::fs::write(cf, &raw);
                        }
                        if let Ok(count) = self.load_osv_json_str(&raw) {
                            added += count;
                        }
                    }
                }
            }
        }

        Ok(added)
    }

    /// Match a Maven dependency `(group_id, artifact_id, version)` against all loaded advisories.
    ///
    /// Deduplicates overlapping built-in and OSV advisories that share the same CVE ID,
    /// preferring entries with richer metadata (fixed version / ecosystem hints).
    #[must_use]
    pub fn match_dependency(
        &self,
        group_id: &str,
        artifact_id: &str,
        version: &str,
    ) -> Vec<&AdvisoryEntry> {
        let Some(entries) = self
            .by_coordinate
            .get(&(group_id.to_string(), artifact_id.to_string()))
        else {
            return Vec::new();
        };

        let mut matched: Vec<&AdvisoryEntry> = Vec::new();
        let mut seen_canon: HashMap<String, usize> = HashMap::new();

        for entry in entries {
            if !entry.matches_version(version) {
                continue;
            }
            let canon = entry.canonical_id().to_string();
            if let Some(&idx) = seen_canon.get(&canon) {
                let existing = matched[idx];
                let entry_richness = usize::from(entry.fixed_version.is_some())
                    + entry.package_hints.len()
                    + entry.symbol_hints.len();
                let existing_richness = usize::from(existing.fixed_version.is_some())
                    + existing.package_hints.len()
                    + existing.symbol_hints.len();
                if entry_richness > existing_richness {
                    matched[idx] = entry;
                }
            } else {
                seen_canon.insert(canon, matched.len());
                matched.push(entry);
            }
        }

        matched
    }

    /// Return all known package/symbol hints across loaded advisories for `(group_id, artifact_id)`.
    #[must_use]
    pub fn hints_for_coordinate(
        &self,
        group_id: &str,
        artifact_id: &str,
    ) -> (Vec<String>, Vec<String>) {
        let mut packages = Vec::new();
        let mut symbols = Vec::new();
        if let Some(entries) = self
            .by_coordinate
            .get(&(group_id.to_string(), artifact_id.to_string()))
        {
            for entry in entries {
                for p in &entry.package_hints {
                    if !packages.contains(p) {
                        packages.push(p.clone());
                    }
                }
                for s in &entry.symbol_hints {
                    if !symbols.contains(s) {
                        symbols.push(s.clone());
                    }
                }
            }
        }
        (packages, symbols)
    }
}

/// Resolve the default local OSV cache directory (`$HYPERION_OSV_CACHE_DIR` or `~/.cache/hyperion/osv`).
#[must_use]
pub fn default_osv_cache_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("HYPERION_OSV_CACHE_DIR") {
        if !explicit.trim().is_empty() {
            return Some(PathBuf::from(explicit));
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    Some(
        PathBuf::from(home)
            .join(".cache")
            .join("hyperion")
            .join("osv"),
    )
}

fn find_cve_id(id: &str, aliases: &[String]) -> Option<String> {
    if id.starts_with("CVE-") {
        return Some(id.to_string());
    }
    aliases.iter().find(|a| a.starts_with("CVE-")).cloned()
}

fn infer_osv_severity(advisory: &OsvAdvisory) -> Severity {
    if let Some(db_sev) = advisory
        .database_specific
        .as_ref()
        .and_then(|v| v.get("severity"))
        .and_then(Value::as_str)
    {
        match db_sev.to_ascii_uppercase().as_str() {
            "CRITICAL" => return Severity::Critical,
            "HIGH" => return Severity::High,
            "MODERATE" | "MEDIUM" => return Severity::Medium,
            "LOW" => return Severity::Low,
            _ => {}
        }
    }

    for sev in &advisory.severity {
        if let Ok(score) = sev.score.trim().parse::<f32>() {
            return cvss_score_to_severity(score);
        }
        if sev.score.starts_with("CVSS:3.") || sev.score.starts_with("CVSS:4.") {
            if let Some(score) = estimate_cvss3_vector_severity(&sev.score) {
                return score;
            }
        }
    }

    Severity::High
}

fn cvss_score_to_severity(score: f32) -> Severity {
    if score >= 9.0 {
        Severity::Critical
    } else if score >= 7.0 {
        Severity::High
    } else if score >= 4.0 {
        Severity::Medium
    } else {
        Severity::Low
    }
}

fn estimate_cvss3_vector_severity(vector: &str) -> Option<Severity> {
    // Lightweight CVSS v3 vector heuristic when numeric score is omitted:
    // Remote unauthenticated High impact across C/I/A -> Critical, High C or I -> High, else Medium.
    let av_network = vector.contains("/AV:N");
    let pr_none = vector.contains("/PR:N");
    let c_high = vector.contains("/C:H");
    let i_high = vector.contains("/I:H");
    let a_high = vector.contains("/A:H");

    if av_network && pr_none && c_high && i_high && a_high {
        Some(Severity::Critical)
    } else if c_high || i_high || (av_network && a_high) {
        Some(Severity::High)
    } else if vector.contains("/C:L") || vector.contains("/I:L") || vector.contains("/A:L") {
        Some(Severity::Medium)
    } else {
        None
    }
}

fn extract_ecosystem_hints(eco: Option<&Value>) -> (Vec<String>, Vec<String>) {
    let mut packages = Vec::new();
    let mut symbols = Vec::new();
    let Some(obj) = eco.and_then(Value::as_object) else {
        return (packages, symbols);
    };

    if let Some(imports) = obj.get("imports").and_then(Value::as_array) {
        for imp in imports {
            if let Some(path) = imp.get("path").and_then(Value::as_str) {
                if !path.is_empty() && !packages.contains(&path.to_string()) {
                    packages.push(path.to_string());
                }
            }
            if let Some(syms) = imp.get("symbols").and_then(Value::as_array) {
                for s in syms.iter().filter_map(Value::as_str) {
                    if !s.is_empty() && !symbols.contains(&s.to_string()) {
                        symbols.push(s.to_string());
                    }
                }
            }
        }
    }

    for key in ["packages", "package_prefixes"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for p in arr.iter().filter_map(Value::as_str) {
                if !p.is_empty() && !packages.contains(&p.to_string()) {
                    packages.push(p.to_string());
                }
            }
        }
    }
    for key in ["symbols", "functions", "methods"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for s in arr.iter().filter_map(Value::as_str) {
                if !s.is_empty() && !symbols.contains(&s.to_string()) {
                    symbols.push(s.to_string());
                }
            }
        }
    }

    (packages, symbols)
}

fn osv_range_matches(version: &str, range: &OsvRange) -> bool {
    if range.range_type.eq_ignore_ascii_case("GIT") || range.events.is_empty() {
        return false;
    }

    let mut active_introduced: Option<&str> = None;
    for event in &range.events {
        if let Some(intro) = event.introduced.as_deref() {
            active_introduced = Some(intro);
        }
        if let Some(fixed) = event.fixed.as_deref() {
            if let Some(intro) = active_introduced {
                let lower_ok = intro == "0" || compare_maven_versions(version, intro) >= 0;
                let upper_ok = compare_maven_versions(version, fixed) < 0;
                if lower_ok && upper_ok {
                    return true;
                }
                active_introduced = None;
            }
        }
        if let Some(last) = event.last_affected.as_deref() {
            if let Some(intro) = active_introduced {
                let lower_ok = intro == "0" || compare_maven_versions(version, intro) >= 0;
                let upper_ok = compare_maven_versions(version, last) <= 0;
                if lower_ok && upper_ok {
                    return true;
                }
                active_introduced = None;
            }
        }
        if let Some(limit) = event.limit.as_deref() {
            if let Some(intro) = active_introduced {
                let lower_ok = intro == "0" || compare_maven_versions(version, intro) >= 0;
                let upper_ok = limit == "*" || compare_maven_versions(version, limit) < 0;
                if lower_ok && upper_ok {
                    return true;
                }
                active_introduced = None;
            }
        }
    }

    // Open-ended introduced range (no fix published yet).
    if let Some(intro) = active_introduced {
        return intro == "0" || compare_maven_versions(version, intro) >= 0;
    }
    false
}

/// Evaluate legacy pattern formats (`"2.0-2.14.1"`, `"1.*"`, or exact `"2.14.0"`).
#[must_use]
pub fn legacy_version_matches(version: &str, pattern: &str) -> bool {
    let base = strip_version_qualifier(version);
    if let Some((min, max)) = pattern.split_once('-') {
        return compare_maven_versions(base, min) >= 0 && compare_maven_versions(base, max) <= 0;
    }
    if pattern.contains('*') {
        let ver_parts: Vec<&str> = base.split('.').collect();
        let pat_parts: Vec<&str> = pattern.split('.').collect();
        for (idx, p) in pat_parts.iter().enumerate() {
            if *p == "*" {
                return true;
            }
            if idx >= ver_parts.len() || ver_parts[idx] != *p {
                return false;
            }
        }
        return true;
    }
    compare_maven_versions(base, pattern) == 0
}

fn strip_version_qualifier(v: &str) -> &str {
    // Strip common Maven qualifiers such as `-SNAPSHOT`, `-jre`, `.Final`, `.RELEASE`.
    let without_dash = v.split('-').next().unwrap_or(v);
    for suffix in [".Final", ".RELEASE", ".GA", ".SP1", ".SP2"] {
        if let Some(prefix) = without_dash.strip_suffix(suffix) {
            return prefix;
        }
    }
    without_dash
}

/// Compare two Maven/SemVer version strings numerically segment-by-segment.
/// Returns `-1` if `a < b`, `0` if equal, `1` if `a > b`.
#[must_use]
pub fn compare_maven_versions(a: &str, b: &str) -> i32 {
    let a_base = strip_version_qualifier(a.trim());
    let b_base = strip_version_qualifier(b.trim());
    let a_parts: Vec<&str> = a_base.split('.').collect();
    let b_parts: Vec<&str> = b_base.split('.').collect();
    let max_len = a_parts.len().max(b_parts.len());

    for i in 0..max_len {
        let sa = a_parts.get(i).copied().unwrap_or("0");
        let sb = b_parts.get(i).copied().unwrap_or("0");
        match (sa.parse::<i64>(), sb.parse::<i64>()) {
            (Ok(na), Ok(nb)) => {
                if na < nb {
                    return -1;
                }
                if na > nb {
                    return 1;
                }
            }
            _ => match sa.cmp(sb) {
                std::cmp::Ordering::Less => return -1,
                std::cmp::Ordering::Greater => return 1,
                std::cmp::Ordering::Equal => {}
            },
        }
    }
    0
}

type BuiltinAdvisoryRow = (
    &'static str,         // group_id
    &'static str,         // artifact_id
    &'static str,         // vulnerable_versions range
    &'static str,         // CVE
    Severity,             // severity
    &'static str,         // summary
    Option<&'static str>, // fixed version
);

const BUILTIN_ADVISORIES: &[BuiltinAdvisoryRow] = &[
    (
        "org.apache.logging.log4j",
        "log4j-core",
        "2.0-2.14.1",
        "CVE-2021-44228",
        Severity::Critical,
        "Log4Shell RCE - Remote code execution via JNDI LDAP lookup in log messages",
        Some("2.17.1"),
    ),
    (
        "log4j",
        "log4j",
        "1.0-1.2.17",
        "CVE-2019-17571",
        Severity::Critical,
        "Log4j 1.x deserialization RCE via SocketServer",
        None,
    ),
    (
        "commons-collections",
        "commons-collections",
        "3.0-3.2.1",
        "CVE-2015-7501",
        Severity::Critical,
        "Apache Commons Collections deserialization RCE",
        Some("3.2.2"),
    ),
    (
        "com.fasterxml.jackson.core",
        "jackson-databind",
        "2.0-2.9.10.3",
        "CVE-2020-25649",
        Severity::Critical,
        "Jackson databind deserialization RCE via polymorphic typing",
        Some("2.9.10.8"),
    ),
    (
        "com.fasterxml.jackson.core",
        "jackson-databind",
        "2.10.0-2.10.5.1",
        "CVE-2020-25649",
        Severity::Critical,
        "Jackson databind deserialization RCE via polymorphic typing",
        Some("2.10.5.2"),
    ),
    (
        "com.alibaba",
        "fastjson",
        "1.2.0-1.2.68",
        "CVE-2020-26258",
        Severity::Critical,
        "Fastjson deserialization RCE via autoType bypass",
        Some("1.2.83"),
    ),
    (
        "org.apache.struts",
        "struts2-core",
        "2.0-2.5.25",
        "CVE-2020-17530",
        Severity::Critical,
        "Struts2 OGNL injection RCE",
        Some("2.5.26"),
    ),
    (
        "org.springframework",
        "spring-core",
        "4.0-5.2.19",
        "CVE-2022-22965",
        Severity::Critical,
        "Spring4Shell RCE via class loader manipulation",
        Some("5.2.20"),
    ),
    (
        "org.springframework",
        "spring-core",
        "5.3.0-5.3.17",
        "CVE-2022-22965",
        Severity::Critical,
        "Spring4Shell RCE via class loader manipulation",
        Some("5.3.18"),
    ),
    (
        "org.springframework",
        "spring-beans",
        "4.0-5.2.19",
        "CVE-2022-22965",
        Severity::Critical,
        "Spring4Shell RCE via class loader manipulation",
        Some("5.2.20"),
    ),
    (
        "org.springframework",
        "spring-beans",
        "5.3.0-5.3.17",
        "CVE-2022-22965",
        Severity::Critical,
        "Spring4Shell RCE via class loader manipulation",
        Some("5.3.18"),
    ),
    (
        "org.apache.httpcomponents",
        "httpclient",
        "4.0-4.5.12",
        "CVE-2020-13956",
        Severity::High,
        "Apache HTTP Client request smuggling vulnerability",
        Some("4.5.13"),
    ),
    (
        "org.hibernate",
        "hibernate-core",
        "5.0-5.4.23",
        "CVE-2020-25638",
        Severity::High,
        "Hibernate SQL injection via named queries",
        Some("5.4.24.Final"),
    ),
    (
        "com.google.guava",
        "guava",
        "11.0-29.0",
        "CVE-2018-10237",
        Severity::Medium,
        "Guava unbounded memory allocation DoS via AtomicDoubleArray",
        Some("30.0-jre"),
    ),
    (
        "org.xerial.snappy",
        "snappy-java",
        "1.0-1.1.8.0",
        "CVE-2021-29425",
        Severity::Medium,
        "Snappy-java arbitrary file write vulnerability",
        Some("1.1.8.4"),
    ),
    (
        "com.squareup.okhttp3",
        "okhttp",
        "3.0-3.12.12",
        "CVE-2021-0341",
        Severity::High,
        "OkHttp certificate pinning bypass",
        Some("3.12.13"),
    ),
    (
        "com.google.code.gson",
        "gson",
        "2.0-2.8.8",
        "CVE-2022-25647",
        Severity::Medium,
        "Gson stack overflow DoS via deeply nested objects",
        Some("2.8.9"),
    ),
    (
        "io.netty",
        "netty-all",
        "4.0-4.1.59",
        "CVE-2021-21290",
        Severity::High,
        "Netty HTTP request smuggling vulnerability",
        Some("4.1.60.Final"),
    ),
    (
        "io.netty",
        "netty-codec-http",
        "4.0-4.1.59",
        "CVE-2021-21290",
        Severity::High,
        "Netty HTTP request smuggling vulnerability",
        Some("4.1.60.Final"),
    ),
    (
        "io.jsonwebtoken",
        "jjwt",
        "0.1-0.9.1",
        "CVE-2019-20444",
        Severity::High,
        "JJWT algorithm confusion vulnerability allowing signature bypass",
        Some("0.11.0"),
    ),
    (
        "com.thoughtworks.xstream",
        "xstream",
        "1.0-1.4.17",
        "CVE-2021-39139",
        Severity::Critical,
        "XStream deserialization RCE via arbitrary code execution",
        Some("1.4.18"),
    ),
    (
        "org.apache.commons",
        "commons-text",
        "1.5-1.9",
        "CVE-2022-42889",
        Severity::Critical,
        "Apache Commons Text Text4Shell RCE via string interpolation",
        Some("1.10.0"),
    ),
    (
        "org.yaml",
        "snakeyaml",
        "1.0-1.33",
        "CVE-2022-1471",
        Severity::Critical,
        "SnakeYAML arbitrary code execution via unsafe Constructor deserialization",
        Some("2.0"),
    ),
    (
        "org.postgresql",
        "postgresql",
        "42.0.0-42.3.1",
        "CVE-2022-21724",
        Severity::Critical,
        "PostgreSQL JDBC driver arbitrary class instantiation via connection URL properties",
        Some("42.3.2"),
    ),
    (
        "com.h2database",
        "h2",
        "1.1.100-2.0.204",
        "CVE-2021-42392",
        Severity::Critical,
        "H2 Database JNDI remote code execution via JdbcUtils.getConnection",
        Some("2.0.206"),
    ),
    (
        "org.apache.commons",
        "commons-compress",
        "1.21-1.25.0",
        "CVE-2024-25710",
        Severity::High,
        "Apache Commons Compress infinite loop DoS via malformed DUMP archive",
        Some("1.26.0"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osv_single_record_and_matches_maven_ranges() {
        let json = r#"{
            "id": "GHSA-mjmj-j48q-9wg2",
            "summary": "SnakeYAML unsafe deserialization",
            "aliases": ["CVE-2022-1471"],
            "database_specific": { "severity": "CRITICAL" },
            "affected": [{
                "package": { "ecosystem": "Maven", "name": "org.yaml:snakeyaml" },
                "ranges": [{
                    "type": "ECOSYSTEM",
                    "events": [{ "introduced": "0" }, { "fixed": "2.0" }]
                }],
                "ecosystem_specific": {
                    "imports": [{
                        "path": "org.yaml.snakeyaml",
                        "symbols": ["Yaml.load", "Yaml.loadAs"]
                    }]
                }
            }]
        }"#;

        let mut db = AdvisoryDatabase::empty();
        let added = db.load_osv_json_str(json).expect("valid OSV JSON");
        assert_eq!(added, 1);
        assert_eq!(db.osv_records_loaded(), 1);

        let hits = db.match_dependency("org.yaml", "snakeyaml", "1.33");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].canonical_id(), "CVE-2022-1471");
        assert_eq!(hits[0].severity, Severity::Critical);
        assert_eq!(hits[0].fixed_version.as_deref(), Some("2.0"));
        assert!(hits[0]
            .package_hints
            .contains(&"org.yaml.snakeyaml".to_string()));
        assert!(hits[0].symbol_hints.contains(&"Yaml.load".to_string()));

        assert!(db
            .match_dependency("org.yaml", "snakeyaml", "2.0")
            .is_empty());
        assert!(db
            .match_dependency("org.yaml", "snakeyaml", "2.2")
            .is_empty());
    }

    #[test]
    fn parses_osv_query_wrapper_and_last_affected_events() {
        let json = r#"{
            "vulns": [{
                "id": "GHSA-custom-1234",
                "summary": "Custom library RCE",
                "aliases": ["CVE-2025-99999"],
                "severity": [{ "type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H" }],
                "affected": [{
                    "package": { "ecosystem": "Maven", "name": "com.acme:unsafe-lib" },
                    "ranges": [{
                        "type": "ECOSYSTEM",
                        "events": [{ "introduced": "1.2.0" }, { "last_affected": "1.4.5" }]
                    }]
                }]
            }]
        }"#;

        let mut db = AdvisoryDatabase::with_builtin();
        let added = db.load_osv_json_str(json).expect("valid vulns wrapper");
        assert_eq!(added, 1);

        assert!(db
            .match_dependency("com.acme", "unsafe-lib", "1.1.9")
            .is_empty());
        let hit = db.match_dependency("com.acme", "unsafe-lib", "1.4.5");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].severity, Severity::Critical);
        assert_eq!(hit[0].canonical_id(), "CVE-2025-99999");
        assert!(db
            .match_dependency("com.acme", "unsafe-lib", "1.4.6")
            .is_empty());
    }
}
