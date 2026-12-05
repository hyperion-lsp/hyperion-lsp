// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Call-graph and bytecode-aware reachable-CVE analysis for JVM dependencies (Java and Kotlin).
//!
//! Traditional SCA tools flag every vulnerable coordinate in `pom.xml` or `build.gradle`
//! with equal urgency, drowning teams in unreachable transitive alerts. This module
//! inspects first-party Java and Kotlin sources, resolved Maven/Gradle transitive
//! dependencies, OSV advisories, and compiled dependency JAR bytecode to classify
//! each vulnerable dependency as:
//!
//! 1. **Reachable (`Reachable`)** — first-party code invokes a known vulnerable API
//!    directly *or* via a multi-hop first-party call chain (traced back to HTTP/CLI/framework
//!    entry points when present) *or* via a direct dependency JAR whose bytecode invokes
//!    the vulnerable transitive package.
//! 2. **Library imported (`Imported`)** — first-party source imports the vulnerable
//!    package/class without a confirmed trigger invocation.
//! 3. **Transitive-only (`TransitiveOnly`)** — no first-party Java/Kotlin file or
//!    direct JAR bridge reaches the vulnerable library.

use crate::classpath_discovery::{parse_gradle_lockfile, ResolvedDependency};
use crate::finding::{Finding, FlowStep, Location, VulnType};
use crate::osv::{AdvisoryDatabase, AdvisoryEntry};
use hyperion_bytecode::taint_summary::{extract_jar_call_summary, JarCallEdge};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Reachability classification for a vulnerable dependency finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReachabilityStatus {
    /// First-party code reaches a vulnerable API directly, via call chain, or via JAR bytecode.
    Reachable,
    /// First-party code imports the library package/type, without a confirmed trigger call.
    Imported,
    /// No first-party Java/Kotlin file or reachable JAR bridge references this library.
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

/// Concrete source or bytecode evidence linking a dependency CVE to first-party code.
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
    /// Whether the vulnerable call site is reachable from an HTTP/CLI/framework entry point.
    #[serde(default)]
    pub entry_point_reachable: bool,
    /// Ordered call chain from entry point / caller down to the vulnerable API (or JAR bridge).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_chain: Vec<ReachabilityEvidence>,
    pub evidence: Vec<ReachabilityEvidence>,
}

/// Aggregate reachability analysis report for a workspace scan.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReachabilityReport {
    pub files_inspected: usize,
    pub build_files_scanned: usize,
    pub jars_inspected: usize,
    pub advisories_loaded: usize,
    pub reachable_count: usize,
    pub entry_point_reachable_count: usize,
    pub imported_count: usize,
    pub transitive_only_count: usize,
    pub entries: Vec<CveReachabilityEntry>,
}

/// Extended inputs for call-graph, OSV, and bytecode-aware CVE reachability analysis.
#[derive(Debug, Default)]
pub struct ReachabilityOptions<'a> {
    /// Advisory database (built-in + OSV). When `None`, uses `AdvisoryDatabase::with_builtin()`
    /// merged with any cached OSV JSONs in the default cache directory.
    pub advisories: Option<&'a AdvisoryDatabase>,
    /// Direct and transitive dependencies resolved from Maven/Gradle/lockfiles.
    pub resolved_dependencies: &'a [ResolvedDependency],
    /// Compiled classpath JARs for transitive JAR bytecode reachability and package discovery.
    pub classpath_jars: &'a [PathBuf],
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
    CveReachabilityRule {
        group_id: "org.postgresql",
        artifact_id: "postgresql",
        package_prefixes: &["org.postgresql"],
        trigger_types: &["DriverManager", "PGSimpleDataSource", "Driver"],
        trigger_calls: &["DriverManager.getConnection(", "PGSimpleDataSource("],
    },
    CveReachabilityRule {
        group_id: "com.h2database",
        artifact_id: "h2",
        package_prefixes: &["org.h2"],
        trigger_types: &["JdbcUtils", "JdbcDataSource", "DriverManager"],
        trigger_calls: &["JdbcUtils.getConnection(", "DriverManager.getConnection("],
    },
    CveReachabilityRule {
        group_id: "org.apache.commons",
        artifact_id: "commons-compress",
        package_prefixes: &["org.apache.commons.compress"],
        trigger_types: &["DumpArchiveInputStream", "ArchiveStreamFactory"],
        trigger_calls: &[
            "DumpArchiveInputStream(",
            ".createArchiveInputStream(",
            ".getNextEntry(",
        ],
    },
];

#[derive(Debug, Clone)]
struct IndexedMethod {
    id: usize,
    file_idx: usize,
    class_name: String,
    method_name: String,
    start_line: u32,
    end_line: u32,
    is_entry_point: bool,
    header_snippet: String,
    /// Outgoing `(called_method_name, call_line, line_snippet)` observed inside the method body.
    callees: Vec<(String, u32, String)>,
}

struct IndexedSourceFile {
    path: PathBuf,
    imports: Vec<(u32, String)>,
    lines: Vec<String>,
    method_ids: Vec<usize>,
}

struct WorkspaceCallGraph {
    files: Vec<IndexedSourceFile>,
    methods: Vec<IndexedMethod>,
    /// Map `callee_method_name -> Vec<(caller_method_id, call_line, call_snippet)>`.
    callers_by_name: HashMap<String, Vec<(usize, u32, String)>>,
}

struct IndexedJarBridge {
    jar_path: PathBuf,
    defined_packages: Vec<String>,
    call_edges: Vec<JarCallEdge>,
}

struct EvaluationOutcome {
    status: ReachabilityStatus,
    entry_point_reachable: bool,
    call_chain: Vec<ReachabilityEvidence>,
    evidence: Vec<ReachabilityEvidence>,
}

/// Scan build files in `workspace_root` (adding any missing `VulnerableDependency` findings)
/// and enrich all `VulnerableDependency` findings with source-level and call-graph reachability.
#[must_use]
pub fn analyze_workspace_cve_reachability(
    workspace_root: &Path,
    findings: &mut Vec<Finding>,
) -> ReachabilityReport {
    analyze_workspace_cve_reachability_with_options(
        workspace_root,
        findings,
        &ReachabilityOptions::default(),
    )
}

/// Scan build files, resolved Maven/Gradle dependencies, OSV advisories, first-party call graphs,
/// and classpath JAR bytecode to evaluate CVE reachability across `workspace_root`.
#[must_use]
pub fn analyze_workspace_cve_reachability_with_options(
    workspace_root: &Path,
    findings: &mut Vec<Finding>,
    options: &ReachabilityOptions<'_>,
) -> ReachabilityReport {
    let mut report = ReachabilityReport::default();

    let owned_default_db;
    let advisory_db: &AdvisoryDatabase = if let Some(db) = options.advisories {
        db
    } else {
        let mut db = AdvisoryDatabase::with_builtin();
        let _ = db.load_default_cache();
        owned_default_db = db;
        &owned_default_db
    };
    report.advisories_loaded = advisory_db.entry_count();

    // 1. Collect build files and JVM source files under workspace_root.
    let mut existing_keys: HashSet<(String, String)> = findings
        .iter()
        .filter(|f| f.vuln_type == VulnType::VulnerableDependency)
        .map(|f| {
            let cve = extract_advisory_id(&f.message).unwrap_or_default();
            (f.code_snippet.trim().to_string(), cve)
        })
        .collect();

    let mut build_files_scanned = 0usize;
    let mut discovered_deps: Vec<ResolvedDependency> = options.resolved_dependencies.to_vec();
    let mut raw_sources: Vec<(PathBuf, String)> = Vec::new();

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
                    discovered_deps.extend(extract_deps_from_build_file(path, file_name, &content));
                }
            } else if is_jvm_source_file(path) {
                if let Ok(content) = std::fs::read_to_string(path) {
                    raw_sources.push((path.to_path_buf(), content));
                }
            }
        }
    } else if workspace_root.is_file() {
        if is_jvm_source_file(workspace_root) {
            if let Ok(content) = std::fs::read_to_string(workspace_root) {
                raw_sources.push((workspace_root.to_path_buf(), content));
            }
        } else if let Some(parent) = workspace_root.parent() {
            let file_name = workspace_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if is_build_file(file_name) {
                if let Ok(content) = std::fs::read_to_string(workspace_root) {
                    build_files_scanned += 1;
                    discovered_deps.extend(extract_deps_from_build_file(
                        workspace_root,
                        file_name,
                        &content,
                    ));
                }
            }
            for entry in WalkDir::new(parent)
                .into_iter()
                .filter_entry(|e| !is_skipped_dir(e.path()))
                .flatten()
            {
                let path = entry.path();
                if path.is_file() && is_jvm_source_file(path) {
                    if let Ok(content) = std::fs::read_to_string(path) {
                        raw_sources.push((path.to_path_buf(), content));
                    }
                }
            }
        }
    }

    // Deduplicate dependencies (prefer direct over transitive, and preserve JAR + chain).
    let deduped_deps = deduplicate_resolved_dependencies(discovered_deps);

    // 2. Match every discovered dependency against AdvisoryDatabase (built-in + OSV).
    for dep in &deduped_deps {
        let coord = dep.coordinate();
        for advisory in advisory_db.match_dependency(&dep.group_id, &dep.artifact_id, &dep.version)
        {
            let id = advisory.canonical_id().to_string();
            if !existing_keys.insert((coord.clone(), id)) {
                continue;
            }
            findings.push(build_dependency_finding(dep, advisory));
        }
    }

    // 3. Build first-party Java + Kotlin call graph and index classpath JAR bytecode bridges.
    let call_graph = build_workspace_call_graph(raw_sources);
    let mut jar_bridges: Vec<IndexedJarBridge> = Vec::new();
    let mut jar_set: HashSet<PathBuf> = HashSet::new();
    for jar in options.classpath_jars {
        if jar.is_file() && jar_set.insert(jar.clone()) {
            if let Ok(summary) = extract_jar_call_summary(jar, 4_096) {
                jar_bridges.push(IndexedJarBridge {
                    jar_path: jar.clone(),
                    defined_packages: summary.defined_packages,
                    call_edges: summary.call_edges,
                });
            }
        }
    }
    for dep in &deduped_deps {
        if let Some(jar) = &dep.jar_path {
            if jar.is_file() && jar_set.insert(jar.clone()) {
                if let Ok(summary) = extract_jar_call_summary(jar, 4_096) {
                    jar_bridges.push(IndexedJarBridge {
                        jar_path: jar.clone(),
                        defined_packages: summary.defined_packages,
                        call_edges: summary.call_edges,
                    });
                }
            }
        }
    }

    report.files_inspected = call_graph.files.len();
    report.build_files_scanned = build_files_scanned;
    report.jars_inspected = jar_bridges.len();

    // Index resolved JAR paths by (group, artifact) for package inference.
    let mut dep_jars_by_ga: HashMap<(String, String), PathBuf> = HashMap::new();
    for dep in &deduped_deps {
        if let Some(jar) = &dep.jar_path {
            dep_jars_by_ga
                .entry((dep.group_id.clone(), dep.artifact_id.clone()))
                .or_insert_with(|| jar.clone());
        }
    }

    // 4. Evaluate reachability for every VulnerableDependency finding.
    let mut cache: HashMap<String, EvaluationOutcome> = HashMap::new();

    for finding in findings
        .iter_mut()
        .filter(|f| f.vuln_type == VulnType::VulnerableDependency)
    {
        let coord = finding.code_snippet.trim().to_string();
        let (group_id, artifact_id) = parse_coordinate_prefix(&coord);
        let cve = extract_advisory_id(&finding.message);

        let cache_key = format!("{group_id}:{artifact_id}");
        if !cache.contains_key(&cache_key) {
            let outcome = evaluate_dependency_reachability(
                &group_id,
                &artifact_id,
                advisory_db,
                &call_graph,
                &jar_bridges,
                dep_jars_by_ga.get(&(group_id.clone(), artifact_id.clone())),
            );
            cache.insert(cache_key.clone(), outcome);
        }

        let outcome = &cache[&cache_key];
        apply_reachability_to_finding(finding, outcome, cve.as_deref());

        match outcome.status {
            ReachabilityStatus::Reachable => {
                report.reachable_count += 1;
                if outcome.entry_point_reachable {
                    report.entry_point_reachable_count += 1;
                }
            }
            ReachabilityStatus::Imported => report.imported_count += 1,
            ReachabilityStatus::TransitiveOnly => report.transitive_only_count += 1,
        }

        report.entries.push(CveReachabilityEntry {
            coordinate: coord,
            cve,
            status: outcome.status,
            entry_point_reachable: outcome.entry_point_reachable,
            call_chain: outcome.call_chain.clone(),
            evidence: outcome.evidence.clone(),
        });
    }

    report
}

fn build_dependency_finding(dep: &ResolvedDependency, advisory: &AdvisoryEntry) -> Finding {
    let coord = dep.coordinate();
    let id = advisory.canonical_id();
    let mut message = format!(
        "Vulnerable dependency detected: {coord} - {id} ({})",
        advisory.summary
    );
    if dep.is_transitive && dep.dependency_path.len() > 1 {
        message.push_str(" (transitive dependency via ");
        message.push_str(&dep.dependency_path.join(" -> "));
        message.push(')');
    } else if dep.is_transitive {
        message.push_str(" (transitive dependency)");
    }

    let location = Location {
        file: dep.build_file.clone(),
        line: 1,
        column: 1,
        end_line: 1,
        end_column: 1,
    };
    let mut finding = Finding::new(VulnType::VulnerableDependency, message, location, coord);
    finding.severity = advisory.severity;
    finding.remediation = match advisory.fixed_version.as_deref() {
        Some(fixed) => format!(
            "Upgrade {}:{} to version {fixed} or newer. See {id} for details.",
            dep.group_id, dep.artifact_id
        ),
        None => format!(
            "Upgrade {}:{} to a patched version. See {id} for details.",
            dep.group_id, dep.artifact_id
        ),
    };
    finding
}

fn evaluate_dependency_reachability(
    group_id: &str,
    artifact_id: &str,
    advisory_db: &AdvisoryDatabase,
    call_graph: &WorkspaceCallGraph,
    jar_bridges: &[IndexedJarBridge],
    vuln_jar_path: Option<&PathBuf>,
) -> EvaluationOutcome {
    let rule = REACHABILITY_RULES
        .iter()
        .find(|r| r.group_id == group_id && r.artifact_id == artifact_id);

    let mut package_prefixes: Vec<String> = Vec::new();
    let mut trigger_types: Vec<String> = Vec::new();
    let mut trigger_calls: Vec<String> = Vec::new();

    if let Some(rule) = rule {
        package_prefixes.extend(rule.package_prefixes.iter().map(|s| (*s).to_string()));
        trigger_types.extend(rule.trigger_types.iter().map(|s| (*s).to_string()));
        trigger_calls.extend(rule.trigger_calls.iter().map(|s| (*s).to_string()));
    }

    let (osv_pkgs, osv_syms) = advisory_db.hints_for_coordinate(group_id, artifact_id);
    for pkg in osv_pkgs {
        if !package_prefixes.contains(&pkg) {
            package_prefixes.push(pkg);
        }
    }
    for sym in osv_syms {
        if let Some((ty, meth)) = sym.rsplit_once('.') {
            let simple_ty = ty.rsplit('.').next().unwrap_or(ty);
            if !simple_ty.is_empty() && !trigger_types.contains(&simple_ty.to_string()) {
                trigger_types.push(simple_ty.to_string());
            }
            let call_pat = format!(".{meth}(");
            if !trigger_calls.contains(&call_pat) {
                trigger_calls.push(call_pat);
            }
            let static_pat = format!("{simple_ty}.{meth}(");
            if !trigger_calls.contains(&static_pat) {
                trigger_calls.push(static_pat);
            }
        } else if !sym.is_empty() {
            let call_pat = format!("{sym}(");
            if !trigger_calls.contains(&call_pat) {
                trigger_calls.push(call_pat);
            }
        }
    }

    // If we have the vulnerable JAR on disk, include its defined top packages too.
    if let Some(jar_path) = vuln_jar_path {
        if let Some(bridge) = jar_bridges.iter().find(|b| &b.jar_path == jar_path) {
            for pkg in bridge.defined_packages.iter().take(12) {
                if !package_prefixes.contains(pkg) {
                    package_prefixes.push(pkg.clone());
                }
            }
        }
    }

    if package_prefixes.is_empty() && !group_id.is_empty() {
        package_prefixes.push(group_id.to_string());
    }

    let mut direct_call_hits: Vec<(usize, Option<usize>, ReachabilityEvidence)> = Vec::new();
    let mut import_evidence = Vec::new();

    for (file_idx, file) in call_graph.files.iter().enumerate() {
        let mut matched_imports: Vec<(u32, String)> = Vec::new();
        for (line_no, imp) in &file.imports {
            if package_prefixes
                .iter()
                .any(|prefix| imp.starts_with(prefix.as_str()))
            {
                matched_imports.push((*line_no, imp.clone()));
            }
        }

        let has_fqn_reference = matched_imports.is_empty()
            && file.lines.iter().any(|line| {
                package_prefixes
                    .iter()
                    .any(|prefix| line.contains(prefix.as_str()))
            });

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

        let file_mentions_trigger_type = trigger_types.is_empty()
            || file.lines.iter().any(|line| {
                trigger_types
                    .iter()
                    .any(|ty| contains_identifier(line, ty.as_str()))
            });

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
            let line_no = (idx + 1) as u32;
            let matched_call = if trigger_calls.is_empty() {
                // OSV/generic fallback: any invocation on a referenced imported type/FQN.
                find_generic_package_call(trimmed, &matched_imports, &package_prefixes)
            } else {
                trigger_calls
                    .iter()
                    .find(|c| trimmed.contains(c.as_str()))
                    .cloned()
            };

            if let Some(call) = matched_call {
                let enclosing_method = find_enclosing_method(call_graph, file_idx, line_no);
                direct_call_hits.push((
                    file_idx,
                    enclosing_method,
                    ReachabilityEvidence {
                        file: file.path.clone(),
                        line: line_no,
                        matched_symbol: call,
                        code_snippet: trimmed.to_string(),
                    },
                ));
                if direct_call_hits.len() >= 10 {
                    break;
                }
            }
        }
    }

    if !direct_call_hits.is_empty() {
        let mut best_chain: Vec<ReachabilityEvidence> = Vec::new();
        let mut entry_reachable = false;

        for (_file_idx, enclosing, sink_ev) in &direct_call_hits {
            let (is_entry, chain) = if let Some(method_id) = enclosing {
                trace_call_chain_to_sink(call_graph, *method_id, sink_ev)
            } else {
                (false, vec![sink_ev.clone()])
            };
            if is_entry && !entry_reachable {
                entry_reachable = true;
                best_chain = chain;
                break;
            }
            if chain.len() > best_chain.len() {
                best_chain = chain;
            }
        }

        let evidence: Vec<ReachabilityEvidence> =
            direct_call_hits.into_iter().map(|(_, _, ev)| ev).collect();
        return EvaluationOutcome {
            status: ReachabilityStatus::Reachable,
            entry_point_reachable: entry_reachable,
            call_chain: best_chain,
            evidence,
        };
    }

    // 5. Transitive JAR bytecode reachability:
    // Check if any direct/classpath JAR method invokes a class/method inside the vulnerable
    // package AND first-party code invokes that JAR bridge method.
    if let Some(jar_outcome) = evaluate_transitive_jar_reachability(
        &package_prefixes,
        &trigger_calls,
        call_graph,
        jar_bridges,
        vuln_jar_path,
    ) {
        return jar_outcome;
    }

    if import_evidence.is_empty() {
        EvaluationOutcome {
            status: ReachabilityStatus::TransitiveOnly,
            entry_point_reachable: false,
            call_chain: Vec::new(),
            evidence: Vec::new(),
        }
    } else {
        EvaluationOutcome {
            status: ReachabilityStatus::Imported,
            entry_point_reachable: false,
            call_chain: Vec::new(),
            evidence: import_evidence,
        }
    }
}

fn evaluate_transitive_jar_reachability(
    vuln_packages: &[String],
    trigger_calls: &[String],
    call_graph: &WorkspaceCallGraph,
    jar_bridges: &[IndexedJarBridge],
    vuln_jar_path: Option<&PathBuf>,
) -> Option<EvaluationOutcome> {
    if jar_bridges.is_empty() || vuln_packages.is_empty() {
        return None;
    }

    // Collect JAR methods that directly call into the vulnerable library's packages/triggers.
    let mut bridge_edges: Vec<(&PathBuf, &JarCallEdge)> = Vec::new();
    for bridge in jar_bridges {
        if vuln_jar_path.is_some_and(|vp| vp == &bridge.jar_path) {
            continue;
        }
        for edge in &bridge.call_edges {
            // Skip internal edges originating inside the vulnerable library itself.
            if vuln_packages
                .iter()
                .any(|p| edge.caller_class_fqn.starts_with(p.as_str()))
            {
                continue;
            }
            let callee_in_vuln_pkg = vuln_packages
                .iter()
                .any(|p| edge.callee_class_fqn.starts_with(p.as_str()));
            if !callee_in_vuln_pkg {
                continue;
            }
            // If trigger calls are specified, prefer matching trigger method names when possible.
            let method_matches = trigger_calls.is_empty()
                || edge.callee_method == "<init>"
                || trigger_calls.iter().any(|tc| {
                    let clean = tc.trim_start_matches('.').trim_end_matches('(');
                    let meth = clean.rsplit('.').next().unwrap_or(clean);
                    edge.callee_method == meth || edge.callee_class_fqn.ends_with(clean)
                });
            if method_matches {
                bridge_edges.push((&bridge.jar_path, edge));
            }
        }
    }

    if bridge_edges.is_empty() {
        return None;
    }

    // Check if first-party source imports/references the bridge class and invokes the bridge method.
    for (jar_path, edge) in bridge_edges {
        let bridge_pkg = edge
            .caller_class_fqn
            .rsplit_once('.')
            .map_or("", |(p, _)| p);
        let call_needle = if edge.caller_method == "<init>" {
            format!("{}(", edge.caller_class_simple)
        } else {
            format!("{}(", edge.caller_method)
        };

        for (file_idx, file) in call_graph.files.iter().enumerate() {
            let references_bridge_class = file.imports.iter().any(|(_, imp)| {
                imp == &edge.caller_class_fqn
                    || (!bridge_pkg.is_empty() && imp.starts_with(bridge_pkg))
            }) || file.lines.iter().any(|l| {
                contains_identifier(l, &edge.caller_class_simple)
                    || l.contains(&edge.caller_class_fqn)
            });

            if !references_bridge_class {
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
                if trimmed.contains(&call_needle) {
                    let line_no = (idx + 1) as u32;
                    let call_ev = ReachabilityEvidence {
                        file: file.path.clone(),
                        line: line_no,
                        matched_symbol: format!(
                            "{}.{} -> {}.{}",
                            edge.caller_class_simple,
                            edge.caller_method,
                            edge.callee_class_fqn,
                            edge.callee_method
                        ),
                        code_snippet: trimmed.to_string(),
                    };
                    let jar_step = ReachabilityEvidence {
                        file: jar_path.clone(),
                        line: 1,
                        matched_symbol: format!(
                            "{}.{}() [JAR bytecode]",
                            edge.callee_class_fqn, edge.callee_method
                        ),
                        code_snippet: format!(
                            "{}.{} invokes {}.{}",
                            edge.caller_class_fqn,
                            edge.caller_method,
                            edge.callee_class_fqn,
                            edge.callee_method
                        ),
                    };

                    let enclosing = find_enclosing_method(call_graph, file_idx, line_no);
                    let (entry_reachable, mut chain) = if let Some(mid) = enclosing {
                        trace_call_chain_to_sink(call_graph, mid, &call_ev)
                    } else {
                        (false, vec![call_ev.clone()])
                    };
                    chain.push(jar_step);

                    return Some(EvaluationOutcome {
                        status: ReachabilityStatus::Reachable,
                        entry_point_reachable: entry_reachable,
                        call_chain: chain,
                        evidence: vec![call_ev],
                    });
                }
            }
        }
    }

    None
}

/// Reverse BFS from `sink_method_id` up through callers to find an entry point (or deepest caller),
/// returning `(entry_point_reachable, ordered_chain_from_caller_to_sink)`.
fn trace_call_chain_to_sink(
    call_graph: &WorkspaceCallGraph,
    sink_method_id: usize,
    sink_ev: &ReachabilityEvidence,
) -> (bool, Vec<ReachabilityEvidence>) {
    const MAX_HOPS: usize = 8;

    let sink_method = &call_graph.methods[sink_method_id];
    if sink_method.is_entry_point {
        let entry_ev = ReachabilityEvidence {
            file: call_graph.files[sink_method.file_idx].path.clone(),
            line: sink_method.start_line,
            matched_symbol: format!(
                "{}.{} [entry point]",
                sink_method.class_name, sink_method.method_name
            ),
            code_snippet: sink_method.header_snippet.clone(),
        };
        return (true, vec![entry_ev, sink_ev.clone()]);
    }

    // BFS state: (current_method_id, path of (caller_id, call_line, call_snippet) from sink backwards)
    let mut visited: HashSet<usize> = HashSet::new();
    visited.insert(sink_method_id);
    let mut queue: VecDeque<(usize, Vec<(usize, u32, String)>)> = VecDeque::new();
    queue.push_back((sink_method_id, Vec::new()));

    let mut best_entry_path: Option<(usize, Vec<(usize, u32, String)>)> = None;
    let mut deepest_path: Vec<(usize, u32, String)> = Vec::new();

    while let Some((cur_id, rev_path)) = queue.pop_front() {
        if rev_path.len() > deepest_path.len() {
            deepest_path.clone_from(&rev_path);
        }
        if rev_path.len() >= MAX_HOPS {
            continue;
        }
        let cur_method = &call_graph.methods[cur_id];
        let Some(callers) = call_graph.callers_by_name.get(&cur_method.method_name) else {
            continue;
        };

        for (caller_id, call_line, call_snippet) in callers {
            if !visited.insert(*caller_id) {
                continue;
            }
            let mut next_path = rev_path.clone();
            next_path.push((*caller_id, *call_line, call_snippet.clone()));

            if call_graph.methods[*caller_id].is_entry_point {
                best_entry_path = Some((*caller_id, next_path));
                break;
            }
            queue.push_back((*caller_id, next_path));
        }

        if best_entry_path.is_some() {
            break;
        }
    }

    let (entry_reachable, chosen_path) = if let Some((_entry_id, p)) = best_entry_path {
        (true, p)
    } else {
        (false, deepest_path)
    };

    let mut chain = Vec::new();
    if let Some(&(top_caller_id, _, _)) = chosen_path.last() {
        let top = &call_graph.methods[top_caller_id];
        let tag = if top.is_entry_point {
            " [entry point]"
        } else {
            ""
        };
        chain.push(ReachabilityEvidence {
            file: call_graph.files[top.file_idx].path.clone(),
            line: top.start_line,
            matched_symbol: format!("{}.{}{tag}", top.class_name, top.method_name),
            code_snippet: top.header_snippet.clone(),
        });
    }

    for &(caller_id, call_line, ref call_snippet) in chosen_path.iter().rev() {
        let caller = &call_graph.methods[caller_id];
        chain.push(ReachabilityEvidence {
            file: call_graph.files[caller.file_idx].path.clone(),
            line: call_line,
            matched_symbol: format!("{}.{} calls helper", caller.class_name, caller.method_name),
            code_snippet: call_snippet.clone(),
        });
    }

    chain.push(sink_ev.clone());
    (entry_reachable, chain)
}

fn find_enclosing_method(
    call_graph: &WorkspaceCallGraph,
    file_idx: usize,
    line_no: u32,
) -> Option<usize> {
    call_graph.files[file_idx]
        .method_ids
        .iter()
        .copied()
        .find(|&mid| {
            let m = &call_graph.methods[mid];
            line_no >= m.start_line && line_no <= m.end_line
        })
}

fn apply_reachability_to_finding(
    finding: &mut Finding,
    outcome: &EvaluationOutcome,
    cve: Option<&str>,
) {
    let cve_tag = cve.unwrap_or("dependency");
    let badge = outcome.status.badge();

    match outcome.status {
        ReachabilityStatus::Reachable => {
            finding.confidence = if outcome.entry_point_reachable {
                0.98
            } else {
                0.95
            };
            finding.rule_id = Some(format!("reachable-cve:{cve_tag}"));
            if let Some(first) = outcome.evidence.first() {
                let file_name = first
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("source");
                if !finding.message.starts_with('[') {
                    let entry_note = if outcome.entry_point_reachable {
                        " (reachable from entry point)"
                    } else {
                        ""
                    };
                    finding.message = format!(
                        "[{badge}] {} — called at {file_name}:{} (`{}`){entry_note}",
                        finding.message, first.line, first.matched_symbol
                    );
                }
            }

            let flow_steps: &[ReachabilityEvidence] = if outcome.call_chain.is_empty() {
                &outcome.evidence
            } else {
                &outcome.call_chain
            };
            for ev in flow_steps.iter().take(8) {
                finding.dataflow.push(FlowStep {
                    location: Location {
                        file: ev.file.clone(),
                        line: ev.line,
                        column: 1,
                        end_line: ev.line,
                        end_column: (ev.code_snippet.len() as u32).saturating_add(1),
                    },
                    description: format!("Call-graph step: `{}`", ev.matched_symbol),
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
                    outcome.evidence.len()
                );
            }
            for ev in outcome.evidence.iter().take(3) {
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
                    "[{badge}] {} — no direct imports, calls, or JAR bridges found in first-party Java/Kotlin sources",
                    finding.message
                );
            }
        }
    }
}

fn build_workspace_call_graph(raw_sources: Vec<(PathBuf, String)>) -> WorkspaceCallGraph {
    let mut files = Vec::with_capacity(raw_sources.len());
    let mut methods = Vec::new();

    for (file_idx, (path, content)) in raw_sources.into_iter().enumerate() {
        let is_kotlin = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("kt"));
        let mut imports = Vec::new();
        let lines: Vec<String> = content.lines().map(ToString::to_string).collect();

        for (idx, line) in lines.iter().enumerate() {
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
        }

        let extracted = extract_methods_from_source(file_idx, &path, &lines, is_kotlin);
        let mut method_ids = Vec::with_capacity(extracted.len());
        for mut m in extracted {
            let id = methods.len();
            m.id = id;
            method_ids.push(id);
            methods.push(m);
        }

        files.push(IndexedSourceFile {
            path,
            imports,
            lines,
            method_ids,
        });
    }

    let mut callers_by_name: HashMap<String, Vec<(usize, u32, String)>> = HashMap::new();
    for method in &methods {
        for (callee_name, call_line, snippet) in &method.callees {
            callers_by_name
                .entry(callee_name.clone())
                .or_default()
                .push((method.id, *call_line, snippet.clone()));
        }
    }

    WorkspaceCallGraph {
        files,
        methods,
        callers_by_name,
    }
}

fn extract_methods_from_source(
    file_idx: usize,
    path: &Path,
    lines: &[String],
    is_kotlin: bool,
) -> Vec<IndexedMethod> {
    let default_class = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();

    let mut current_class = default_class;
    let mut class_is_controller = false;
    let mut pending_entry_annotation = false;
    let mut methods = Vec::new();

    let mut idx = 0usize;
    while idx < lines.len() {
        let trimmed = lines[idx].trim();

        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            idx += 1;
            continue;
        }

        // Detect class / object / interface declarations.
        if let Some(cls) = parse_class_name(trimmed) {
            current_class = cls;
            class_is_controller = pending_entry_annotation;
            pending_entry_annotation = false;
            idx += 1;
            continue;
        }

        if is_entry_point_annotation(trimmed) {
            pending_entry_annotation = true;
            idx += 1;
            continue;
        }

        if let Some(method_name) = parse_method_declaration_name(trimmed, is_kotlin) {
            let start_line = (idx + 1) as u32;
            let mut is_entry = pending_entry_annotation
                || is_entry_point_method_name(&method_name, trimmed)
                || (class_is_controller && trimmed.contains("public "));
            pending_entry_annotation = false;

            // Track brace span to collect outgoing calls inside the method body.
            let mut depth: i32 = 0;
            let mut saw_open = false;
            let mut end_idx = idx;
            let mut callees: Vec<(String, u32, String)> = Vec::new();
            let mut seen_callees: HashSet<String> = HashSet::new();

            for (scan_idx, scan_line) in lines.iter().enumerate().skip(idx) {
                let s_trim = scan_line.trim();
                for ch in scan_line.chars() {
                    if ch == '{' {
                        depth += 1;
                        saw_open = true;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if scan_idx > idx
                    && !s_trim.starts_with("//")
                    && !s_trim.starts_with('*')
                    && !s_trim.starts_with("import ")
                {
                    if is_kotlin && is_ktor_route_handler(s_trim) {
                        is_entry = true;
                    }
                    for callee in extract_call_names_in_line(s_trim) {
                        if callee != method_name && seen_callees.insert(callee.clone()) {
                            callees.push((callee, (scan_idx + 1) as u32, s_trim.to_string()));
                        }
                    }
                }
                end_idx = scan_idx;
                if saw_open && depth <= 0 {
                    break;
                }
                // Single-expression Kotlin `fun foo() = bar()` without braces.
                if is_kotlin && !saw_open && scan_idx == idx && s_trim.contains('=') {
                    if let Some((_, rhs)) = s_trim.split_once('=') {
                        for callee in extract_call_names_in_line(rhs) {
                            if callee != method_name && seen_callees.insert(callee.clone()) {
                                callees.push((callee, (scan_idx + 1) as u32, s_trim.to_string()));
                            }
                        }
                    }
                    break;
                }
                if !saw_open && s_trim.ends_with(';') {
                    break;
                }
            }

            methods.push(IndexedMethod {
                id: 0,
                file_idx,
                class_name: current_class.clone(),
                method_name,
                start_line,
                end_line: (end_idx + 1) as u32,
                is_entry_point: is_entry,
                header_snippet: trimmed.to_string(),
                callees,
            });
            idx = end_idx + 1;
            continue;
        }

        // Ktor routing block (`get("/...") { ... }`, `post("/...") { ... }`) acts as an entry point.
        if is_kotlin && is_ktor_route_handler(trimmed) {
            let start_line = (idx + 1) as u32;
            let mut depth: i32 = 0;
            let mut saw_open = false;
            let mut end_idx = idx;
            let mut callees = Vec::new();
            let mut seen_callees = HashSet::new();

            for (scan_idx, scan_line) in lines.iter().enumerate().skip(idx) {
                let s_trim = scan_line.trim();
                for ch in scan_line.chars() {
                    if ch == '{' {
                        depth += 1;
                        saw_open = true;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if scan_idx > idx && !s_trim.starts_with("//") {
                    for callee in extract_call_names_in_line(s_trim) {
                        if seen_callees.insert(callee.clone()) {
                            callees.push((callee, (scan_idx + 1) as u32, s_trim.to_string()));
                        }
                    }
                }
                end_idx = scan_idx;
                if saw_open && depth <= 0 {
                    break;
                }
            }

            methods.push(IndexedMethod {
                id: 0,
                file_idx,
                class_name: current_class.clone(),
                method_name: format!("ktor_route_L{start_line}"),
                start_line,
                end_line: (end_idx + 1) as u32,
                is_entry_point: true,
                header_snippet: trimmed.to_string(),
                callees,
            });
            idx = end_idx + 1;
            continue;
        }

        if !trimmed.starts_with('@') {
            pending_entry_annotation = false;
        }
        idx += 1;
    }

    methods
}

fn parse_class_name(trimmed: &str) -> Option<String> {
    for kw in ["class ", "interface ", "object ", "record "] {
        if let Some(pos) = trimmed.find(kw) {
            let before = &trimmed[..pos];
            if !before.is_empty()
                && !before.ends_with(' ')
                && !before.ends_with('\t')
                && !before.ends_with(')')
            {
                continue;
            }
            let rest = &trimmed[pos + kw.len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn parse_method_declaration_name(trimmed: &str, is_kotlin: bool) -> Option<String> {
    if trimmed.starts_with("if ")
        || trimmed.starts_with("if(")
        || trimmed.starts_with("for ")
        || trimmed.starts_with("for(")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("while(")
        || trimmed.starts_with("switch ")
        || trimmed.starts_with("catch ")
        || trimmed.starts_with("return ")
        || trimmed.starts_with("throw ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("package ")
    {
        return None;
    }

    if is_kotlin {
        let fun_pos = trimmed.find("fun ")?;
        let after_fun = trimmed[fun_pos + 4..].trim_start();
        // Skip optional generic `<T> ` before function name.
        let after_generics = if after_fun.starts_with('<') {
            after_fun
                .find('>')
                .map_or(after_fun, |end| after_fun[end + 1..].trim_start())
        } else {
            after_fun
        };
        let open_paren = after_generics.find('(')?;
        let raw_name = after_generics[..open_paren].trim();
        let name = raw_name.rsplit('.').next().unwrap_or(raw_name).trim();
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(name.to_string());
        }
        return None;
    }

    // Java method declaration heuristic: has `(` and `{` (or ends with `)`) and does not look like
    // a statement call (`foo.bar(...)`, `new Foo(...)`, assignment `x = ...`).
    if !trimmed.contains('(') || trimmed.contains('=') || trimmed.ends_with(';') {
        return None;
    }
    let open_paren = trimmed.find('(')?;
    let prefix = trimmed[..open_paren].trim();
    if prefix.contains('.') || prefix.starts_with("new ") {
        return None;
    }
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    let name = *tokens.last()?;
    if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
    {
        return Some(name.to_string());
    }
    None
}

fn is_entry_point_annotation(trimmed: &str) -> bool {
    const ENTRY_ANNOTATIONS: &[&str] = &[
        "@RequestMapping",
        "@GetMapping",
        "@PostMapping",
        "@PutMapping",
        "@DeleteMapping",
        "@PatchMapping",
        "@RestController",
        "@Controller",
        "@Path",
        "@GET",
        "@POST",
        "@PUT",
        "@DELETE",
        "@WebServlet",
        "@KafkaListener",
        "@RabbitListener",
        "@JmsListener",
        "@Scheduled",
        "@MessageMapping",
    ];
    ENTRY_ANNOTATIONS.iter().any(|ann| trimmed.starts_with(ann))
}

fn is_entry_point_method_name(name: &str, header: &str) -> bool {
    matches!(
        name,
        "main" | "doGet" | "doPost" | "doPut" | "doDelete" | "service" | "handleRequest"
    ) || header.contains("HttpServletRequest")
}

fn is_ktor_route_handler(trimmed: &str) -> bool {
    for kw in ["get(", "post(", "put(", "delete(", "patch(", "route("] {
        if trimmed.starts_with(kw) && trimmed.contains('{') {
            return true;
        }
    }
    false
}

fn extract_call_names_in_line(line: &str) -> Vec<String> {
    let mut names = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' && i > 0 {
            let mut start = i;
            while start > 0
                && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
            {
                start -= 1;
            }
            if start < i {
                let ident = &line[start..i];
                if !matches!(
                    ident,
                    "if" | "for"
                        | "while"
                        | "switch"
                        | "catch"
                        | "return"
                        | "new"
                        | "super"
                        | "this"
                        | "when"
                        | "synchronized"
                ) {
                    names.push(ident.to_string());
                }
            }
        }
        i += 1;
    }
    names
}

fn find_generic_package_call(
    trimmed: &str,
    matched_imports: &[(u32, String)],
    package_prefixes: &[String],
) -> Option<String> {
    for (_, imp) in matched_imports {
        if let Some(simple) = imp.rsplit('.').next() {
            if simple != "*"
                && !simple.is_empty()
                && (trimmed.contains(&format!("{simple}("))
                    || trimmed.contains(&format!("{simple}.")))
            {
                return Some(simple.to_string());
            }
        }
    }
    for prefix in package_prefixes {
        if trimmed.contains(prefix.as_str()) && trimmed.contains('(') {
            return Some(prefix.clone());
        }
    }
    None
}

fn extract_deps_from_build_file(
    path: &Path,
    file_name: &str,
    content: &str,
) -> Vec<ResolvedDependency> {
    if file_name == "gradle.lockfile" {
        return parse_gradle_lockfile(path, content);
    }
    if file_name == "pom.xml" {
        return extract_maven_pom_deps(path, content);
    }
    if file_name.starts_with("build.gradle") {
        return extract_gradle_script_deps(path, content);
    }
    Vec::new()
}

fn extract_gradle_script_deps(path: &Path, content: &str) -> Vec<ResolvedDependency> {
    let mut deps = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        if !(trimmed.contains("implementation")
            || trimmed.contains("compile")
            || trimmed.contains("api")
            || trimmed.contains("runtimeOnly"))
        {
            continue;
        }
        let quoted =
            extract_quoted_segment(trimmed, '"').or_else(|| extract_quoted_segment(trimmed, '\''));
        if let Some(raw) = quoted {
            let parts: Vec<&str> = raw.split(':').collect();
            if parts.len() == 3 {
                let g = parts[0].trim();
                let a = parts[1].trim();
                let v = parts[2].trim();
                if !g.is_empty() && !a.is_empty() && !v.is_empty() {
                    deps.push(ResolvedDependency {
                        group_id: g.to_string(),
                        artifact_id: a.to_string(),
                        version: v.to_string(),
                        build_file: path.to_path_buf(),
                        jar_path: None,
                        is_transitive: false,
                        dependency_path: vec![format!("{g}:{a}:{v}")],
                    });
                }
            }
        }
    }
    deps
}

fn extract_quoted_segment(line: &str, quote: char) -> Option<&str> {
    let start = line.find(quote)?;
    let end = line.rfind(quote)?;
    if start < end {
        Some(&line[start + 1..end])
    } else {
        None
    }
}

fn extract_maven_pom_deps(path: &Path, content: &str) -> Vec<ResolvedDependency> {
    let mut deps = Vec::new();
    let mut properties: HashMap<String, String> = HashMap::new();

    if let Some(props_start) = content.find("<properties>") {
        if let Some(props_end) = content[props_start..].find("</properties>") {
            let props_section = &content[props_start + 12..props_start + props_end];
            let mut rem = props_section;
            while let Some(tag_start) = rem.find('<') {
                if rem[tag_start..].starts_with("</") || rem[tag_start..].starts_with("<!") {
                    rem = &rem[tag_start + 1..];
                    continue;
                }
                if let Some(tag_end) = rem[tag_start..].find('>') {
                    let tag_name = &rem[tag_start + 1..tag_start + tag_end];
                    if tag_name.contains(' ') || tag_name.ends_with('/') {
                        rem = &rem[tag_start + tag_end + 1..];
                        continue;
                    }
                    let close_tag = format!("</{tag_name}>");
                    let after_open = &rem[tag_start + tag_end + 1..];
                    if let Some(close_pos) = after_open.find(&close_tag) {
                        let val = after_open[..close_pos].trim();
                        if !val.is_empty() && !val.contains('<') {
                            properties.insert(tag_name.to_string(), val.to_string());
                        }
                        rem = &after_open[close_pos + close_tag.len()..];
                    } else {
                        rem = &rem[tag_start + 1..];
                    }
                } else {
                    break;
                }
            }
        }
    }

    let mut rem = content;
    while let Some(dep_start) = rem.find("<dependency>") {
        if let Some(dep_end) = rem[dep_start..].find("</dependency>") {
            let block = &rem[dep_start..dep_start + dep_end];
            if let (Some(g), Some(a), Some(v)) = (
                extract_xml_tag(block, "groupId"),
                extract_xml_tag(block, "artifactId"),
                extract_xml_tag(block, "version"),
            ) {
                let resolved_v = if v.starts_with("${") && v.ends_with('}') {
                    let prop_name = &v[2..v.len() - 1];
                    properties.get(prop_name).cloned().unwrap_or(v)
                } else {
                    v
                };
                deps.push(ResolvedDependency {
                    group_id: g.clone(),
                    artifact_id: a.clone(),
                    version: resolved_v.clone(),
                    build_file: path.to_path_buf(),
                    jar_path: None,
                    is_transitive: false,
                    dependency_path: vec![format!("{g}:{a}:{resolved_v}")],
                });
            }
            rem = &rem[dep_start + dep_end..];
        } else {
            break;
        }
    }
    deps
}

fn extract_xml_tag(content: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = content.find(&open)? + open.len();
    let end = content[start..].find(&close)?;
    Some(content[start..start + end].trim().to_string())
}

fn deduplicate_resolved_dependencies(deps: Vec<ResolvedDependency>) -> Vec<ResolvedDependency> {
    let mut map: HashMap<(String, String, String), ResolvedDependency> = HashMap::new();
    for dep in deps {
        let key = (
            dep.group_id.clone(),
            dep.artifact_id.clone(),
            dep.version.clone(),
        );
        match map.get_mut(&key) {
            Some(existing) => {
                if existing.jar_path.is_none() && dep.jar_path.is_some() {
                    existing.jar_path = dep.jar_path;
                }
                if existing.is_transitive && !dep.is_transitive {
                    existing.is_transitive = false;
                    existing.build_file = dep.build_file;
                }
                if dep.dependency_path.len() > existing.dependency_path.len() {
                    existing.dependency_path = dep.dependency_path;
                }
            }
            None => {
                map.insert(key, dep);
            }
        }
    }
    let mut out: Vec<ResolvedDependency> = map.into_values().collect();
    out.sort_by(|a, b| {
        (&a.group_id, &a.artifact_id, &a.version).cmp(&(&b.group_id, &b.artifact_id, &b.version))
    });
    out
}

fn parse_coordinate_prefix(coord: &str) -> (String, String) {
    let mut parts = coord.split(':');
    let group = parts.next().unwrap_or("").trim().to_string();
    let artifact = parts.next().unwrap_or("").trim().to_string();
    (group, artifact)
}

fn extract_advisory_id(message: &str) -> Option<String> {
    for prefix in ["CVE-", "GHSA-"] {
        if let Some(idx) = message.find(prefix) {
            let rest = &message[idx..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn contains_identifier(line: &str, ident: &str) -> bool {
    let mut search = line;
    while let Some(pos) = search.find(ident) {
        let before_ok = pos == 0
            || (!search.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && search.as_bytes()[pos - 1] != b'_');
        let after_idx = pos + ident.len();
        let after_ok = after_idx >= search.len()
            || (!search.as_bytes()[after_idx].is_ascii_alphanumeric()
                && search.as_bytes()[after_idx] != b'_');
        if before_ok && after_ok {
            return true;
        }
        search = &search[after_idx..];
    }
    false
}

fn is_build_file(file_name: &str) -> bool {
    file_name == "pom.xml"
        || file_name == "build.gradle"
        || file_name == "build.gradle.kts"
        || file_name == "gradle.lockfile"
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
