// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! OWASP Benchmark-style precision, recall, Youden's J, and latency suite across
//! Java and Kotlin (paired True Positives and True Negatives across 14 vulnerability categories).

use hyperion_security::{FrameworkRegistry, ScanConfig, SecurityScanner, VulnType};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

struct BenchmarkCase {
    id: &'static str,
    category: &'static str,
    filename: &'static str,
    expected_vuln: VulnType,
    is_vulnerable: bool,
    source: &'static str,
}

fn build_scanner() -> SecurityScanner {
    let mut registry = FrameworkRegistry::with_builtin();
    registry.enable_frameworks(&["spring", "servlet", "jaxrs", "hibernate"]);
    let (sources, sinks, sanitizers) = registry.into_registries();
    SecurityScanner::with_frameworks(ScanConfig::default(), sources, sinks, sanitizers)
}

#[allow(clippy::too_many_lines)]
fn benchmark_cases() -> Vec<BenchmarkCase> {
    vec![
        // =====================================================================
        // 1. SQL Injection (CWE-89) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "SQLI-JAVA-TP-01",
            category: "CWE-89 SQL Injection",
            filename: "SqlTp1.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.sql.Statement;
public class SqlTp1 {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        String id = request.getParameter("id");
        stmt.executeQuery("SELECT * FROM users WHERE id = '" + id + "'");
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-JAVA-TP-02",
            category: "CWE-89 SQL Injection",
            filename: "SqlTp2.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.jdbc.core.JdbcTemplate;
public class SqlTp2 {
    private JdbcTemplate jdbcTemplate;
    @GetMapping("/users")
    public void find(@RequestParam String name) {
        String sql = "SELECT * FROM accounts WHERE name = '" + name + "'";
        jdbcTemplate.execute(sql);
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-KT-TP-03",
            category: "CWE-89 SQL Injection",
            filename: "SqlTp3.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement
class SqlTp3 {
    @GetMapping("/orders")
    fun lookup(@RequestParam email: String, stmt: Statement) {
        stmt.executeQuery("SELECT * FROM orders WHERE email = '$email'")
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-KT-TP-04",
            category: "CWE-89 SQL Injection",
            filename: "SqlTp4.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import java.sql.Statement
fun route(call: ApplicationCall, stmt: Statement) {
    val id = call.parameters["id"]
    val q = """SELECT * FROM products WHERE id = ${id}"""
    stmt.executeQuery(q)
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-JAVA-TN-01",
            category: "CWE-89 SQL Injection",
            filename: "SqlTn1.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.sql.Connection;
import java.sql.PreparedStatement;
public class SqlTn1 {
    public void run(HttpServletRequest request, Connection conn) throws Exception {
        String id = request.getParameter("id");
        PreparedStatement ps = conn.prepareStatement("SELECT * FROM users WHERE id = ?");
        ps.setString(1, id);
        ps.executeQuery();
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-JAVA-TN-02",
            category: "CWE-89 SQL Injection",
            filename: "SqlTn2.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import java.sql.Statement;
public class SqlTn2 {
    public void run(Statement stmt) throws Exception {
        stmt.executeQuery("SELECT id, name FROM users WHERE active = 1");
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-KT-TN-03",
            category: "CWE-89 SQL Injection",
            filename: "SqlTn3.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement
class SqlTn3 {
    @GetMapping("/orders")
    fun lookup(@RequestParam rawId: String, stmt: Statement) {
        val numericId = rawId.toInt()
        stmt.executeQuery("SELECT * FROM orders WHERE id = $numericId")
    }
}
"#,
        },
        BenchmarkCase {
            id: "SQLI-KT-TN-04",
            category: "CWE-89 SQL Injection",
            filename: "SqlTn4.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Connection
class SqlTn4 {
    fun lookup(@RequestParam id: String, conn: Connection) {
        val ps = conn.prepareStatement("SELECT * FROM users WHERE id = ?")
        ps.setString(1, id)
        ps.executeQuery()
    }
}
"#,
        },
        // =====================================================================
        // 2. Command Injection (CWE-78) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "CMDI-JAVA-TP-01",
            category: "CWE-78 Command Injection",
            filename: "CmdTp1.java",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
public class CmdTp1 {
    public void ping(HttpServletRequest request) throws Exception {
        String host = request.getParameter("host");
        Runtime.getRuntime().exec("ping -c 1 " + host);
    }
}
"#,
        },
        BenchmarkCase {
            id: "CMDI-KT-TP-02",
            category: "CWE-78 Command Injection",
            filename: "CmdTp2.kt",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
class CmdTp2 {
    fun listDir(@RequestParam dir: String) {
        Runtime.getRuntime().exec("ls -la $dir")
    }
}
"#,
        },
        BenchmarkCase {
            id: "CMDI-JAVA-TN-01",
            category: "CWE-78 Command Injection",
            filename: "CmdTn1.java",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: false,
            source: r#"
public class CmdTn1 {
    public void status() throws Exception {
        Runtime.getRuntime().exec("uptime");
    }
}
"#,
        },
        BenchmarkCase {
            id: "CMDI-KT-TN-02",
            category: "CWE-78 Command Injection",
            filename: "CmdTn2.kt",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: false,
            source: r#"
class CmdTn2 {
    fun status() {
        Runtime.getRuntime().exec("git status")
    }
}
"#,
        },
        // =====================================================================
        // 3. Path Traversal (CWE-22) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "PATH-JAVA-TP-01",
            category: "CWE-22 Path Traversal",
            filename: "PathTp1.java",
            expected_vuln: VulnType::PathTraversal,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.io.File;
public class PathTp1 {
    public File open(HttpServletRequest request) {
        String name = request.getParameter("file");
        return new File("/var/data/" + name);
    }
}
"#,
        },
        BenchmarkCase {
            id: "PATH-KT-TP-02",
            category: "CWE-22 Path Traversal",
            filename: "PathTp2.kt",
            expected_vuln: VulnType::PathTraversal,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
import java.io.File
class PathTp2 {
    fun open(@RequestParam filename: String): File {
        return File("/var/uploads/$filename")
    }
}
"#,
        },
        BenchmarkCase {
            id: "PATH-JAVA-TN-01",
            category: "CWE-22 Path Traversal",
            filename: "PathTn1.java",
            expected_vuln: VulnType::PathTraversal,
            is_vulnerable: false,
            source: r#"
import java.io.File;
public class PathTn1 {
    public File open() {
        return new File("/etc/app/settings.json");
    }
}
"#,
        },
        BenchmarkCase {
            id: "PATH-KT-TN-02",
            category: "CWE-22 Path Traversal",
            filename: "PathTn2.kt",
            expected_vuln: VulnType::PathTraversal,
            is_vulnerable: false,
            source: r#"
import java.io.File
class PathTn2 {
    fun open(): File {
        return File("/var/uploads/static-report.pdf")
    }
}
"#,
        },
        // =====================================================================
        // 4. Cross-Site Scripting / XSS (CWE-79) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "XSS-JAVA-TP-01",
            category: "CWE-79 XSS",
            filename: "XssTp1.java",
            expected_vuln: VulnType::Xss,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import java.io.PrintWriter;
public class XssTp1 {
    public void render(HttpServletRequest request, HttpServletResponse response) throws Exception {
        String user = request.getParameter("user");
        PrintWriter out = response.getWriter();
        out.println("<h1>Hello " + user + "</h1>");
    }
}
"#,
        },
        BenchmarkCase {
            id: "XSS-KT-TP-02",
            category: "CWE-79 XSS",
            filename: "XssTp2.kt",
            expected_vuln: VulnType::Xss,
            is_vulnerable: true,
            source: r#"
fun renderHtml(call: ApplicationCall) {
    val bio = call.parameters["bio"]
    call.respondText("<div>$bio</div>", ContentType.Text.Html)
}
"#,
        },
        BenchmarkCase {
            id: "XSS-JAVA-TN-01",
            category: "CWE-79 XSS",
            filename: "XssTn1.java",
            expected_vuln: VulnType::Xss,
            is_vulnerable: false,
            source: r#"
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.http.ResponseEntity;
@RestController
public class XssTn1 {
    @GetMapping("/api/echo")
    public ResponseEntity<String> echo(@RequestParam String msg) {
        return ResponseEntity.ok(msg);
    }
}
"#,
        },
        BenchmarkCase {
            id: "XSS-KT-TN-02",
            category: "CWE-79 XSS",
            filename: "XssTn2.kt",
            expected_vuln: VulnType::Xss,
            is_vulnerable: false,
            source: r#"
import org.springframework.web.bind.annotation.RestController
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam
@RestController
class XssTn2 {
    @GetMapping("/api/greet")
    fun greet(@RequestParam name: String): String {
        return "Hello $name"
    }
}
"#,
        },
        // =====================================================================
        // 5. Weak Encryption Mode (CWE-327) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "CRYPTO-JAVA-TP-01",
            category: "CWE-327 Weak Cipher",
            filename: "CryptoTp1.java",
            expected_vuln: VulnType::WeakEncryptionMode,
            is_vulnerable: true,
            source: r#"
import javax.crypto.Cipher;
public class CryptoTp1 {
    public Cipher cipher() throws Exception {
        return Cipher.getInstance("AES/ECB/PKCS5Padding");
    }
}
"#,
        },
        BenchmarkCase {
            id: "CRYPTO-KT-TP-02",
            category: "CWE-327 Weak Cipher",
            filename: "CryptoTp2.kt",
            expected_vuln: VulnType::WeakEncryptionMode,
            is_vulnerable: true,
            source: r#"
import javax.crypto.Cipher
class CryptoTp2 {
    fun cipher(): Cipher = Cipher.getInstance("DES/ECB/PKCS5Padding")
}
"#,
        },
        BenchmarkCase {
            id: "CRYPTO-JAVA-TN-01",
            category: "CWE-327 Weak Cipher",
            filename: "CryptoTn1.java",
            expected_vuln: VulnType::WeakEncryptionMode,
            is_vulnerable: false,
            source: r#"
import javax.crypto.Cipher;
public class CryptoTn1 {
    public Cipher cipher() throws Exception {
        return Cipher.getInstance("AES/GCM/NoPadding");
    }
}
"#,
        },
        BenchmarkCase {
            id: "CRYPTO-KT-TN-02",
            category: "CWE-327 Weak Cipher",
            filename: "CryptoTn2.kt",
            expected_vuln: VulnType::WeakEncryptionMode,
            is_vulnerable: false,
            source: r#"
import javax.crypto.Cipher
class CryptoTn2 {
    fun cipher(): Cipher = Cipher.getInstance("AES/GCM/NoPadding")
}
"#,
        },
        // =====================================================================
        // 6. Weak Hash Algorithm (CWE-328) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "HASH-JAVA-TP-01",
            category: "CWE-328 Weak Hash",
            filename: "HashTp1.java",
            expected_vuln: VulnType::WeakHashAlgorithm,
            is_vulnerable: true,
            source: r#"
import java.security.MessageDigest;
public class HashTp1 {
    public MessageDigest digest() throws Exception {
        return MessageDigest.getInstance("MD5");
    }
}
"#,
        },
        BenchmarkCase {
            id: "HASH-KT-TP-02",
            category: "CWE-328 Weak Hash",
            filename: "HashTp2.kt",
            expected_vuln: VulnType::WeakHashAlgorithm,
            is_vulnerable: true,
            source: r#"
import java.security.MessageDigest
class HashTp2 {
    fun digest(): MessageDigest = MessageDigest.getInstance("SHA-1")
}
"#,
        },
        BenchmarkCase {
            id: "HASH-JAVA-TN-01",
            category: "CWE-328 Weak Hash",
            filename: "HashTn1.java",
            expected_vuln: VulnType::WeakHashAlgorithm,
            is_vulnerable: false,
            source: r#"
import java.security.MessageDigest;
public class HashTn1 {
    public MessageDigest digest() throws Exception {
        return MessageDigest.getInstance("SHA-256");
    }
}
"#,
        },
        BenchmarkCase {
            id: "HASH-KT-TN-02",
            category: "CWE-328 Weak Hash",
            filename: "HashTn2.kt",
            expected_vuln: VulnType::WeakHashAlgorithm,
            is_vulnerable: false,
            source: r#"
import java.security.MessageDigest
class HashTn2 {
    fun digest(): MessageDigest = MessageDigest.getInstance("SHA-256")
}
"#,
        },
        // =====================================================================
        // 7. Weak Random (CWE-330) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "RAND-JAVA-TP-01",
            category: "CWE-330 Weak Random",
            filename: "RandTp1.java",
            expected_vuln: VulnType::InsecureRandom,
            is_vulnerable: true,
            source: r#"
import java.util.Random;
public class RandTp1 {
    public long generateToken() {
        Random rng = new Random();
        return rng.nextLong();
    }
}
"#,
        },
        BenchmarkCase {
            id: "RAND-KT-TP-02",
            category: "CWE-330 Weak Random",
            filename: "RandTp2.kt",
            expected_vuln: VulnType::InsecureRandom,
            is_vulnerable: true,
            source: r#"
import java.util.Random
class RandTp2 {
    val authToken = Random().nextLong()
}
"#,
        },
        BenchmarkCase {
            id: "RAND-JAVA-TN-01",
            category: "CWE-330 Weak Random",
            filename: "RandTn1.java",
            expected_vuln: VulnType::InsecureRandom,
            is_vulnerable: false,
            source: r#"
import java.security.SecureRandom;
public class RandTn1 {
    public long generateToken() {
        SecureRandom rng = new SecureRandom();
        return rng.nextLong();
    }
}
"#,
        },
        BenchmarkCase {
            id: "RAND-KT-TN-02",
            category: "CWE-330 Weak Random",
            filename: "RandTn2.kt",
            expected_vuln: VulnType::InsecureRandom,
            is_vulnerable: false,
            source: r#"
import java.security.SecureRandom
class RandTn2 {
    val authToken = SecureRandom().nextLong()
}
"#,
        },
        // =====================================================================
        // 8. SSRF (CWE-918) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "SSRF-JAVA-TP-01",
            category: "CWE-918 SSRF",
            filename: "SsrfTp1.java",
            expected_vuln: VulnType::Ssrf,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.net.URL;
public class SsrfTp1 {
    public void fetch(HttpServletRequest request) throws Exception {
        String target = request.getParameter("url");
        URL u = new URL(target);
        u.openConnection();
    }
}
"#,
        },
        BenchmarkCase {
            id: "SSRF-KT-TP-02",
            category: "CWE-918 SSRF",
            filename: "SsrfTp2.kt",
            expected_vuln: VulnType::Ssrf,
            is_vulnerable: true,
            source: r#"
fun proxy(call: ApplicationCall, httpClient: HttpClient) {
    val target = call.parameters["target"]
    httpClient.get(target)
}
"#,
        },
        BenchmarkCase {
            id: "SSRF-JAVA-TN-01",
            category: "CWE-918 SSRF",
            filename: "SsrfTn1.java",
            expected_vuln: VulnType::Ssrf,
            is_vulnerable: false,
            source: r#"
import java.net.URL;
public class SsrfTn1 {
    public void fetch() throws Exception {
        URL u = new URL("https://api.example.com/health");
        u.openConnection();
    }
}
"#,
        },
        BenchmarkCase {
            id: "SSRF-KT-TN-02",
            category: "CWE-918 SSRF",
            filename: "SsrfTn2.kt",
            expected_vuln: VulnType::Ssrf,
            is_vulnerable: false,
            source: r#"
fun health(httpClient: HttpClient) {
    httpClient.get("https://api.example.com/health")
}
"#,
        },
        // =====================================================================
        // 9. Open Redirect (CWE-601) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "REDIR-JAVA-TP-01",
            category: "CWE-601 Open Redirect",
            filename: "RedirTp1.java",
            expected_vuln: VulnType::OpenRedirect,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
public class RedirTp1 {
    public void go(HttpServletRequest request, HttpServletResponse response) throws Exception {
        String next = request.getParameter("next");
        response.sendRedirect(next);
    }
}
"#,
        },
        BenchmarkCase {
            id: "REDIR-KT-TP-02",
            category: "CWE-601 Open Redirect",
            filename: "RedirTp2.kt",
            expected_vuln: VulnType::OpenRedirect,
            is_vulnerable: true,
            source: r#"
fun go(call: ApplicationCall) {
    val next = call.parameters["next"]
    call.respondRedirect(next)
}
"#,
        },
        BenchmarkCase {
            id: "REDIR-JAVA-TN-01",
            category: "CWE-601 Open Redirect",
            filename: "RedirTn1.java",
            expected_vuln: VulnType::OpenRedirect,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletResponse;
public class RedirTn1 {
    public void go(HttpServletResponse response) throws Exception {
        response.sendRedirect("/dashboard");
    }
}
"#,
        },
        BenchmarkCase {
            id: "REDIR-KT-TN-02",
            category: "CWE-601 Open Redirect",
            filename: "RedirTn2.kt",
            expected_vuln: VulnType::OpenRedirect,
            is_vulnerable: false,
            source: r#"
fun go(call: ApplicationCall) {
    call.respondRedirect("/home")
}
"#,
        },
        // =====================================================================
        // 10. Insecure Cookie (CWE-614) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "COOKIE-JAVA-TP-01",
            category: "CWE-614 Insecure Cookie",
            filename: "CookieTp1.java",
            expected_vuln: VulnType::InsecureCookie,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.Cookie;
public class CookieTp1 {
    public Cookie make() {
        Cookie c = new Cookie("sid", "value");
        c.setSecure(false);
        return c;
    }
}
"#,
        },
        BenchmarkCase {
            id: "COOKIE-KT-TP-02",
            category: "CWE-614 Insecure Cookie",
            filename: "CookieTp2.kt",
            expected_vuln: VulnType::InsecureCookie,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.Cookie
class CookieTp2 {
    fun make(cookie: Cookie) {
        cookie.secure = false
    }
}
"#,
        },
        BenchmarkCase {
            id: "COOKIE-JAVA-TN-01",
            category: "CWE-614 Insecure Cookie",
            filename: "CookieTn1.java",
            expected_vuln: VulnType::InsecureCookie,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.Cookie;
public class CookieTn1 {
    public Cookie make() {
        Cookie c = new Cookie("sid", "value");
        c.setSecure(true);
        c.setHttpOnly(true);
        return c;
    }
}
"#,
        },
        BenchmarkCase {
            id: "COOKIE-KT-TN-02",
            category: "CWE-614 Insecure Cookie",
            filename: "CookieTn2.kt",
            expected_vuln: VulnType::InsecureCookie,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.Cookie
class CookieTn2 {
    fun make(cookie: Cookie) {
        cookie.secure = true
        cookie.isHttpOnly = true
    }
}
"#,
        },
        // =====================================================================
        // 11. Insecure TLS (CWE-327) — Java & Kotlin
        // =====================================================================
        BenchmarkCase {
            id: "TLS-JAVA-TP-01",
            category: "CWE-327 Insecure TLS",
            filename: "TlsTp1.java",
            expected_vuln: VulnType::InsecureTls,
            is_vulnerable: true,
            source: r#"
import javax.net.ssl.SSLContext;
public class TlsTp1 {
    public SSLContext ctx() throws Exception {
        return SSLContext.getInstance("TLSv1");
    }
}
"#,
        },
        BenchmarkCase {
            id: "TLS-KT-TP-02",
            category: "CWE-327 Insecure TLS",
            filename: "TlsTp2.kt",
            expected_vuln: VulnType::InsecureTls,
            is_vulnerable: true,
            source: r#"
import javax.net.ssl.SSLContext
class TlsTp2 {
    fun ctx(): SSLContext = SSLContext.getInstance("SSLv3")
}
"#,
        },
        BenchmarkCase {
            id: "TLS-JAVA-TN-01",
            category: "CWE-327 Insecure TLS",
            filename: "TlsTn1.java",
            expected_vuln: VulnType::InsecureTls,
            is_vulnerable: false,
            source: r#"
import javax.net.ssl.SSLContext;
public class TlsTn1 {
    public SSLContext ctx() throws Exception {
        return SSLContext.getInstance("TLSv1.3");
    }
}
"#,
        },
        BenchmarkCase {
            id: "TLS-KT-TN-02",
            category: "CWE-327 Insecure TLS",
            filename: "TlsTn2.kt",
            expected_vuln: VulnType::InsecureTls,
            is_vulnerable: false,
            source: r#"
import javax.net.ssl.SSLContext
class TlsTn2 {
    fun ctx(): SSLContext = SSLContext.getInstance("TLSv1.3")
}
"#,
        },
        // =====================================================================
        // 12. LDAP Injection (CWE-90) — Java
        // =====================================================================
        BenchmarkCase {
            id: "LDAP-JAVA-TP-01",
            category: "CWE-90 LDAP Injection",
            filename: "LdapTp1.java",
            expected_vuln: VulnType::LdapInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.naming.directory.DirContext;
import javax.naming.directory.SearchControls;
public class LdapTp1 {
    public void search(HttpServletRequest request, DirContext ctx, SearchControls sc) throws Exception {
        String user = request.getParameter("user");
        ctx.search("ou=users,dc=example,dc=com", "(uid=" + user + ")", sc);
    }
}
"#,
        },
        BenchmarkCase {
            id: "LDAP-JAVA-TN-01",
            category: "CWE-90 LDAP Injection",
            filename: "LdapTn1.java",
            expected_vuln: VulnType::LdapInjection,
            is_vulnerable: false,
            source: r#"
import javax.naming.directory.DirContext;
import javax.naming.directory.SearchControls;
public class LdapTn1 {
    public void search(DirContext ctx, SearchControls sc) throws Exception {
        ctx.search("ou=users,dc=example,dc=com", "(objectClass=person)", sc);
    }
}
"#,
        },
        // =====================================================================
        // 13. Unsafe Deserialization (CWE-502) — Java
        // =====================================================================
        BenchmarkCase {
            id: "DESER-JAVA-TP-01",
            category: "CWE-502 Deserialization",
            filename: "DeserTp1.java",
            expected_vuln: VulnType::UnsafeDeserialization,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.io.ObjectInputStream;
public class DeserTp1 {
    public Object load(HttpServletRequest request) throws Exception {
        ObjectInputStream ois = new ObjectInputStream(request.getInputStream());
        return ois.readObject();
    }
}
"#,
        },
        BenchmarkCase {
            id: "DESER-JAVA-TN-01",
            category: "CWE-502 Deserialization",
            filename: "DeserTn1.java",
            expected_vuln: VulnType::UnsafeDeserialization,
            is_vulnerable: false,
            source: r#"
public class DeserTn1 {
    public String parseSafe(String raw) {
        return raw.trim();
    }
}
"#,
        },
        // =====================================================================
        // 14. XXE Injection (CWE-611) — Java
        // =====================================================================
        BenchmarkCase {
            id: "XXE-JAVA-TP-01",
            category: "CWE-611 XXE",
            filename: "XxeTp1.java",
            expected_vuln: VulnType::XxeInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.xml.parsers.DocumentBuilder;
import javax.xml.parsers.DocumentBuilderFactory;
public class XxeTp1 {
    public void parse(HttpServletRequest request) throws Exception {
        DocumentBuilderFactory dbf = DocumentBuilderFactory.newInstance();
        DocumentBuilder db = dbf.newDocumentBuilder();
        db.parse(request.getInputStream());
    }
}
"#,
        },
        BenchmarkCase {
            id: "XXE-JAVA-TN-01",
            category: "CWE-611 XXE",
            filename: "XxeTn1.java",
            expected_vuln: VulnType::XxeInjection,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.xml.parsers.DocumentBuilder;
import javax.xml.parsers.DocumentBuilderFactory;
public class XxeTn1 {
    public void parse(HttpServletRequest request) throws Exception {
        DocumentBuilderFactory dbf = DocumentBuilderFactory.newInstance();
        dbf.setFeature("http://apache.org/xml/features/disallow-doctype-decl", true);
        DocumentBuilder db = dbf.newDocumentBuilder();
        db.parse(request.getInputStream());
    }
}
"#,
        },
        // =====================================================================
        // 15. Advanced Dataflow, Sanitizers & Reassignment Precision
        // =====================================================================
        BenchmarkCase {
            id: "FLOW-JAVA-TP-01",
            category: "CWE-89 SQL Injection",
            filename: "FlowSqlTp1.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.sql.Statement;
public class FlowSqlTp1 {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        String raw = request.getParameter("q");
        String normalized = raw.trim().toLowerCase();
        StringBuilder sb = new StringBuilder("SELECT * FROM items WHERE tag = '");
        sb.append(normalized).append("'");
        stmt.executeQuery(sb.toString());
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-JAVA-TN-01",
            category: "CWE-89 SQL Injection",
            filename: "FlowSqlTn1.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.sql.Statement;
public class FlowSqlTn1 {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        String raw = request.getParameter("id");
        int parsed = Integer.parseInt(raw);
        stmt.executeQuery("SELECT * FROM items WHERE id = " + parsed);
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-JAVA-TN-02",
            category: "CWE-89 SQL Injection",
            filename: "FlowSqlTn2.java",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import java.sql.Statement;
public class FlowSqlTn2 {
    public void run(HttpServletRequest request, Statement stmt) throws Exception {
        String id = request.getParameter("id");
        id = "safe_constant";
        stmt.executeQuery("SELECT * FROM items WHERE id = '" + id + "'");
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-KT-TP-02",
            category: "CWE-89 SQL Injection",
            filename: "FlowSqlTp2.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement
class FlowSqlTp2 {
    fun run(@RequestParam raw: String?, stmt: Statement) {
        val cleaned = (raw ?: "guest").trim()
        cleaned.let {
            stmt.executeQuery("SELECT * FROM logs WHERE actor = '${it.lowercase()}'")
        }
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-KT-TN-03",
            category: "CWE-89 SQL Injection",
            filename: "FlowSqlTn3.kt",
            expected_vuln: VulnType::SqlInjection,
            is_vulnerable: false,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement
class FlowSqlTn3 {
    fun run(@RequestParam user: String, stmt: Statement) {
        stmt.executeQuery("SELECT * FROM users WHERE tag = '\$user'")
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-KT-TP-03",
            category: "CWE-78 Command Injection",
            filename: "FlowCmdTp3.kt",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: true,
            source: r#"
import org.springframework.web.bind.annotation.RequestParam
class FlowCmdTp3 {
    fun entry(@RequestParam host: String) {
        runShell("nslookup $host")
    }
    private fun runShell(cmd: String) {
        Runtime.getRuntime().exec(cmd)
    }
}
"#,
        },
        BenchmarkCase {
            id: "FLOW-JAVA-TP-04",
            category: "CWE-78 Command Injection",
            filename: "FlowCmdTp4.java",
            expected_vuln: VulnType::CommandInjection,
            is_vulnerable: true,
            source: r#"
import javax.servlet.http.HttpServletRequest;
public class FlowCmdTp4 {
    public void run(HttpServletRequest request) throws Exception {
        String arg = request.getParameter("arg");
        new ProcessBuilder("sh", "-c", arg).start();
    }
}
"#,
        },
        BenchmarkCase {
            id: "SAN-JAVA-TN-01",
            category: "CWE-22 Path Traversal",
            filename: "SanPathTn1.java",
            expected_vuln: VulnType::PathTraversal,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import org.apache.commons.io.FilenameUtils;
import java.io.File;
public class SanPathTn1 {
    public File open(HttpServletRequest request) {
        String raw = request.getParameter("file");
        String safe = FilenameUtils.getName(raw);
        return new File("/var/data/" + safe);
    }
}
"#,
        },
        BenchmarkCase {
            id: "SAN-JAVA-TN-02",
            category: "CWE-79 XSS",
            filename: "SanXssTn2.java",
            expected_vuln: VulnType::Xss,
            is_vulnerable: false,
            source: r#"
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import org.springframework.web.util.HtmlUtils;
public class SanXssTn2 {
    public void render(HttpServletRequest request, HttpServletResponse response) throws Exception {
        String raw = request.getParameter("bio");
        String safe = HtmlUtils.htmlEscape(raw);
        response.getWriter().println("<p>" + safe + "</p>");
    }
}
"#,
        },
    ]
}

#[test]
#[allow(clippy::cast_precision_loss)]
fn owasp_benchmark_precision_recall_youdens_j_and_latency() {
    let scanner = build_scanner();
    let cases = benchmark_cases();

    let mut tp = 0usize;
    let mut fp = 0usize;
    let mut tn = 0usize;
    let mut fn_count = 0usize;
    let mut misses: Vec<String> = Vec::new();
    let mut false_positives: Vec<String> = Vec::new();
    let mut per_cat: BTreeMap<&'static str, (usize, usize, usize, usize)> = BTreeMap::new();

    let started = Instant::now();
    for case in &cases {
        let findings = scanner.scan_source(case.source, Path::new(case.filename));
        let detected = findings.iter().any(|f| f.vuln_type == case.expected_vuln);
        let entry = per_cat.entry(case.category).or_insert((0, 0, 0, 0));

        match (case.is_vulnerable, detected) {
            (true, true) => {
                tp += 1;
                entry.0 += 1;
            }
            (true, false) => {
                fn_count += 1;
                entry.3 += 1;
                misses.push(format!(
                    "{} (expected {:?}, got {:?})",
                    case.id,
                    case.expected_vuln,
                    findings.iter().map(|f| f.vuln_type).collect::<Vec<_>>()
                ));
            }
            (false, true) => {
                fp += 1;
                entry.1 += 1;
                false_positives.push(format!("{} (unexpected {:?})", case.id, case.expected_vuln));
            }
            (false, false) => {
                tn += 1;
                entry.2 += 1;
            }
        }
    }
    let elapsed = started.elapsed();

    let tpr = tp as f64 / (tp + fn_count) as f64;
    let fpr = fp as f64 / (fp + tn) as f64;
    let youdens_j = tpr - fpr;
    let precision = if tp + fp > 0 {
        tp as f64 / (tp + fp) as f64
    } else {
        1.0
    };

    eprintln!(
        "\n=== Hyperion OWASP Benchmark Suite ({} cases in {:.1} ms) ===",
        cases.len(),
        elapsed.as_secs_f64() * 1000.0
    );
    for (cat, (c_tp, c_fp, c_tn, c_fn)) in &per_cat {
        eprintln!("  {cat:<26} TP={c_tp} FN={c_fn} FP={c_fp} TN={c_tn}");
    }
    eprintln!(
        "OVERALL: TP={tp} FN={fn_count} FP={fp} TN={tn} | TPR={:.1}% FPR={:.1}% Precision={:.1}% Youden's J={:.1}%",
        tpr * 100.0,
        fpr * 100.0,
        precision * 100.0,
        youdens_j * 100.0
    );
    if !misses.is_empty() {
        eprintln!("False Negatives: {misses:#?}");
    }
    if !false_positives.is_empty() {
        eprintln!("False Positives: {false_positives:#?}");
    }

    assert!(
        tpr >= 0.92,
        "OWASP Benchmark TPR regression: {:.1}% (misses: {misses:#?})",
        tpr * 100.0
    );
    assert!(
        fpr <= 0.05,
        "OWASP Benchmark FPR regression: {:.1}% (false positives: {false_positives:#?})",
        fpr * 100.0
    );
    assert!(
        youdens_j >= 0.90,
        "OWASP Benchmark Youden's J regression: {:.1}%",
        youdens_j * 100.0
    );
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "OWASP Benchmark latency regression: {:.2}s for {} files",
        elapsed.as_secs_f64(),
        cases.len()
    );
}
