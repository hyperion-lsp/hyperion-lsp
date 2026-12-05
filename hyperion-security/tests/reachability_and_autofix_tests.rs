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
