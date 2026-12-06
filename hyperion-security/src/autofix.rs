// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic, compiler-safe auto-remediation for high-confidence security findings.
//!
//! Produces minimal, syntax-preserving source edits for Java and Kotlin vulnerabilities
//! where a safe drop-in replacement exists without altering method signatures or requiring
//! new import declarations:
//! - Weak cipher modes (`AES/ECB/...`, `DES`, `RC4`, `Blowfish`) -> `AES/GCM/NoPadding`
//! - Weak hash algorithms (`MD5`, `MD4`, `MD2`, `SHA-1`, `SHA1`) -> `SHA-256`
//! - Deprecated TLS protocols (`SSLv3`, `TLSv1`, `TLSv1.0`, `TLSv1.1`) -> `TLSv1.3`
//! - Insecure cookies (`setSecure(false)`, `setHttpOnly(false)`, `.secure = false`, `.isHttpOnly = false`) -> `true`
//! - Non-cryptographic `Random` -> `java.security.SecureRandom`

use crate::finding::{Finding, VulnType};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A single verified line-level source remediation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedFix {
    pub finding_id: String,
    pub vuln_type: String,
    pub file: PathBuf,
    /// 1-based line number in `file`.
    pub line: u32,
    pub description: String,
    pub original_line: String,
    pub replacement_line: String,
    pub applied: bool,
}

/// Collection of deterministic auto-remediations planned for a set of findings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemediationPlan {
    pub fixes: Vec<PlannedFix>,
}

/// Summary of applying a [`RemediationPlan`] to disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplySummary {
    pub files_modified: usize,
    pub fixes_applied: usize,
    pub fixes_skipped: usize,
}

/// Plan deterministic, compiler-safe remediations for all supported findings.
#[must_use]
pub fn plan_fixes(findings: &[Finding]) -> RemediationPlan {
    let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
    let mut seen_line_keys: HashSet<(PathBuf, u32)> = HashSet::new();
    let mut fixes = Vec::new();

    for finding in findings {
        let loc = finding.display_location();
        let file = &loc.file;
        let source_text = if file.is_file() {
            match file_cache.entry(file.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut().as_str(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let Ok(content) = std::fs::read_to_string(file) else {
                        continue;
                    };
                    entry.insert(content).as_str()
                }
            }
        } else {
            ""
        };

        let Some(planned) = plan_fix_for_finding_in_memory(finding, source_text, None) else {
            continue;
        };
        if !planned.file.is_file() || !seen_line_keys.insert((planned.file.clone(), planned.line)) {
            continue;
        }
        fixes.push(planned);
    }

    RemediationPlan { fixes }
}

/// Plan a deterministic, compiler-safe fix for a single finding using in-memory
/// buffer text (falling back to `source_provider` or disk for cross-file sinks
/// such as Thymeleaf/FreeMarker templates).
#[must_use]
pub fn plan_fix_for_finding_in_memory(
    finding: &Finding,
    source_text: &str,
    source_provider: Option<&dyn Fn(&Path) -> Option<String>>,
) -> Option<PlannedFix> {
    // 1. Cross-file template sink fixes (e.g., Thymeleaf `th:utext` -> `th:text`,
    //    FreeMarker `?no_esc` removal) when an XSS finding points to a template.
    if finding.vuln_type == VulnType::Xss {
        if let Some(sink_loc) = &finding.sink_location {
            if sink_loc.line > 0 && crate::template_context::is_template_extension(&sink_loc.file) {
                let template_text = if sink_loc.file == finding.display_location().file
                    && !source_text.is_empty()
                {
                    Some(source_text.to_owned())
                } else {
                    source_provider
                        .and_then(|provider| provider(&sink_loc.file))
                        .or_else(|| std::fs::read_to_string(&sink_loc.file).ok())
                };
                if let Some(tpl) = template_text {
                    if let Some(orig_line) = tpl.lines().nth((sink_loc.line - 1) as usize) {
                        if let Some((replacement_line, description)) =
                            fix_template_xss(orig_line, &sink_loc.file)
                        {
                            if replacement_line != orig_line {
                                return Some(PlannedFix {
                                    finding_id: finding.id.clone(),
                                    vuln_type: finding.vuln_type.as_str().to_string(),
                                    file: sink_loc.file.clone(),
                                    line: sink_loc.line,
                                    description,
                                    original_line: orig_line.to_string(),
                                    replacement_line,
                                    applied: false,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Same-file line-level fix at the finding's display location.
    let loc = finding.display_location();
    if loc.line == 0 {
        return None;
    }
    let orig_line = source_text.lines().nth((loc.line - 1) as usize)?;
    let is_kotlin = loc
        .file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("kt") || e.eq_ignore_ascii_case("kts"));

    let (replacement_line, description) =
        compute_line_fix(finding.vuln_type, orig_line, is_kotlin)?;
    if replacement_line == orig_line {
        return None;
    }

    Some(PlannedFix {
        finding_id: finding.id.clone(),
        vuln_type: finding.vuln_type.as_str().to_string(),
        file: loc.file.clone(),
        line: loc.line,
        description,
        original_line: orig_line.to_string(),
        replacement_line,
        applied: false,
    })
}

/// Apply all planned fixes safely, verifying each target line matches before writing.
pub fn apply_fixes(plan: &mut RemediationPlan) -> std::io::Result<ApplySummary> {
    let mut by_file: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (idx, fix) in plan.fixes.iter().enumerate() {
        by_file.entry(fix.file.clone()).or_default().push(idx);
    }

    let mut summary = ApplySummary::default();

    for (path, indices) in by_file {
        let raw = std::fs::read_to_string(&path)?;
        let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
        let trailing_newline = raw.ends_with('\n');
        let mut lines: Vec<String> = raw.lines().map(ToString::to_string).collect();
        let mut modified_this_file = false;

        for idx in indices {
            let fix = &mut plan.fixes[idx];
            let zero_idx = fix.line.saturating_sub(1) as usize;
            if let Some(current) = lines.get_mut(zero_idx) {
                if *current == fix.original_line {
                    current.clone_from(&fix.replacement_line);
                    fix.applied = true;
                    modified_this_file = true;
                    summary.fixes_applied += 1;
                } else {
                    summary.fixes_skipped += 1;
                }
            } else {
                summary.fixes_skipped += 1;
            }
        }

        if modified_this_file {
            let mut updated = lines.join(line_ending);
            if trailing_newline {
                updated.push_str(line_ending);
            }
            write_file_preserving(&path, &updated)?;
            summary.files_modified += 1;
        }
    }

    Ok(summary)
}

fn write_file_preserving(path: &Path, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

fn compute_line_fix(vuln_type: VulnType, line: &str, is_kotlin: bool) -> Option<(String, String)> {
    match vuln_type {
        VulnType::WeakEncryptionMode => fix_cipher_transformation(line),
        VulnType::WeakHashAlgorithm => {
            fix_hash_algorithm(line).or_else(|| fix_weak_password_encoder(line, is_kotlin))
        }
        VulnType::WeakCrypto => fix_cipher_transformation(line)
            .or_else(|| fix_hash_algorithm(line))
            .or_else(|| fix_weak_password_encoder(line, is_kotlin)),
        VulnType::InsecureTls => fix_tls_protocol(line),
        VulnType::InsecureCookie => fix_insecure_cookie(line),
        VulnType::InsecureRandom => fix_insecure_random(line, is_kotlin),
        _ => None,
    }
}

fn fix_template_xss(line: &str, template_path: &Path) -> Option<(String, String)> {
    let file_name = template_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("template");
    if let Some(replaced) = replace_case_insensitive_once(line, "th:utext=", "th:text=") {
        return Some((
            replaced,
            format!("Replace unescaped th:utext with auto-escaping th:text in {file_name}"),
        ));
    }
    if let Some(replaced) = replace_case_insensitive_once(line, "data-th-utext=", "data-th-text=") {
        return Some((
            replaced,
            format!(
                "Replace unescaped data-th-utext with auto-escaping data-th-text in {file_name}"
            ),
        ));
    }
    if line.contains("?no_esc") {
        return Some((
            line.replacen("?no_esc", "", 1),
            format!("Remove ?no_esc to restore FreeMarker auto-escaping in {file_name}"),
        ));
    }
    None
}

fn fix_weak_password_encoder(line: &str, is_kotlin: bool) -> Option<(String, String)> {
    if line.contains("NoOpPasswordEncoder.getInstance()") {
        let replacement = if is_kotlin {
            "org.springframework.security.crypto.bcrypt.BCryptPasswordEncoder()"
        } else {
            "new org.springframework.security.crypto.bcrypt.BCryptPasswordEncoder()"
        };
        return Some((
            line.replacen("NoOpPasswordEncoder.getInstance()", replacement, 1),
            "Replace NoOpPasswordEncoder with BCryptPasswordEncoder".to_string(),
        ));
    }
    None
}

fn fix_cipher_transformation(line: &str) -> Option<(String, String)> {
    if !line.contains("Cipher.getInstance") {
        return None;
    }
    let candidates = [
        "\"AES/ECB/PKCS5Padding\"",
        "\"AES/ECB/NoPadding\"",
        "\"AES/ECB/ISO10126Padding\"",
        "\"DES/ECB/PKCS5Padding\"",
        "\"DES/CBC/PKCS5Padding\"",
        "\"DESede/ECB/PKCS5Padding\"",
        "\"DESede\"",
        "\"DES\"",
        "\"RC4\"",
        "\"ARCFOUR\"",
        "\"RC2\"",
        "\"Blowfish\"",
        "\"BLOWFISH\"",
        "\"AES\"",
    ];
    for needle in candidates {
        if let Some(replaced) = replace_case_insensitive_once(line, needle, "\"AES/GCM/NoPadding\"")
        {
            return Some((
                replaced,
                format!(
                    "Replace insecure cipher {needle} with authenticated encryption \"AES/GCM/NoPadding\""
                ),
            ));
        }
    }
    None
}

fn fix_hash_algorithm(line: &str) -> Option<(String, String)> {
    if !line.contains("MessageDigest.getInstance") {
        return None;
    }
    for needle in ["\"MD5\"", "\"MD4\"", "\"MD2\"", "\"SHA-1\"", "\"SHA1\""] {
        if let Some(replaced) = replace_case_insensitive_once(line, needle, "\"SHA-256\"") {
            return Some((
                replaced,
                format!("Upgrade weak hash algorithm {needle} to \"SHA-256\""),
            ));
        }
    }
    None
}

fn fix_tls_protocol(line: &str) -> Option<(String, String)> {
    if !line.contains("SSLContext.getInstance") {
        return None;
    }
    for needle in [
        "\"SSLv3\"",
        "\"SSLv2\"",
        "\"SSL\"",
        "\"TLSv1.1\"",
        "\"TLSv1.0\"",
        "\"TLSv1\"",
        "\"TLS\"",
    ] {
        if let Some(replaced) = replace_case_insensitive_once(line, needle, "\"TLSv1.3\"") {
            return Some((
                replaced,
                format!("Upgrade deprecated TLS/SSL protocol {needle} to \"TLSv1.3\""),
            ));
        }
    }
    None
}

fn fix_insecure_cookie(line: &str) -> Option<(String, String)> {
    let pairs = [
        (
            ".setSecure(false)",
            ".setSecure(true)",
            "Enable Secure flag on cookie",
        ),
        (
            ".setHttpOnly(false)",
            ".setHttpOnly(true)",
            "Enable HttpOnly flag on cookie",
        ),
        (
            ".isHttpOnly = false",
            ".isHttpOnly = true",
            "Enable isHttpOnly attribute on cookie",
        ),
        (
            ".httpOnly = false",
            ".httpOnly = true",
            "Enable httpOnly attribute on cookie",
        ),
        (
            ".secure = false",
            ".secure = true",
            "Enable secure attribute on cookie",
        ),
    ];
    for (from, to, desc) in pairs {
        if line.contains(from) {
            return Some((line.replacen(from, to, 1), desc.to_string()));
        }
    }
    None
}

fn fix_insecure_random(line: &str, is_kotlin: bool) -> Option<(String, String)> {
    if line.contains("SecureRandom") {
        return None;
    }
    if is_kotlin {
        if line.contains("java.util.Random()") {
            return Some((
                line.replacen("java.util.Random()", "java.security.SecureRandom()", 1),
                "Replace java.util.Random() with java.security.SecureRandom()".to_string(),
            ));
        }
        if line.contains("Random()") {
            return Some((
                line.replacen("Random()", "java.security.SecureRandom()", 1),
                "Replace non-cryptographic Random() with java.security.SecureRandom()".to_string(),
            ));
        }
        return None;
    }

    if line.contains("new java.util.Random()") {
        return Some((
            line.replacen(
                "new java.util.Random()",
                "new java.security.SecureRandom()",
                1,
            ),
            "Replace new java.util.Random() with new java.security.SecureRandom()".to_string(),
        ));
    }
    if line.contains("new Random()") {
        return Some((
            line.replacen("new Random()", "new java.security.SecureRandom()", 1),
            "Replace new Random() with new java.security.SecureRandom()".to_string(),
        ));
    }
    None
}

fn replace_case_insensitive_once(
    haystack: &str,
    needle: &str,
    replacement: &str,
) -> Option<String> {
    let lower_haystack = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let idx = lower_haystack.find(&lower_needle)?;
    let mut out = String::with_capacity(haystack.len() + replacement.len());
    out.push_str(&haystack[..idx]);
    out.push_str(replacement);
    out.push_str(&haystack[idx + needle.len()..]);
    Some(out)
}
