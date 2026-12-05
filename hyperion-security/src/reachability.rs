// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Reachable-CVE analysis for JVM dependencies (Java and Kotlin).
//!
//! Traditional SCA tools flag every vulnerable coordinate in `pom.xml` or `build.gradle`
//! with equal urgency, drowning teams in unreachable transitive alerts. This module
//! inspects first-party Java and Kotlin source files in the scanned workspace and
//! correlates each vulnerable dependency finding against:
//!
//! 1. **Direct trigger API invocation (`Reachable`)** — first-party source imports or
//!    references the vulnerable library *and* calls a known vulnerable entry point
//!    (e.g., `ObjectMapper.enableDefaultTyping`, `StringSubstitutor.createInterpolator`,
//!    `XStream.fromXML`, `JSON.parseObject`, `Logger.info`/`error`).
//! 2. **Library imported (`Imported`)** — first-party source imports the vulnerable
//!    package/class, without a matched trigger call site.
//! 3. **Transitive-only (`TransitiveOnly`)** — no first-party `.java` or `.kt` file
//!    imports or calls the vulnerable library.

use crate::checks::vulnerable_dependencies::VulnerableDependencyCheck;
use crate::checks::CheckContext;
use crate::finding::{Finding, FlowStep, Location, VulnType};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Reachability classification for a vulnerable dependency finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReachabilityStatus {
    /// First-party code imports/references the library AND invokes a known vulnerable API.
    Reachable,
    /// First-party code imports the library package/type, without a confirmed trigger call.
    Imported,
    /// No first-party Java/Kotlin file references this library.
    TransitiveOnly,
}

impl ReachabilityStatus {
    /// Short human-readable badge for messages and CLI output.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Reachable => "REACHABLE CVE",
            Self::Imported => "IMPORTED CVE",
            Self::TransitiveOnly => "TRANSITIVE-ONLY / UNREACHABLE",
        }
    }
}

/// Concrete source-level evidence linking a dependency CVE to first-party code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReachabilityEvidence {
    pub file: PathBuf,
    pub line: u32,
    pub matched_symbol: String,
    pub code_snippet: String,
}

/// Per-CVE reachability summary entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CveReachabilityEntry {
    pub coordinate: String,
    pub cve: Option<String>,
    pub status: ReachabilityStatus,
    pub evidence: Vec<ReachabilityEvidence>,
}

/// Aggregate reachability analysis report for a workspace scan.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReachabilityReport {
    pub files_inspected: usize,
    pub build_files_scanned: usize,
    pub reachable_count: usize,
    pub imported_count: usize,
    pub transitive_only_count: usize,
    pub entries: Vec<CveReachabilityEntry>,
}

struct CveReachabilityRule {
    group_id: &'static str,
    artifact_id: &'static str,
    package_prefixes: &'static [&'static str],
    trigger_types: &'static [&'static str],
    trigger_calls: &'static [&'static str],
}

const REACHABILITY_RULES: &[CveReachabilityRule] = &[
    CveReachabilityRule {
        group_id: "org.apache.logging.log4j",
        artifact_id: "log4j-core",
        package_prefixes: &["org.apache.logging.log4j"],
        trigger_types: &["LogManager", "Logger"],
        trigger_calls: &[
            "LogManager.getLogger(",
            ".info(",
            ".error(",
            ".warn(",
            ".fatal(",
            ".debug(",
            ".log(",
        ],
    },
    CveReachabilityRule {
        group_id: "log4j",
        artifact_id: "log4j",
        package_prefixes: &["org.apache.log4j"],
        trigger_types: &[
            "SocketServer",
            "SimpleSocketServer",
            "SocketAppender",
            "Logger",
        ],
        trigger_calls: &[
            "SocketServer",
            "SimpleSocketServer",
            "SocketAppender",
            "Logger.getLogger(",
        ],
    },
    CveReachabilityRule {
        group_id: "commons-collections",
        artifact_id: "commons-collections",
        package_prefixes: &["org.apache.commons.collections"],
        trigger_types: &[
            "InvokerTransformer",
            "ChainedTransformer",
            "TransformedMap",
            "LazyMap",
            "ObjectInputStream",
        ],
        trigger_calls: &[
            "InvokerTransformer(",
            "ChainedTransformer(",
            "TransformedMap.decorate(",
            "LazyMap.decorate(",
            ".readObject(",
        ],
    },
    CveReachabilityRule {
        group_id: "com.fasterxml.jackson.core",
        artifact_id: "jackson-databind",
        package_prefixes: &[
            "com.fasterxml.jackson.databind",
            "com.fasterxml.jackson.core",
        ],
        trigger_types: &["ObjectMapper", "ObjectReader"],
        trigger_calls: &[
            ".enableDefaultTyping(",
            ".activateDefaultTyping(",
            ".readValue(",
            ".readTree(",
        ],
    },
    CveReachabilityRule {
        group_id: "com.alibaba",
        artifact_id: "fastjson",
        package_prefixes: &["com.alibaba.fastjson"],
        trigger_types: &["JSON", "ParserConfig"],
        trigger_calls: &[
            "JSON.parse(",
            "JSON.parseObject(",
            "JSON.parseArray(",
            ".setAutoTypeSupport(",
        ],
    },
    CveReachabilityRule {
        group_id: "org.apache.struts",
        artifact_id: "struts2-core",
        package_prefixes: &["org.apache.struts2", "com.opensymphony.xwork2"],
        trigger_types: &["ActionSupport", "OgnlUtil", "ActionContext"],
        trigger_calls: &["OgnlUtil", "ActionSupport", "ActionContext.getContext("],
    },
    CveReachabilityRule {
        group_id: "org.springframework",
        artifact_id: "spring-core",
        package_prefixes: &["org.springframework"],
        trigger_types: &[
            "RequestMapping",
            "PostMapping",
            "GetMapping",
            "WebDataBinder",
            "RestController",
            "Controller",
        ],
        trigger_calls: &[
            "@RequestMapping",
            "@PostMapping",
            "@GetMapping",
            "WebDataBinder",
        ],
    },
    CveReachabilityRule {
        group_id: "org.springframework",
        artifact_id: "spring-beans",
        package_prefixes: &["org.springframework.beans", "org.springframework.web"],
        trigger_types: &["BeanWrapper", "BeanWrapperImpl", "WebDataBinder"],
        trigger_calls: &["BeanWrapperImpl(", ".setPropertyValues(", "WebDataBinder"],
    },
    CveReachabilityRule {
        group_id: "org.apache.httpcomponents",
        artifact_id: "httpclient",
        package_prefixes: &["org.apache.http"],
        trigger_types: &["HttpClients", "CloseableHttpClient", "HttpGet", "HttpPost"],
        trigger_calls: &[
            ".execute(",
            "HttpClients.createDefault(",
            "HttpClients.custom(",
        ],
    },
    CveReachabilityRule {
        group_id: "org.hibernate",
        artifact_id: "hibernate-core",
        package_prefixes: &["org.hibernate"],
        trigger_types: &["Session", "SessionFactory", "EntityManager"],
        trigger_calls: &[".createQuery(", ".createNativeQuery(", ".createSQLQuery("],
    },
    CveReachabilityRule {
        group_id: "com.google.guava",
        artifact_id: "guava",
        package_prefixes: &["com.google.common"],
        trigger_types: &["AtomicDoubleArray", "CompoundOrdering"],
        trigger_calls: &["AtomicDoubleArray(", "CompoundOrdering("],
    },
    CveReachabilityRule {
        group_id: "org.xerial.snappy",
        artifact_id: "snappy-java",
        package_prefixes: &["org.xerial.snappy"],
        trigger_types: &["Snappy", "SnappyInputStream"],
        trigger_calls: &["Snappy.uncompress(", "SnappyInputStream("],
    },
    CveReachabilityRule {
        group_id: "com.squareup.okhttp3",
        artifact_id: "okhttp",
        package_prefixes: &["okhttp3"],
        trigger_types: &["OkHttpClient", "CertificatePinner"],
        trigger_calls: &["OkHttpClient(", "CertificatePinner.Builder(", ".newCall("],
    },
    CveReachabilityRule {
        group_id: "com.google.code.gson",
        artifact_id: "gson",
        package_prefixes: &["com.google.gson"],
        trigger_types: &["Gson", "GsonBuilder", "JsonParser"],
        trigger_calls: &[".fromJson(", "JsonParser.parseString("],
    },
    CveReachabilityRule {
        group_id: "io.netty",
        artifact_id: "netty-all",
        package_prefixes: &["io.netty"],
        trigger_types: &["HttpServerCodec", "HttpRequestDecoder", "ServerBootstrap"],
        trigger_calls: &[
            "HttpServerCodec(",
            "HttpRequestDecoder(",
            "ServerBootstrap(",
        ],
    },
    CveReachabilityRule {
        group_id: "io.netty",
        artifact_id: "netty-codec-http",
        package_prefixes: &["io.netty.handler.codec.http"],
        trigger_types: &["HttpServerCodec", "HttpRequestDecoder"],
        trigger_calls: &["HttpServerCodec(", "HttpRequestDecoder("],
    },
    CveReachabilityRule {
        group_id: "io.jsonwebtoken",
        artifact_id: "jjwt",
        package_prefixes: &["io.jsonwebtoken"],
        trigger_types: &["Jwts", "JwtParser"],
        trigger_calls: &["Jwts.parser(", ".parseClaimsJws(", ".parse("],
    },
    CveReachabilityRule {
        group_id: "com.thoughtworks.xstream",
        artifact_id: "xstream",
        package_prefixes: &["com.thoughtworks.xstream"],
        trigger_types: &["XStream"],
        trigger_calls: &[".fromXML(", "XStream("],
    },
    CveReachabilityRule {
        group_id: "org.apache.commons",
        artifact_id: "commons-text",
        package_prefixes: &["org.apache.commons.text"],
        trigger_types: &["StringSubstitutor"],
        trigger_calls: &[
            "StringSubstitutor.createInterpolator(",
            "StringSubstitutor(",
            ".replace(",
        ],
    },
    CveReachabilityRule {
        group_id: "org.yaml",
        artifact_id: "snakeyaml",
        package_prefixes: &["org.yaml.snakeyaml"],
        trigger_types: &["Yaml"],
        trigger_calls: &[".load(", ".loadAll(", ".loadAs(", "Yaml("],
    },
];

struct IndexedSourceFile {
    path: PathBuf,
    imports: Vec<(u32, String)>,
    lines: Vec<String>,
}

/// Scan build files in `workspace_root` (adding any missing `VulnerableDependency` findings)
/// and enrich all `VulnerableDependency` findings with source-level reachability evidence.
#[must_use]
pub fn analyze_workspace_cve_reachability(
    workspace_root: &Path,
    findings: &mut Vec<Finding>,
) -> ReachabilityReport {
    let mut report = ReachabilityReport::default();

    // 1. Discover and scan Maven/Gradle build files under workspace_root if not already present.
    let existing_keys: HashSet<(PathBuf, String)> = findings
        .iter()
        .filter(|f| f.vuln_type == VulnType::VulnerableDependency)
        .map(|f| (f.source_location.file.clone(), f.code_snippet.clone()))
        .collect();

    let dep_check = VulnerableDependencyCheck;
    let mut build_files_scanned = 0usize;
    let mut source_files = Vec::new();

    if workspace_root.is_dir() {
        for entry in WalkDir::new(workspace_root)
            .into_iter()
            .filter_entry(|e| !is_skipped_dir(e.path()))
            .flatten()
        {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_build_file(file_name) {
                if let Ok(content) = std::fs::read_to_string(path) {
                    build_files_scanned += 1;
                    let ctx = CheckContext::new(path, &content);
                    for dep_finding in dep_check.check_file(&ctx) {
                        let key = (
                            dep_finding.source_location.file.clone(),
                            dep_finding.code_snippet.clone(),
                        );
                        if !existing_keys.contains(&key) {
                            findings.push(dep_finding);
                        }
                    }
                }
            } else if is_jvm_source_file(path) {
                if let Ok(content) = std::fs::read_to_string(path) {
                    source_files.push(index_source_file(path.to_path_buf(), &content));
                }
            }
        }
    } else if workspace_root.is_file() {
        if let Some(parent) = workspace_root.parent() {
            if is_jvm_source_file(workspace_root) {
                if let Ok(content) = std::fs::read_to_string(workspace_root) {
                    source_files.push(index_source_file(workspace_root.to_path_buf(), &content));
                }
            } else {
                // Single build file passed directly: inspect sibling source files in parent dir.
                for entry in WalkDir::new(parent)
                    .into_iter()
                    .filter_entry(|e| !is_skipped_dir(e.path()))
                    .flatten()
                {
                    let path = entry.path();
                    if path.is_file() && is_jvm_source_file(path) {
                        if let Ok(content) = std::fs::read_to_string(path) {
                            source_files.push(index_source_file(path.to_path_buf(), &content));
                        }
                    }
                }
            }
        }
    }

    report.files_inspected = source_files.len();
    report.build_files_scanned = build_files_scanned;

    // 2. Evaluate reachability for every VulnerableDependency finding.
    let mut cache: HashMap<String, (ReachabilityStatus, Vec<ReachabilityEvidence>)> =
        HashMap::new();

    for finding in findings
        .iter_mut()
        .filter(|f| f.vuln_type == VulnType::VulnerableDependency)
    {
        let coord = finding.code_snippet.trim().to_string();
        let (group_id, artifact_id) = parse_coordinate_prefix(&coord);
        let cve = extract_cve(&finding.message);

        let (status, evidence) = cache
            .entry(format!("{group_id}:{artifact_id}"))
            .or_insert_with(|| {
                evaluate_dependency_reachability(&group_id, &artifact_id, &source_files)
            })
            .clone();

        apply_reachability_to_finding(finding, status, &evidence, cve.as_deref());

        match status {
            ReachabilityStatus::Reachable => report.reachable_count += 1,
            ReachabilityStatus::Imported => report.imported_count += 1,
            ReachabilityStatus::TransitiveOnly => report.transitive_only_count += 1,
        }

        report.entries.push(CveReachabilityEntry {
            coordinate: coord,
            cve,
            status,
            evidence,
        });
    }

    report
}

fn evaluate_dependency_reachability(
    group_id: &str,
    artifact_id: &str,
    source_files: &[IndexedSourceFile],
) -> (ReachabilityStatus, Vec<ReachabilityEvidence>) {
    let rule = REACHABILITY_RULES
        .iter()
        .find(|r| r.group_id == group_id && r.artifact_id == artifact_id);

    let fallback_prefix;
    let package_prefixes: &[&str] = if let Some(rule) = rule {
        rule.package_prefixes
    } else {
        fallback_prefix = group_id;
        std::slice::from_ref(&fallback_prefix)
    };
    let trigger_types: &[&str] = rule.map_or(&[], |r| r.trigger_types);
    let trigger_calls: &[&str] = rule.map_or(&[], |r| r.trigger_calls);

    let mut call_evidence = Vec::new();
    let mut import_evidence = Vec::new();

    for file in source_files {
        let mut matched_imports: Vec<(u32, String)> = Vec::new();
        for (line_no, imp) in &file.imports {
            if package_prefixes
                .iter()
                .any(|prefix| imp.starts_with(prefix))
            {
                matched_imports.push((*line_no, imp.clone()));
            }
        }

        let has_fqn_reference = matched_imports.is_empty()
            && file
                .lines
                .iter()
                .any(|line| package_prefixes.iter().any(|prefix| line.contains(prefix)));

        if matched_imports.is_empty() && !has_fqn_reference {
            continue;
        }

        for (line_no, imp) in &matched_imports {
            if import_evidence.len() < 10 {
                import_evidence.push(ReachabilityEvidence {
                    file: file.path.clone(),
                    line: *line_no,
                    matched_symbol: imp.clone(),
                    code_snippet: file
                        .lines
                        .get((*line_no).saturating_sub(1) as usize)
                        .cloned()
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                });
            }
        }

        // Check whether this file invokes a vulnerable trigger call or references a trigger type.
        let file_mentions_trigger_type = trigger_types.is_empty()
            || file
                .lines
                .iter()
                .any(|line| trigger_types.iter().any(|ty| contains_identifier(line, ty)));

        if !file_mentions_trigger_type && !has_fqn_reference {
            continue;
        }

        for (idx, line) in file.lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//")
                || trimmed.starts_with('*')
                || trimmed.starts_with("import ")
                || trimmed.starts_with("package ")
            {
                continue;
            }
            if let Some(&call) = trigger_calls.iter().find(|&&c| trimmed.contains(c)) {
                call_evidence.push(ReachabilityEvidence {
                    file: file.path.clone(),
                    line: (idx + 1) as u32,
                    matched_symbol: call.to_string(),
                    code_snippet: trimmed.to_string(),
                });
                if call_evidence.len() >= 10 {
                    break;
                }
            }
        }
    }

    if !call_evidence.is_empty() {
        (ReachabilityStatus::Reachable, call_evidence)
    } else if !import_evidence.is_empty() {
        (ReachabilityStatus::Imported, import_evidence)
    } else {
        (ReachabilityStatus::TransitiveOnly, Vec::new())
    }
}

fn apply_reachability_to_finding(
    finding: &mut Finding,
    status: ReachabilityStatus,
    evidence: &[ReachabilityEvidence],
    cve: Option<&str>,
) {
    let cve_tag = cve.unwrap_or("dependency");
    let badge = status.badge();

    match status {
        ReachabilityStatus::Reachable => {
            finding.confidence = 0.95;
            finding.rule_id = Some(format!("reachable-cve:{cve_tag}"));
            if let Some(first) = evidence.first() {
                let file_name = first
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("source");
                if !finding.message.starts_with('[') {
                    finding.message = format!(
                        "[{badge}] {} — called at {file_name}:{} (`{}`)",
                        finding.message, first.line, first.matched_symbol
                    );
                }
            }
            for ev in evidence.iter().take(5) {
                finding.dataflow.push(FlowStep {
                    location: Location {
                        file: ev.file.clone(),
                        line: ev.line,
                        column: 1,
                        end_line: ev.line,
                        end_column: (ev.code_snippet.len() as u32).saturating_add(1),
                    },
                    description: format!(
                        "Vulnerable API `{}` invoked in first-party code",
                        ev.matched_symbol
                    ),
                    code_snippet: ev.code_snippet.clone(),
                });
            }
        }
        ReachabilityStatus::Imported => {
            finding.confidence = 0.75;
            finding.rule_id = Some(format!("imported-cve:{cve_tag}"));
            if !finding.message.starts_with('[') {
                finding.message = format!(
                    "[{badge}] {} — imported in {} source location(s)",
                    finding.message,
                    evidence.len()
                );
            }
            for ev in evidence.iter().take(3) {
                finding.dataflow.push(FlowStep {
                    location: Location {
                        file: ev.file.clone(),
                        line: ev.line,
                        column: 1,
                        end_line: ev.line,
                        end_column: (ev.code_snippet.len() as u32).saturating_add(1),
                    },
                    description: format!("Vulnerable library imported via `{}`", ev.matched_symbol),
                    code_snippet: ev.code_snippet.clone(),
                });
            }
        }
        ReachabilityStatus::TransitiveOnly => {
            finding.confidence = 0.35;
            finding.rule_id = Some(format!("transitive-cve:{cve_tag}"));
            if !finding.message.starts_with('[') {
                finding.message = format!(
                    "[{badge}] {} — no direct imports or calls found in first-party Java/Kotlin sources",
                    finding.message
                );
            }
        }
    }
}

fn index_source_file(path: PathBuf, content: &str) -> IndexedSourceFile {
    let mut imports = Vec::new();
    let mut lines = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("import ") {
            let cleaned = rest
                .trim_start_matches("static ")
                .trim()
                .trim_end_matches(';')
                .trim();
            if !cleaned.is_empty() {
                imports.push(((idx + 1) as u32, cleaned.to_string()));
            }
        }
        lines.push(line.to_string());
    }
    IndexedSourceFile {
        path,
        imports,
        lines,
    }
}

fn parse_coordinate_prefix(coord: &str) -> (String, String) {
    let mut parts = coord.split(':');
    let group = parts.next().unwrap_or("").trim().to_string();
    let artifact = parts.next().unwrap_or("").trim().to_string();
    (group, artifact)
}

fn extract_cve(message: &str) -> Option<String> {
    let idx = message.find("CVE-")?;
    let rest = &message[idx..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn contains_identifier(line: &str, ident: &str) -> bool {
    let mut search = line;
    while let Some(pos) = search.find(ident) {
        let before_ok = pos == 0
            || !search.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && search.as_bytes()[pos - 1] != b'_';
        let after_idx = pos + ident.len();
        let after_ok = after_idx >= search.len()
            || !search.as_bytes()[after_idx].is_ascii_alphanumeric()
                && search.as_bytes()[after_idx] != b'_';
        if before_ok && after_ok {
            return true;
        }
        search = &search[after_idx..];
    }
    false
}

fn is_build_file(file_name: &str) -> bool {
    file_name == "pom.xml" || file_name == "build.gradle" || file_name == "build.gradle.kts"
}

fn is_jvm_source_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("java") || ext.eq_ignore_ascii_case("kt"))
}

fn is_skipped_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                ".git" | "target" | "build" | "node_modules" | ".gradle" | ".idea"
            )
        })
}
