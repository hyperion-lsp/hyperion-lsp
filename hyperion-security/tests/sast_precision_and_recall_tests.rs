// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Regression tests for Batch 3B SAST precision and recall enhancements:
//! - Broken ciphers, weak hashes, and workspace `.properties` algorithm resolution
//! - XPath injection (CWE-643) and Trust Boundary violation (CWE-501)
//! - Servlet `format`/`printf` XSS, ESAPI sanitizers, and sanitizer-preserving helper summaries
//! - `for-each` loop variable taint and whole-array command sinks
//! - Standard read-only JVM system properties (`os.name`, `user.dir`)
//! - Constant-folded dead-branch pruning (`if`, ternary `?:`, `switch`)
//! - Element-precise `ArrayList`, key-precise `HashMap`/`Properties`, index-precise arrays
//! - Inner-class and multi-file workspace helper return-taint summaries

use hyperion_security::{ScanConfig, SecurityScanner, VulnType};
use std::path::Path;

fn scan(source: &str) -> Vec<hyperion_security::Finding> {
    let scanner = SecurityScanner::new(ScanConfig::default());
    scanner.scan_source(source, Path::new("App.java"))
}

#[test]
fn detects_broken_ciphers_and_ignores_aes_gcm() {
    let vuln = r#"
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;

public class CryptoExamples {
    public void weak() throws Exception {
        Cipher c1 = Cipher.getInstance("DES/CBC/PKCS5Padding");
        Cipher c2 = Cipher.getInstance("DESede/CBC/PKCS5Padding");
        Cipher c3 = Cipher.getInstance("AES/ECB/PKCS5Padding");
        Cipher c4 = Cipher.getInstance("AES");
        KeyGenerator kg = KeyGenerator.getInstance("RC4");
    }
}
"#;
    let findings = scan(vuln);
    let crypto_count = findings
        .iter()
        .filter(|f| {
            matches!(
                f.vuln_type,
                VulnType::WeakEncryptionMode | VulnType::WeakCrypto
            )
        })
        .count();
    assert!(
        crypto_count >= 4,
        "Expected findings for DES, DESede, AES/ECB, bare AES, and RC4 KeyGenerator, got: {findings:?}"
    );

    let safe = r#"
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;

public class SafeCrypto {
    public void strong() throws Exception {
        Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
        KeyGenerator kg = KeyGenerator.getInstance("AES");
    }
}
"#;
    let safe_findings = scan(safe);
    assert!(
        safe_findings.is_empty(),
        "AES/GCM/NoPadding and AES KeyGenerator must not be flagged: {safe_findings:?}"
    );
}

#[test]
fn resolves_cipher_and_hash_algorithms_from_workspace_properties() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("crypto.properties"),
        "weak.cipher=DESede/ECB/PKCS5Padding\nstrong.cipher=AES/GCM/NoPadding\nweak.hash=SHA1\nstrong.hash=SHA-256\n",
    )
    .expect("write properties");

    std::fs::write(
        tmp.path().join("CryptoApp.java"),
        r#"
import java.security.MessageDigest;
import java.util.Properties;
import javax.crypto.Cipher;

public class CryptoApp {
    public void run(Properties props) throws Exception {
        Cipher c1 = Cipher.getInstance(props.getProperty("weak.cipher", "AES/GCM/NoPadding"));
        Cipher c2 = Cipher.getInstance(props.getProperty("strong.cipher", "DES"));
        MessageDigest m1 = MessageDigest.getInstance(props.getProperty("weak.hash", "SHA-256"));
        MessageDigest m2 = MessageDigest.getInstance(props.getProperty("strong.hash", "MD5"));
    }
}
"#,
    )
    .expect("write java");

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_directory(tmp.path());

    let crypto_findings: Vec<_> = findings
        .iter()
        .filter(|f| {
            matches!(
                f.vuln_type,
                VulnType::WeakEncryptionMode | VulnType::WeakCrypto
            )
        })
        .collect();
    let hash_findings: Vec<_> = findings
        .iter()
        .filter(|f| f.vuln_type == VulnType::WeakHashAlgorithm)
        .collect();

    assert_eq!(
        crypto_findings.len(),
        1,
        "Only weak.cipher from properties should trigger crypto finding: {crypto_findings:?}"
    );
    assert_eq!(
        hash_findings.len(),
        1,
        "Only weak.hash from properties should trigger hash finding: {hash_findings:?}"
    );
}

#[test]
fn detects_xpath_injection_and_respects_esapi_sanitizer() {
    let vuln = r#"
import javax.servlet.http.HttpServletRequest;
import javax.xml.xpath.XPath;
import javax.xml.xpath.XPathFactory;

public class DirectoryLookup {
    public String findUser(HttpServletRequest request, Object doc) throws Exception {
        String user = request.getParameter("user");
        XPath xp = XPathFactory.newInstance().newXPath();
        return xp.evaluate("//user[@name='" + user + "']/email", doc);
    }
}
"#;
    let findings = scan(vuln);
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::XpathInjection),
        "Expected XPath injection finding, got: {findings:?}"
    );

    let safe = r#"
import javax.servlet.http.HttpServletRequest;
import javax.xml.xpath.XPath;
import javax.xml.xpath.XPathFactory;
import org.owasp.esapi.ESAPI;

public class SafeDirectoryLookup {
    public String findUser(HttpServletRequest request, Object doc) throws Exception {
        String user = ESAPI.encoder().encodeForXPath(request.getParameter("user"));
        XPath xp = XPathFactory.newInstance().newXPath();
        return xp.evaluate("//user[@name='" + user + "']/email", doc);
    }
}
"#;
    let safe_findings = scan(safe);
    assert!(
        !safe_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::XpathInjection),
        "ESAPI encodeForXPath should sanitize XPath injection: {safe_findings:?}"
    );
}

#[test]
fn detects_trust_boundary_violation_in_http_session() {
    let vuln = r#"
import javax.servlet.http.HttpServletRequest;

public class SessionController {
    public void storeRole(HttpServletRequest request) {
        String role = request.getParameter("role");
        request.getSession().setAttribute("role", role);
    }
}
"#;
    let findings = scan(vuln);
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::TrustBoundaryViolation),
        "Expected Trust Boundary Violation (CWE-501), got: {findings:?}"
    );
}

#[test]
fn detects_servlet_format_xss_and_preserves_sanitizer_across_helper_methods() {
    let vuln = r#"
import java.util.Locale;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;

public class GreetingServlet {
    public void doGet(HttpServletRequest request, HttpServletResponse response) throws Exception {
        String name = request.getParameter("name");
        response.getWriter().format(Locale.US, "Hello %s", name);
    }
}
"#;
    let findings = scan(vuln);
    assert!(
        findings.iter().any(|f| f.vuln_type == VulnType::Xss),
        "Expected XSS finding on PrintWriter.format, got: {findings:?}"
    );

    let safe = r#"
import java.util.Locale;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import org.springframework.web.util.HtmlUtils;

public class SafeGreetingServlet {
    public void doGet(HttpServletRequest request, HttpServletResponse response) throws Exception {
        String name = request.getParameter("name");
        String escaped = new Escaper().escape(name);
        response.getWriter().printf(Locale.US, "Hello %s", escaped);
    }

    private class Escaper {
        public String escape(String input) {
            return HtmlUtils.htmlEscape(input);
        }
    }
}
"#;
    let safe_findings = scan(safe);
    assert!(
        !safe_findings.iter().any(|f| f.vuln_type == VulnType::Xss),
        "Helper wrapping HtmlUtils.htmlEscape must sanitize XSS for callers: {safe_findings:?}"
    );
}

#[test]
fn standard_jvm_system_properties_do_not_false_positive_as_command_injection() {
    let safe = r#"
import java.io.File;

public class SystemInfoRunner {
    public void run() throws Exception {
        String os = System.getProperty("os.name");
        String[] cmd = os.contains("Windows")
            ? new String[] { "cmd.exe", "/c", "echo ok" }
            : new String[] { "sh", "-c", "echo ok" };
        Runtime.getRuntime().exec(cmd, new String[] {"A=1"}, new File(System.getProperty("user.dir")));
    }
}
"#;
    let findings = scan(safe);
    assert!(
        findings.is_empty(),
        "Standard read-only JVM properties (os.name, user.dir) must not trigger findings: {findings:?}"
    );
}

#[test]
fn prunes_dead_branches_in_if_ternary_and_switch_via_constant_folding() {
    let safe = r#"
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;

public class BranchPrecision {
    public void handle(HttpServletRequest request, Statement stmt) throws Exception {
        String param = request.getParameter("q");

        int num = 86;
        String fromIf;
        if ((7 * 42) - num > 200) {
            fromIf = "constant_safe";
        } else {
            fromIf = param;
        }
        stmt.executeQuery("SELECT * FROM users WHERE name = '" + fromIf + "'");

        String fromTernary = (10 + 5 > 12) ? "safe_arm" : param;
        stmt.executeQuery("SELECT * FROM users WHERE name = '" + fromTernary + "'");

        String alphabet = "ABC";
        char target = alphabet.charAt(1);
        String fromSwitch;
        switch (target) {
            case 'A':
                fromSwitch = param;
                break;
            case 'B':
                fromSwitch = "safe_case_b";
                break;
            default:
                fromSwitch = param;
                break;
        }
        stmt.executeQuery("SELECT * FROM users WHERE name = '" + fromSwitch + "'");
    }
}
"#;
    let safe_findings = scan(safe);
    assert!(
        safe_findings.is_empty(),
        "Dead tainted branches pruned by constant folding must not produce FPs: {safe_findings:?}"
    );

    let vuln = r#"
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;

public class BranchRecall {
    public void handle(HttpServletRequest request, Statement stmt) throws Exception {
        String param = request.getParameter("q");
        String alphabet = "ABC";
        char target = alphabet.charAt(0);
        String fromSwitch;
        switch (target) {
            case 'A':
                fromSwitch = param;
                break;
            default:
                fromSwitch = "safe";
                break;
        }
        stmt.executeQuery("SELECT * FROM users WHERE name = '" + fromSwitch + "'");
    }
}
"#;
    let vuln_findings = scan(vuln);
    assert!(
        vuln_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "Taken tainted switch arm must still be detected: {vuln_findings:?}"
    );
}

#[test]
fn tracks_element_precise_list_map_properties_and_arrays() {
    let safe = r#"
import java.sql.Statement;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import javax.servlet.http.HttpServletRequest;

public class CollectionPrecision {
    public void handle(HttpServletRequest request, Statement stmt) throws Exception {
        String param = request.getParameter("q");

        List<String> list = new ArrayList<String>();
        list.add("safe");
        list.add(param);
        list.add("moresafe");
        list.remove(0);
        // After remove(0): [param, "moresafe"] -> index 1 is clean
        stmt.executeQuery("SELECT * FROM t WHERE a = '" + list.get(1) + "'");

        Map<String, Object> map = new HashMap<String, Object>();
        map.put("tainted", param);
        map.put("clean", "literal");
        stmt.executeQuery("SELECT * FROM t WHERE b = '" + map.get("clean") + "'");

        Properties props = new Properties();
        props.setProperty("tainted", param);
        props.setProperty("clean", "literal");
        stmt.executeQuery("SELECT * FROM t WHERE c = '" + props.getProperty("clean") + "'");

        String[] arr = { "literal", param };
        stmt.executeQuery("SELECT * FROM t WHERE d = '" + arr[0] + "'");
    }
}
"#;
    let safe_findings = scan(safe);
    assert!(
        safe_findings.is_empty(),
        "Reading known-clean indices/keys from tracked collections/arrays must not FP: {safe_findings:?}"
    );

    let vuln = r#"
import java.sql.Statement;
import java.util.ArrayList;
import java.util.List;
import javax.servlet.http.HttpServletRequest;

public class CollectionRecall {
    public void handle(HttpServletRequest request, Statement stmt) throws Exception {
        String param = request.getParameter("q");
        List<String> list = new ArrayList<String>();
        list.add("safe");
        list.add(param);
        list.remove(0);
        // Index 0 is now tainted
        stmt.executeQuery("SELECT * FROM t WHERE a = '" + list.get(0) + "'");
    }
}
"#;
    let vuln_findings = scan(vuln);
    assert!(
        vuln_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "Reading shifted tainted element at index 0 must be detected: {vuln_findings:?}"
    );
}

#[test]
fn summarizes_workspace_helper_classes_accurately() {
    let tmp = tempfile::tempdir().expect("tempdir");

    std::fs::write(
        tmp.path().join("RequestWrapper.java"),
        r#"
import javax.servlet.http.HttpServletRequest;

public class RequestWrapper {
    private HttpServletRequest req;

    public RequestWrapper(HttpServletRequest req) {
        this.req = req;
    }

    public String readParam(String key) {
        return req.getParameter(key);
    }

    public String fixedConstant(String key) {
        return "hardcoded_safe";
    }
}
"#,
    )
    .expect("write RequestWrapper.java");

    std::fs::write(
        tmp.path().join("SafeController.java"),
        r#"
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;

public class SafeController {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        RequestWrapper wrapper = new RequestWrapper(request);
        String val = wrapper.fixedConstant("id");
        stmt.executeQuery("SELECT * FROM users WHERE id = '" + val + "'");
    }
}
"#,
    )
    .expect("write SafeController.java");

    std::fs::write(
        tmp.path().join("VulnController.java"),
        r#"
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;

public class VulnController {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        RequestWrapper wrapper = new RequestWrapper(request);
        String val = wrapper.readParam("id");
        stmt.executeQuery("SELECT * FROM users WHERE id = '" + val + "'");
    }
}
"#,
    )
    .expect("write VulnController.java");

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_directory(tmp.path());

    let safe_hits: Vec<_> = findings
        .iter()
        .filter(|f| {
            f.source_location
                .file
                .to_string_lossy()
                .contains("SafeController.java")
        })
        .collect();
    let has_vuln_hit = findings.iter().any(|f| {
        f.source_location
            .file
            .to_string_lossy()
            .contains("VulnController.java")
            && f.vuln_type == VulnType::SqlInjection
    });

    assert!(
        safe_hits.is_empty(),
        "SafeController using AlwaysClean helper method must not FP: {safe_hits:?}"
    );
    assert!(
        has_vuln_hit,
        "VulnController using AlwaysTainted helper method must be flagged: {findings:?}"
    );
}
