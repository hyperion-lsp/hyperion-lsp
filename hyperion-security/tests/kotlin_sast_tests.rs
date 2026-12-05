// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Integration tests for native Kotlin SAST scanning (`hyperion-security::kotlin_scanner`).

use hyperion_bytecode::java_producer::JavaBytecodeProducer;
use hyperion_bytecode::producer::{BytecodeProducer, CompilationContext};
use hyperion_security::{ScanConfig, SecurityScanner, VulnType};
use std::path::Path;

#[test]
fn detects_spring_kotlin_string_template_sql_injection() {
    let kt = r#"
        import java.sql.Statement
        import org.springframework.web.bind.annotation.GetMapping
        import org.springframework.web.bind.annotation.RequestParam
        import org.springframework.web.bind.annotation.RestController

        @RestController
        class UserController {
            @GetMapping("/user")
            fun findUser(@RequestParam name: String, stmt: Statement) {
                val query = "SELECT * FROM users WHERE name = '$name'"
                stmt.executeQuery(query)
            }
        }
    "#;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("UserController.kt"));
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected SQL injection from Kotlin string template, got: {findings:?}"
    );
}

#[test]
fn detects_raw_triple_quoted_template_expression_sql_injection() {
    let kt = r####"
        import java.sql.Statement
        import javax.servlet.http.HttpServletRequest

        class ReportService {
            fun run(request: HttpServletRequest, stmt: Statement) {
                val sql = """
                    SELECT * FROM orders
                    WHERE customer = '${request.getParameter("customer")}'
                """.trimIndent()
                stmt.executeQuery(sql)
            }
        }
    "####;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("ReportService.kt"));
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected SQL injection from raw triple-quoted Kotlin template expression, got: {findings:?}"
    );
}

#[test]
fn detects_ktor_sources_and_sinks_across_sqli_redirect_xss_ssrf() {
    let kt = r#"
        import java.sql.Statement

        fun configureRouting(stmt: Statement, httpClient: HttpClient) {
            get("/search") {
                val q = call.parameters["q"] ?: ""
                val nextUrl = call.request.queryParameters["next"] ?: "/"
                val webhook = call.request.headers["X-Webhook"] ?: ""

                stmt.executeQuery("SELECT * FROM items WHERE title = '$q'")
                call.respondRedirect(nextUrl)
                call.respondText("<h1>$q</h1>", ContentType.Text.Html)
                httpClient.get(webhook)
            }
        }
    "#;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("Routes.kt"));
    let types: Vec<VulnType> = findings.iter().map(|f| f.vuln_type).collect();
    assert!(
        types.contains(&VulnType::SqlInjection),
        "expected Ktor SQLi, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::OpenRedirect),
        "expected Ktor OpenRedirect, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::Xss),
        "expected Ktor XSS, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::Ssrf),
        "expected Ktor SSRF, got: {types:?}"
    );
}

#[test]
fn tracks_kotlin_scope_functions_command_injection_and_path_traversal() {
    let kt = r#"
        import java.io.File
        import org.springframework.web.bind.annotation.RequestParam

        class OpsController {
            fun execute(
                @RequestParam cmd: String,
                @RequestParam fileName: String
            ) {
                cmd.trim().let { cleaned ->
                    ProcessBuilder(cleaned)
                }
                val resolved = fileName.also { println(it) }
                File("/var/uploads/$resolved")
            }
        }
    "#;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("OpsController.kt"));
    let types: Vec<VulnType> = findings.iter().map(|f| f.vuln_type).collect();
    assert!(
        types.contains(&VulnType::CommandInjection),
        "expected CommandInjection through `.let`, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::PathTraversal),
        "expected PathTraversal through `.also` + `File(...)`, got: {types:?}"
    );
}

#[test]
fn respects_kotlin_sanitizers_escaped_templates_and_safe_queries() {
    let kt = r#"
        import java.sql.Statement
        import org.springframework.web.bind.annotation.RequestParam
        import org.springframework.web.bind.annotation.RestController

        @RestController
        class SafeController {
            fun safeEndpoint(@RequestParam rawId: String, stmt: Statement) {
                val safeId = rawId.toInt()
                stmt.executeQuery("SELECT * FROM users WHERE id = $safeId")

                // Escaped dollar sign is a literal, not interpolation.
                stmt.executeQuery("SELECT * FROM prices WHERE label = '\$rawId'")

                // Constant query is safe.
                stmt.executeQuery("SELECT count(*) FROM users")
            }
        }
    "#;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("SafeController.kt"));
    assert!(
        !findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected 0 SQLi false positives for sanitized/escaped/constant Kotlin queries, got: {findings:?}"
    );
}

#[test]
fn catches_compiled_java_bytecode_library_sink_called_from_kotlin() {
    let library_java = r#"
        import java.sql.Statement;

        public class LegacyDb {
            public static void runRaw(Statement stmt, String sql) throws Exception {
                stmt.executeQuery(sql);
            }
        }
    "#;
    let producer = JavaBytecodeProducer::new();
    let ctx = CompilationContext::default();
    let _ = producer
        .compile(library_java, "LegacyDb.java", &ctx)
        .expect("compile Java library");
    let classes = producer.produce_all_classes().expect("produce class bytes");
    let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();

    let mut scanner = SecurityScanner::new(ScanConfig::default());
    scanner.load_class_bytes(&slices);

    let kt = r#"
        import java.sql.Statement
        import org.springframework.web.bind.annotation.RequestParam

        class KotlinCaller {
            fun lookup(@RequestParam user: String, stmt: Statement) {
                LegacyDb.runRaw(stmt, "SELECT * FROM accounts WHERE owner = '$user'")
            }
        }
    "#;
    let findings = scanner.scan_source(kt, Path::new("KotlinCaller.kt"));
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected Kotlin call to bytecode-discovered Java sink to trigger SQLi, got: {findings:?}"
    );
}

#[test]
fn detects_kotlin_crypto_secrets_tls_and_cookie_patterns() {
    let kt = r#"
        import java.security.MessageDigest
        import javax.crypto.Cipher
        import javax.net.ssl.SSLContext
        import javax.servlet.http.Cookie
        import java.util.Random

        class SecurityPatterns {
            private val jwtSecret = "super_secret_prod_signing_key_99123"
            private val sessionToken = Random().nextLong()

            fun configure(cookie: Cookie) {
                MessageDigest.getInstance("MD5")
                Cipher.getInstance("AES/ECB/PKCS5Padding")
                SSLContext.getInstance("TLSv1")
                cookie.isHttpOnly = false
                cookie.secure = false
            }
        }
    "#;

    let scanner = SecurityScanner::new(ScanConfig::default());
    let findings = scanner.scan_source(kt, Path::new("SecurityPatterns.kt"));
    let types: Vec<VulnType> = findings.iter().map(|f| f.vuln_type).collect();
    assert!(
        types.contains(&VulnType::HardcodedSecret),
        "expected HardcodedSecret, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::InsecureRandom),
        "expected InsecureRandom, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::WeakHashAlgorithm),
        "expected WeakHashAlgorithm, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::WeakEncryptionMode),
        "expected WeakEncryptionMode, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::InsecureTls),
        "expected InsecureTls, got: {types:?}"
    );
    assert!(
        types.contains(&VulnType::InsecureCookie),
        "expected InsecureCookie, got: {types:?}"
    );
}

#[test]
fn directory_scan_scans_both_java_and_kotlin_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("App.kt"),
        r#"
            import java.sql.Statement
            import org.springframework.web.bind.annotation.RequestParam

            class App {
                fun query(@RequestParam id: String, stmt: Statement) {
                    stmt.executeQuery("SELECT * FROM t WHERE id = '$id'")
                }
            }
        "#,
    )
    .expect("write App.kt");

    let scanner = SecurityScanner::new(ScanConfig::default());
    let (findings, stats) = scanner.scan_directory_with_stats(tmp.path());
    assert_eq!(stats.files_scanned, 1);
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected directory scan to find Kotlin SQLi, got: {findings:?}"
    );
}
