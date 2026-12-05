// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Integration tests for Reachable-CVE analysis, compiler-safe auto-remediation,
//! and SARIF 2.1.0 report generation across Java and Kotlin workspaces.

use hyperion_security::{
    analyze_workspace_cve_reachability, apply_fixes, build_sarif_value, plan_fixes,
    ReachabilityStatus, ScanConfig, SecurityScanner, VulnType,
};
use tempfile::TempDir;

#[test]
fn classifies_reachable_imported_and_transitive_cves_across_java_and_kotlin() {
    let dir = TempDir::new().expect("tempdir");

    // Maven POM with 3 known vulnerable dependencies:
    // 1. commons-text 1.9 (CVE-2022-42889) -> REACHABLE (called in Java)
    // 2. jackson-databind 2.9.10 (CVE-2020-25649) -> REACHABLE (called in Kotlin)
    // 3. log4j-core 2.14.1 (CVE-2021-44228) -> IMPORTED ONLY (imported, never called)
    // 4. xstream 1.4.17 (CVE-2021-39139) -> TRANSITIVE-ONLY (never referenced in source)
    let pom = r#"
<project>
  <dependencies>
    <dependency>
      <groupId>org.apache.commons</groupId>
      <artifactId>commons-text</artifactId>
      <version>1.9</version>
    </dependency>
    <dependency>
      <groupId>com.fasterxml.jackson.core</groupId>
      <artifactId>jackson-databind</artifactId>
      <version>2.9.10</version>
    </dependency>
    <dependency>
      <groupId>org.apache.logging.log4j</groupId>
      <artifactId>log4j-core</artifactId>
      <version>2.14.1</version>
    </dependency>
    <dependency>
      <groupId>com.thoughtworks.xstream</groupId>
      <artifactId>xstream</artifactId>
      <version>1.4.17</version>
    </dependency>
  </dependencies>
</project>
"#;
    std::fs::write(dir.path().join("pom.xml"), pom).expect("write pom");

    let src_dir = dir.path().join("src/main");
    std::fs::create_dir_all(src_dir.join("java/com/example")).expect("mkdir java");
    std::fs::create_dir_all(src_dir.join("kotlin/com/example")).expect("mkdir kotlin");

    // Java file directly invoking StringSubstitutor.createInterpolator()
    let java_file = src_dir.join("java/com/example/TemplateRenderer.java");
    std::fs::write(
        &java_file,
        r#"
package com.example;

import org.apache.commons.text.StringSubstitutor;
import org.apache.logging.log4j.Marker;

public class TemplateRenderer {
    public String render(String input) {
        StringSubstitutor sub = StringSubstitutor.createInterpolator();
        return sub.replace(input);
    }
}
"#,
    )
    .expect("write java");

    // Kotlin file directly invoking ObjectMapper.enableDefaultTyping() + readValue()
    let kt_file = src_dir.join("kotlin/com/example/JsonLoader.kt");
    std::fs::write(
        &kt_file,
        r#"
package com.example

import com.fasterxml.jackson.databind.ObjectMapper

class JsonLoader {
    fun decode(payload: String): Any {
        val mapper = ObjectMapper()
        mapper.enableDefaultTyping()
        return mapper.readValue(payload, Any::class.java)
    }
}
"#,
    )
    .expect("write kotlin");

    let mut findings = Vec::new();
    let report = analyze_workspace_cve_reachability(dir.path(), &mut findings);

    assert_eq!(report.files_inspected, 2);
    assert_eq!(report.build_files_scanned, 1);
    assert_eq!(
        report.reachable_count, 2,
        "Expected commons-text (Java) and jackson-databind (Kotlin) to be Reachable: {report:#?}"
    );
    assert_eq!(
        report.imported_count, 1,
        "Expected log4j-core to be Imported only: {report:#?}"
    );
    assert_eq!(
        report.transitive_only_count, 1,
        "Expected xstream to be TransitiveOnly: {report:#?}"
    );

    let find_status = |artifact: &str| {
        report
            .entries
            .iter()
            .find(|e| e.coordinate.contains(artifact))
            .map(|e| e.status)
    };
    assert_eq!(
        find_status("commons-text"),
        Some(ReachabilityStatus::Reachable)
    );
    assert_eq!(
        find_status("jackson-databind"),
        Some(ReachabilityStatus::Reachable)
    );
    assert_eq!(
        find_status("log4j-core"),
        Some(ReachabilityStatus::Imported)
    );
    assert_eq!(
        find_status("xstream"),
        Some(ReachabilityStatus::TransitiveOnly)
    );

    // Verify findings were enriched with call-site dataflow steps and confidence tiers.
    let commons_finding = findings
        .iter()
        .find(|f| f.code_snippet.contains("commons-text"))
        .expect("commons-text finding");
    assert!(commons_finding.message.contains("[REACHABLE CVE]"));
    assert!(commons_finding.confidence >= 0.9);
    assert!(
        !commons_finding.dataflow.is_empty(),
        "Reachable CVE should attach concrete call-site evidence in dataflow"
    );

    let xstream_finding = findings
        .iter()
        .find(|f| f.code_snippet.contains("xstream"))
        .expect("xstream finding");
    assert!(xstream_finding
        .message
        .contains("[TRANSITIVE-ONLY / UNREACHABLE]"));
    assert!(xstream_finding.confidence <= 0.4);
}

#[test]
fn autofix_remediates_java_and_kotlin_crypto_tls_cookie_and_random_safely() {
    let dir = TempDir::new().expect("tempdir");

    let java_path = dir.path().join("CryptoAndCookie.java");
    std::fs::write(
        &java_path,
        r#"
import javax.crypto.Cipher;
import java.security.MessageDigest;
import javax.net.ssl.SSLContext;
import javax.servlet.http.Cookie;
import java.util.Random;

public class CryptoAndCookie {
    public void configure() throws Exception {
        Cipher c = Cipher.getInstance("AES/ECB/PKCS5Padding");
        MessageDigest md = MessageDigest.getInstance("MD5");
        SSLContext ssl = SSLContext.getInstance("TLSv1");
        Cookie cookie = new Cookie("sid", "abc");
        cookie.setSecure(false);
        cookie.setHttpOnly(false);
    }
}
"#,
    )
    .expect("write java");

    let kt_path = dir.path().join("KotlinCrypto.kt");
    std::fs::write(
        &kt_path,
        r#"
import javax.crypto.Cipher
import java.security.MessageDigest
import javax.net.ssl.SSLContext
import javax.servlet.http.Cookie
import java.util.Random

class KotlinCrypto {
    val sessionToken = Random().nextLong()

    fun configure(cookie: Cookie) {
        val c = Cipher.getInstance("AES/ECB/PKCS5Padding")
        val md = MessageDigest.getInstance("SHA-1")
        val ssl = SSLContext.getInstance("SSLv3")
        cookie.isHttpOnly = false
        cookie.secure = false
    }
}
"#,
    )
    .expect("write kotlin");

    let scanner = SecurityScanner::new(ScanConfig::default());
    let (findings, _) = scanner.scan_directory_with_stats(dir.path());
    assert!(
        findings.len() >= 8,
        "Expected crypto/TLS/cookie/random findings before autofix, got {}",
        findings.len()
    );

    let mut plan = plan_fixes(&findings);
    assert!(
        plan.fixes.len() >= 8,
        "Expected deterministic planned fixes across Java and Kotlin, got {:#?}",
        plan.fixes
    );

    let summary = apply_fixes(&mut plan).expect("apply fixes");
    assert_eq!(summary.files_modified, 2);
    assert_eq!(summary.fixes_skipped, 0);
    assert!(summary.fixes_applied >= 8);

    let updated_java = std::fs::read_to_string(&java_path).expect("read java");
    assert!(updated_java.contains("\"AES/GCM/NoPadding\""));
    assert!(updated_java.contains("\"SHA-256\""));
    assert!(updated_java.contains("\"TLSv1.3\""));
    assert!(updated_java.contains(".setSecure(true)"));
    assert!(updated_java.contains(".setHttpOnly(true)"));

    let updated_kt = std::fs::read_to_string(&kt_path).expect("read kotlin");
    assert!(updated_kt.contains("java.security.SecureRandom()"));
    assert!(updated_kt.contains("\"AES/GCM/NoPadding\""));
    assert!(updated_kt.contains("\"SHA-256\""));
    assert!(updated_kt.contains("\"TLSv1.3\""));
    assert!(updated_kt.contains("cookie.isHttpOnly = true"));
    assert!(updated_kt.contains("cookie.secure = true"));

    // Re-scan after autofix: all remediated vulnerability categories must now be clean!
    let (after_findings, _) = scanner.scan_directory_with_stats(dir.path());
    let remaining: Vec<_> = after_findings
        .iter()
        .filter(|f| {
            matches!(
                f.vuln_type,
                VulnType::WeakEncryptionMode
                    | VulnType::WeakHashAlgorithm
                    | VulnType::InsecureTls
                    | VulnType::InsecureCookie
                    | VulnType::InsecureRandom
            )
        })
        .collect();
    assert!(
        remaining.is_empty(),
        "Expected zero remaining remediated findings after autofix, got: {remaining:#?}"
    );
}

#[test]
fn sarif_report_includes_rules_cwe_tags_and_code_flows() {
    let dir = TempDir::new().expect("tempdir");
    let kt_path = dir.path().join("SqlController.kt");
    let source = r#"
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement

class SqlController {
    @GetMapping("/user")
    fun getUser(@RequestParam id: String, stmt: Statement) {
        val sql = "SELECT * FROM users WHERE id = '$id'"
        stmt.executeQuery(sql)
    }
}
"#;
    std::fs::write(&kt_path, source).expect("write kt");

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(source, &kt_path);
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "Expected SQLi finding"
    );

    let sarif = build_sarif_value(&findings, "hyperion-lsp");
    assert_eq!(sarif["version"], "2.1.0");
    assert_eq!(sarif["runs"][0]["tool"]["driver"]["name"], "hyperion-lsp");

    let rules = sarif["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .expect("sarif rules array");
    assert!(!rules.is_empty());

    let results = sarif["runs"][0]["results"]
        .as_array()
        .expect("sarif results array");
    let sqli_result = results
        .iter()
        .find(|r| r["properties"]["cwe"] == "CWE-89")
        .expect("CWE-89 SARIF result");
    let code_flows = sqli_result["codeFlows"]
        .as_array()
        .expect("SARIF codeFlows for taint trace");
    assert!(!code_flows.is_empty());
    let thread_locs = code_flows[0]["threadFlows"][0]["locations"]
        .as_array()
        .expect("threadFlow locations");
    assert!(
        thread_locs.len() >= 2,
        "Expected multi-step taint path in SARIF codeFlows, got {thread_locs:#?}"
    );
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Write a minimal valid stored-mode ZIP/JAR archive from `(entry_name, bytes)` pairs.
fn write_stored_jar(path: &std::path::Path, entries: &[(&str, &[u8])]) {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, data) in entries {
        let local_offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;

        // Local file header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // store
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central_dir.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central_dir);

    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir jar parent");
    }
    std::fs::write(path, out).expect("write jar");
}

fn compile_java_to_jar(jar_path: &std::path::Path, sources: &[(&str, &str)]) {
    use hyperion_bytecode::java_producer::JavaBytecodeProducer;
    use hyperion_bytecode::producer::{BytecodeProducer, CompilationContext};

    let mut compiled: Vec<(String, Vec<u8>)> = Vec::new();
    for &(file_name, source) in sources {
        let producer = JavaBytecodeProducer::new();
        let ctx = CompilationContext::default();
        let _ = producer
            .compile(source, file_name, &ctx)
            .expect("compile java class for jar");
        for (class_name, bytes) in producer.produce_all_classes().expect("produce classes") {
            let entry_name = format!("{}.class", class_name.replace('.', "/"));
            compiled.push((entry_name, bytes));
        }
    }
    let refs: Vec<(&str, &[u8])> = compiled
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    write_stored_jar(jar_path, &refs);
}

#[test]
fn traces_multi_hop_call_graph_from_http_entry_point_to_vulnerable_api() {
    let dir = TempDir::new().expect("tempdir");

    std::fs::write(
        dir.path().join("pom.xml"),
        r#"
<project>
  <dependencies>
    <dependency>
      <groupId>org.yaml</groupId>
      <artifactId>snakeyaml</artifactId>
      <version>1.33</version>
    </dependency>
  </dependencies>
</project>
"#,
    )
    .expect("write pom");

    let src = dir.path().join("src/main/java/com/acme");
    std::fs::create_dir_all(&src).expect("mkdir src");

    std::fs::write(
        src.join("OrderController.java"),
        r#"
package com.acme;
import org.springframework.web.bind.annotation.PostMapping;

public class OrderController {
    private final OrderService service = new OrderService();

    @PostMapping("/orders/import")
    public Object importOrder(String body) {
        return service.processImport(body);
    }
}
"#,
    )
    .expect("write controller");

    std::fs::write(
        src.join("OrderService.java"),
        r#"
package com.acme;

public class OrderService {
    public Object processImport(String raw) {
        return YamlHelper.decodeYaml(raw);
    }
}
"#,
    )
    .expect("write service");

    std::fs::write(
        src.join("YamlHelper.java"),
        r#"
package com.acme;
import org.yaml.snakeyaml.Yaml;

public class YamlHelper {
    public static Object decodeYaml(String raw) {
        Yaml yaml = new Yaml();
        return yaml.load(raw);
    }
}
"#,
    )
    .expect("write helper");

    let mut findings = Vec::new();
    let report = analyze_workspace_cve_reachability(dir.path(), &mut findings);

    assert_eq!(report.reachable_count, 1);
    assert_eq!(
        report.entry_point_reachable_count, 1,
        "Expected SnakeYAML CVE to be traced back to @PostMapping entry point: {report:#?}"
    );
    let entry = &report.entries[0];
    assert!(entry.entry_point_reachable);
    assert!(
        entry.call_chain.len() >= 4,
        "Expected multi-hop call chain from OrderController -> OrderService -> YamlHelper -> .load(, got: {:#?}",
        entry.call_chain
    );
    assert!(
        entry.call_chain[0]
            .matched_symbol
            .contains("OrderController.importOrder"),
        "Expected chain to start at HTTP entry point, got: {:#?}",
        entry.call_chain
    );

    let cve_finding = findings
        .iter()
        .find(|f| f.vuln_type == VulnType::VulnerableDependency)
        .expect("cve finding");
    assert!(cve_finding.message.contains("reachable from entry point"));
    assert!(cve_finding.dataflow.len() >= 4);
}

#[tokio::test]
async fn auto_discovers_maven_jars_and_detects_transitive_jar_bytecode_cve_reachability() {
    use hyperion_security::{
        analyze_workspace_cve_reachability_with_options, discover_workspace_classpath,
        ClasspathDiscoveryOptions, ReachabilityOptions,
    };

    let tmp = TempDir::new().expect("tempdir");
    let m2_repo = tmp.path().join("m2");
    let project_dir = tmp.path().join("app");
    std::fs::create_dir_all(project_dir.join("src/main/java/com/app")).expect("mkdir app");

    // 1. Install transitive vulnerable dependency org.yaml:snakeyaml:1.33 into fake ~/.m2
    let snakeyaml_dir = m2_repo.join("org/yaml/snakeyaml/1.33");
    compile_java_to_jar(
        &snakeyaml_dir.join("snakeyaml-1.33.jar"),
        &[(
            "Yaml.java",
            r#"
package org.yaml.snakeyaml;
public class Yaml {
    public Object load(String doc) { return doc; }
}
"#,
        )],
    );
    std::fs::write(
        snakeyaml_dir.join("snakeyaml-1.33.pom"),
        r#"<project><modelVersion>4.0.0</modelVersion><groupId>org.yaml</groupId><artifactId>snakeyaml</artifactId><version>1.33</version></project>"#,
    )
    .expect("write snakeyaml pom");

    // 2. Install direct wrapper dependency com.acme:config-wrapper:1.0.0 depending on snakeyaml:1.33
    //    AND exposing a transitive SQLi bytecode sink.
    let wrapper_dir = m2_repo.join("com/acme/config-wrapper/1.0.0");
    compile_java_to_jar(
        &wrapper_dir.join("config-wrapper-1.0.0.jar"),
        &[(
            "ConfigWrapper.java",
            r#"
package com.acme;
import org.yaml.snakeyaml.Yaml;
import java.sql.Statement;

public class ConfigWrapper {
    public static void parseConfig(String raw) {
        Yaml y = new Yaml();
        y.load(raw);
    }

    public static void execRaw(Statement stmt, String sql) throws Exception {
        stmt.executeQuery(sql);
    }
}
"#,
        )],
    );
    std::fs::write(
        wrapper_dir.join("config-wrapper-1.0.0.pom"),
        r#"
<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.acme</groupId>
  <artifactId>config-wrapper</artifactId>
  <version>1.0.0</version>
  <dependencies>
    <dependency>
      <groupId>org.yaml</groupId>
      <artifactId>snakeyaml</artifactId>
      <version>1.33</version>
    </dependency>
  </dependencies>
</project>
"#,
    )
    .expect("write wrapper pom");

    // 3. First-party Maven project only declares com.acme:config-wrapper:1.0.0
    std::fs::write(
        project_dir.join("pom.xml"),
        r#"
<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.app</groupId>
  <artifactId>demo</artifactId>
  <version>1.0.0</version>
  <dependencies>
    <dependency>
      <groupId>com.acme</groupId>
      <artifactId>config-wrapper</artifactId>
      <version>1.0.0</version>
    </dependency>
  </dependencies>
</project>
"#,
    )
    .expect("write app pom");

    // First-party source NEVER imports snakeyaml directly — it only calls ConfigWrapper!
    std::fs::write(
        project_dir.join("src/main/java/com/app/AppController.java"),
        r#"
package com.app;
import com.acme.ConfigWrapper;
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;
import org.springframework.web.bind.annotation.PostMapping;

public class AppController {
    @PostMapping("/cfg")
    public void uploadConfig(HttpServletRequest req, Statement stmt) throws Exception {
        String payload = req.getParameter("payload");
        ConfigWrapper.execRaw(stmt, "SELECT * FROM cfg WHERE k='" + payload + "'");
        ConfigWrapper.parseConfig(payload);
    }
}
"#,
    )
    .expect("write app controller");

    // 4. Auto-discover classpath JARs and transitive Maven dependencies.
    let cp = discover_workspace_classpath(
        &project_dir,
        &ClasspathDiscoveryOptions {
            maven_local: Some(m2_repo),
            ..ClasspathDiscoveryOptions::default()
        },
    )
    .await;

    assert_eq!(cp.maven_projects, 1);
    assert!(
        cp.resolved_jars.len() >= 2,
        "Expected both config-wrapper and transitive snakeyaml JARs, got: {:#?}",
        cp.resolved_jars
    );
    assert!(
        cp.dependencies
            .iter()
            .any(|d| d.artifact_id == "snakeyaml" && d.is_transitive),
        "Expected transitive snakeyaml dependency, got: {:#?}",
        cp.dependencies
    );

    // 5. Run scanner with auto-discovered JARs + bytecode/call-graph reachability.
    let mut scanner = SecurityScanner::new(ScanConfig::default());
    let stats = scanner.load_classpath_jars(&cp.resolved_jars);
    assert!(stats.transitive_sinks_discovered >= 1);

    let (mut findings, _) = scanner.scan_directory_with_stats(&project_dir);
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "Expected bytecode SQLi through auto-discovered config-wrapper JAR, got: {findings:#?}"
    );

    let reach = analyze_workspace_cve_reachability_with_options(
        &project_dir,
        &mut findings,
        &ReachabilityOptions {
            advisories: None,
            resolved_dependencies: &cp.dependencies,
            classpath_jars: &cp.resolved_jars,
        },
    );

    assert_eq!(
        reach.reachable_count, 1,
        "Expected transitive SnakeYAML CVE to be Reachable via ConfigWrapper JAR bytecode bridge: {reach:#?}"
    );
    assert_eq!(reach.entry_point_reachable_count, 1);
    assert!(
        reach.entries[0]
            .call_chain
            .iter()
            .any(|step| step.matched_symbol.contains("JAR bytecode")),
        "Expected JAR bytecode hop in call chain: {:#?}",
        reach.entries[0].call_chain
    );
}

#[test]
fn matches_custom_osv_advisory_json_and_gradle_lockfile_in_kotlin() {
    use hyperion_security::{
        analyze_workspace_cve_reachability_with_options, AdvisoryDatabase, ReachabilityOptions,
    };

    let dir = TempDir::new().expect("tempdir");

    // Transitive pinned dependency in gradle.lockfile
    std::fs::write(
        dir.path().join("gradle.lockfile"),
        "# Gradle lockfile\ncom.acme:custom-decoder:1.3.0=compileClasspath,runtimeClasspath\nempty=testCompileClasspath\n",
    )
    .expect("write lockfile");

    let osv_path = dir.path().join("osv-custom.json");
    std::fs::write(
        &osv_path,
        r#"{
            "id": "GHSA-acme-0001",
            "summary": "CustomDecoder arbitrary code execution",
            "aliases": ["CVE-2026-42424"],
            "database_specific": { "severity": "CRITICAL" },
            "affected": [{
                "package": { "ecosystem": "Maven", "name": "com.acme:custom-decoder" },
                "ranges": [{
                    "type": "ECOSYSTEM",
                    "events": [{ "introduced": "1.0.0" }, { "fixed": "1.4.0" }]
                }],
                "ecosystem_specific": {
                    "imports": [{
                        "path": "com.acme.decoder",
                        "symbols": ["CustomDecoder.decodeUnsafe"]
                    }]
                }
            }]
        }"#,
    )
    .expect("write osv json");

    let src = dir.path().join("src/main/kotlin/com/app");
    std::fs::create_dir_all(&src).expect("mkdir kt");
    std::fs::write(
        src.join("Routes.kt"),
        r#"
package com.app
import com.acme.decoder.CustomDecoder

fun configureRoutes() {
    post("/decode") {
        val raw = call.receiveText()
        decodePayload(raw)
    }
}

fun decodePayload(raw: String): Any {
    return CustomDecoder.decodeUnsafe(raw)
}
"#,
    )
    .expect("write kt");

    let mut db = AdvisoryDatabase::with_builtin();
    let loaded = db.load_path(&osv_path).expect("load osv file");
    assert_eq!(loaded, 1);

    let mut findings = Vec::new();
    let report = analyze_workspace_cve_reachability_with_options(
        dir.path(),
        &mut findings,
        &ReachabilityOptions {
            advisories: Some(&db),
            resolved_dependencies: &[],
            classpath_jars: &[],
        },
    );

    assert_eq!(
        report.reachable_count, 1,
        "Expected OSV CVE to be Reachable: {report:#?}"
    );
    assert_eq!(
        report.entry_point_reachable_count, 1,
        "Expected Ktor post(\"/decode\") -> decodePayload -> CustomDecoder.decodeUnsafe chain: {report:#?}"
    );
    assert_eq!(report.entries[0].cve.as_deref(), Some("CVE-2026-42424"));
    let finding = findings
        .iter()
        .find(|f| f.code_snippet.contains("custom-decoder"))
        .expect("custom-decoder finding");
    assert!(finding.remediation.contains("1.4.0"));
}
