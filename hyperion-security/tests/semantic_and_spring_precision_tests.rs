// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Integration tests for Phase 4:
//! - Real-world Spring template auto-escape correlation (Thymeleaf & FreeMarker)
//! - Centralized Spring Security `SecurityFilterChain` route correlation (Java & Kotlin DSL)
//! - Workspace semantic index: polymorphic Spring DI (`@Primary`, `@Qualifier`), transitive
//!   subclass hierarchy, fluent `Optional`/`Stream` pipelines with method references & lambdas
//! - Cross-language Java <-> Kotlin taint sinks and sanitizers
//! - Kotlin SAST parity: test-context suppression, constant `if`/`when` dead-branch pruning,
//!   and element-/key-precise `mutableListOf` / `mutableMapOf`.

use hyperion_security::finding::{Finding, VulnType};
use hyperion_security::{ScanConfig, SecurityScanner};
use std::path::Path;

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    std::fs::write(full, content).expect("write fixture file");
}

fn findings_of(findings: &[Finding], kind: VulnType) -> Vec<&Finding> {
    findings.iter().filter(|f| f.vuln_type == kind).collect()
}

// =============================================================================
// 1. Thymeleaf & FreeMarker Template Auto-Escape Correlation
// =============================================================================

#[test]
fn thymeleaf_auto_escaped_model_attribute_suppresses_xss_while_utext_reports_template_line() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/resources/templates/owners/ownerDetails.html",
        r#"<!DOCTYPE html>
<html xmlns:th="http://www.thymeleaf.org">
<body>
  <h2 th:text="${ownerName}">Owner</h2>
  <p>Welcome [[${greeting}]]</p>
  <div th:utext="${rawBio}">Bio</div>
</body>
</html>
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/OwnerController.java",
        r#"package app;

import org.springframework.stereotype.Controller;
import org.springframework.ui.Model;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RequestParam;

@Controller
public class OwnerController {
    @GetMapping("/owners/safe")
    public String showSafe(@RequestParam String name, @RequestParam String greet, Model model) {
        model.addAttribute("ownerName", name);
        model.addAttribute("greeting", greet);
        return "owners/ownerDetails";
    }

    @GetMapping("/owners/unsafe")
    public String showUnsafe(@RequestParam String bio, Model model) {
        model.addAttribute("rawBio", bio);
        return "owners/ownerDetails";
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let xss = findings_of(&findings, VulnType::Xss);

    assert_eq!(
        xss.len(),
        1,
        "only th:utext attribute should trigger XSS; th:text and [[${{...}}]] must be suppressed: {xss:?}"
    );
    assert!(
        xss[0].message.contains("th:utext") && xss[0].message.contains("ownerDetails.html:6"),
        "expected template file & line in XSS message, got: {}",
        xss[0].message
    );
    assert!(
        xss[0]
            .sink_location
            .as_ref()
            .is_some_and(|loc| loc.file.ends_with("ownerDetails.html") && loc.line == 6),
        "expected sink_location at ownerDetails.html:6, got: {:?}",
        xss[0].sink_location
    );
}

#[test]
fn freemarker_ftlh_auto_escaped_suppresses_xss_while_no_esc_flags() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/resources/templates/profile.ftlh",
        r#"<html>
<body>
  <h1>${safeTitle}</h1>
  <div>${rawHtml?no_esc}</div>
</body>
</html>
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/ProfileController.java",
        r#"package app;

import org.springframework.stereotype.Controller;
import org.springframework.ui.Model;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RequestParam;

@Controller
public class ProfileController {
    @GetMapping("/profile")
    public String profile(@RequestParam String title, @RequestParam String html, Model model) {
        model.addAttribute("safeTitle", title);
        model.addAttribute("rawHtml", html);
        return "profile";
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let xss = findings_of(&findings, VulnType::Xss);

    assert_eq!(
        xss.len(),
        1,
        "expected only ?no_esc FreeMarker attribute to trigger XSS: {xss:?}"
    );
    assert!(
        xss[0].message.contains("?no_esc") && xss[0].message.contains("profile.ftlh:4"),
        "expected ?no_esc and profile.ftlh:4 in message, got: {}",
        xss[0].message
    );
}

// =============================================================================
// 2. Centralized Spring Security `SecurityFilterChain` Route Correlation
// =============================================================================

#[test]
fn spring_security_java_lambda_dsl_correlates_access_control_and_idor() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/java/app/SecurityConfig.java",
        r#"package app;

import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;
import org.springframework.security.config.annotation.web.builders.HttpSecurity;
import org.springframework.security.web.SecurityFilterChain;

@Configuration
public class SecurityConfig {
    @Bean
    public SecurityFilterChain filterChain(HttpSecurity http) throws Exception {
        http.authorizeHttpRequests(auth -> auth
            .requestMatchers("/api/admin/**").hasRole("ADMIN")
            .requestMatchers("/api/public/**").permitAll()
            .requestMatchers("/api/orders/**").authenticated()
            .anyRequest().authenticated()
        );
        return http.build();
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/OrderController.java",
        r#"package app;

import org.springframework.web.bind.annotation.*;

@RestController
@RequestMapping("/api")
public class OrderController {
    private OrderRepository orderRepository;

    @DeleteMapping("/admin/orders/{id}")
    public void deleteAdminOrder(@PathVariable Long id) {
        orderRepository.deleteById(id);
    }

    @GetMapping("/orders/{id}")
    public Object getOrder(@PathVariable Long id) {
        return orderRepository.findById(id);
    }

    @DeleteMapping("/public/orders/{id}")
    public void deletePublicOrder(@PathVariable Long id) {
        orderRepository.deleteById(id);
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let mac = findings_of(&findings, VulnType::MissingAccessControl);
    let idor = findings_of(&findings, VulnType::Idor);

    // Only `/api/public/orders/{id}` should trigger MissingAccessControl (both `/api/admin/**`
    // and `/api/orders/**` are protected by SecurityFilterChain).
    assert_eq!(
        mac.len(),
        1,
        "only permitAll route should trigger MissingAccessControl: {mac:?}"
    );
    assert!(
        mac[0].message.contains("/api/public/orders/{id}") && mac[0].message.contains("permitAll"),
        "expected /api/public/orders/{{id}} with permitAll() note, got: {}",
        mac[0].message
    );

    // `/api/admin/**` has `.hasRole("ADMIN")` -> IDOR suppressed.
    assert!(
        !idor
            .iter()
            .any(|f| f.source_location.line == 10 || f.source_location.line == 11),
        "ADMIN route should suppress IDOR: {idor:?}"
    );

    // `/api/orders/{id}` has `.authenticated()` -> MissingAccessControl suppressed, IDOR kept!
    assert!(
        idor.iter().any(|f| f.code_snippet.contains("getOrder")
            || f.message.contains("getOrder")
            || f.source_location.line == 16),
        "authenticated route must still flag IDOR (authentication != ownership): {idor:?}"
    );
}

#[test]
fn spring_security_kotlin_dsl_suppresses_role_protected_java_endpoint() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/kotlin/app/SecurityConfig.kt",
        r#"package app

import org.springframework.context.annotation.Bean
import org.springframework.context.annotation.Configuration
import org.springframework.security.config.annotation.web.builders.HttpSecurity
import org.springframework.security.config.annotation.web.invoke
import org.springframework.security.web.SecurityFilterChain

@Configuration
class SecurityConfig {
    @Bean
    fun filterChain(http: HttpSecurity): SecurityFilterChain {
        http {
            authorizeHttpRequests {
                authorize("/internal/users/**", hasRole("ADMIN"))
                authorize(anyRequest, authenticated)
            }
        }
        return http.build()
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/AdminUserController.java",
        r#"package app;

import org.springframework.web.bind.annotation.*;

@RestController
public class AdminUserController {
    private UserRepository userRepository;

    @DeleteMapping("/internal/users/{id}")
    public void purgeUser(@PathVariable Long id) {
        userRepository.deleteById(id);
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    assert!(
        findings_of(&findings, VulnType::MissingAccessControl).is_empty(),
        "Kotlin SecurityFilterChain DSL hasRole(ADMIN) should suppress MissingAccessControl: {findings:?}"
    );
    assert!(
        findings_of(&findings, VulnType::Idor).is_empty(),
        "Kotlin SecurityFilterChain DSL hasRole(ADMIN) should suppress IDOR: {findings:?}"
    );
}

// =============================================================================
// 3. Polymorphic Spring DI (`@Primary`, `@Qualifier`) — Sinks & Sanitizers
// =============================================================================

#[test]
fn spring_di_primary_and_qualifier_resolve_polymorphic_sinks_and_sanitizers() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/java/app/UserRepo.java",
        r#"package app;
public interface UserRepo {
    void findByName(String name) throws Exception;
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/UnsafeJdbcUserRepo.java",
        r#"package app;

import java.sql.Connection;
import java.sql.Statement;
import org.springframework.context.annotation.Primary;
import org.springframework.stereotype.Repository;

@Repository("unsafeRepo")
@Primary
public class UnsafeJdbcUserRepo implements UserRepo {
    private Connection conn;

    @Override
    public void findByName(String name) throws Exception {
        Statement st = conn.createStatement();
        st.executeQuery("SELECT * FROM users WHERE name = '" + name + "'");
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/SafePreparedUserRepo.java",
        r#"package app;

import java.sql.Connection;
import java.sql.PreparedStatement;
import org.springframework.stereotype.Repository;

@Repository("safeRepo")
public class SafePreparedUserRepo implements UserRepo {
    private Connection conn;

    @Override
    public void findByName(String name) throws Exception {
        PreparedStatement ps = conn.prepareStatement("SELECT * FROM users WHERE name = ?");
        ps.setString(1, name);
        ps.executeQuery();
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/HtmlCleaner.java",
        r#"package app;
public interface HtmlCleaner {
    String clean(String input);
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/OwaspHtmlCleaner.java",
        r#"package app;

import org.springframework.stereotype.Component;
import org.springframework.web.util.HtmlUtils;

@Component
public class OwaspHtmlCleaner implements HtmlCleaner {
    @Override
    public String clean(String input) {
        return HtmlUtils.htmlEscape(input);
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/SearchController.java",
        r#"package app;

import java.io.PrintWriter;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.beans.factory.annotation.Qualifier;
import org.springframework.stereotype.Controller;

@Controller
public class SearchController {
    @Autowired
    private UserRepo primaryRepo;

    @Autowired
    @Qualifier("safeRepo")
    private UserRepo safeRepo;

    @Autowired
    private HtmlCleaner htmlCleaner;

    public void unsafeSearch(HttpServletRequest req) throws Exception {
        String q = req.getParameter("q");
        primaryRepo.findByName(q);
    }

    public void safeSearch(HttpServletRequest req) throws Exception {
        String q = req.getParameter("q");
        safeRepo.findByName(q);
    }

    public void renderClean(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String raw = req.getParameter("msg");
        String safe = htmlCleaner.clean(raw);
        PrintWriter out = resp.getWriter();
        out.println(safe);
    }
}
"#,
    );

    let config = ScanConfig::default().with_interprocedural(true);
    let findings = SecurityScanner::new(config).scan_directory(dir.path());
    let sql = findings_of(&findings, VulnType::SqlInjection);
    let xss = findings_of(&findings, VulnType::Xss);

    // `@Primary` UnsafeJdbcUserRepo is triggered; `@Qualifier("safeRepo")` is clean.
    assert_eq!(
        sql.len(),
        1,
        "only @Primary UnsafeJdbcUserRepo should be flagged, not @Qualifier(\"safeRepo\"): {sql:?}"
    );
    assert!(
        sql[0]
            .source_location
            .file
            .ends_with("UnsafeJdbcUserRepo.java"),
        "expected sink location in UnsafeJdbcUserRepo.java, got: {:?}",
        sql[0].source_location
    );

    // Polymorphic sanitizer interface `HtmlCleaner` -> `OwaspHtmlCleaner` cleans XSS taint!
    assert!(
        xss.is_empty(),
        "polymorphic HtmlCleaner -> OwaspHtmlCleaner should sanitize XSS: {xss:?}"
    );
}

// =============================================================================
// 4. Transitive Subclass Hierarchy Inheritance (Sources & Sinks)
// =============================================================================

#[test]
fn custom_subclass_hierarchy_inherits_servlet_source_and_jdbc_sink() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/java/app/CustomRequest.java",
        r#"package app;
import javax.servlet.http.HttpServletRequestWrapper;
public class CustomRequest extends HttpServletRequestWrapper {}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/CustomJdbc.java",
        r#"package app;
import org.springframework.jdbc.core.JdbcTemplate;
public class CustomJdbc extends JdbcTemplate {}
"#,
    );

    write_file(
        dir.path(),
        "src/main/java/app/HierarchyHandler.java",
        r#"package app;
public class HierarchyHandler {
    private CustomJdbc jdbc;

    public void run(CustomRequest req) {
        String id = req.getParameter("id");
        jdbc.execute("DELETE FROM items WHERE id = " + id);
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let sql = findings_of(&findings, VulnType::SqlInjection);
    assert_eq!(
        sql.len(),
        1,
        "CustomRequest (extends HttpServletRequestWrapper) -> CustomJdbc (extends JdbcTemplate) must be detected: {sql:?}"
    );
}

// =============================================================================
// 5. Cross-Language Java <-> Kotlin Taint Sinks & Sanitizers
// =============================================================================

#[test]
fn cross_language_java_and_kotlin_sinks_and_sanitizers() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    // Kotlin @Service with SQLi sink + HTML sanitizer
    write_file(
        dir.path(),
        "src/main/kotlin/app/KotlinUserService.kt",
        r#"package app

import java.sql.Connection
import org.springframework.stereotype.Service
import org.springframework.web.util.HtmlUtils

@Service
class KotlinUserService(private val conn: Connection) {
    fun lookupUser(username: String) {
        val stmt = conn.createStatement()
        stmt.executeQuery("SELECT * FROM users WHERE username = '$username'")
    }

    fun sanitizeHtml(raw: String): String {
        return HtmlUtils.htmlEscape(raw)
    }
}
"#,
    );

    // Java Controller calling Kotlin service (one SQLi, one sanitized XSS)
    write_file(
        dir.path(),
        "src/main/java/app/JavaWebController.java",
        r#"package app;

import java.io.PrintWriter;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.stereotype.Controller;

@Controller
public class JavaWebController {
    @Autowired
    private KotlinUserService kotlinService;

    public void find(HttpServletRequest req) {
        String user = req.getParameter("user");
        kotlinService.lookupUser(user);
    }

    public void render(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String bio = req.getParameter("bio");
        String safe = kotlinService.sanitizeHtml(bio);
        PrintWriter out = resp.getWriter();
        out.println(safe);
    }
}
"#,
    );

    // Java Repository with SQLi sink + HTML sanitizer
    write_file(
        dir.path(),
        "src/main/java/app/JavaOrderRepo.java",
        r#"package app;

import java.sql.Connection;
import java.sql.Statement;
import org.springframework.stereotype.Repository;
import org.springframework.web.util.HtmlUtils;

@Repository
public class JavaOrderRepo {
    private Connection conn;

    public void findOrder(String orderId) throws Exception {
        Statement st = conn.createStatement();
        st.executeQuery("SELECT * FROM orders WHERE id = " + orderId);
    }

    public String cleanForHtml(String raw) {
        return HtmlUtils.htmlEscape(raw);
    }
}
"#,
    );

    // Kotlin Controller calling Java Repository (one SQLi, one sanitized XSS)
    write_file(
        dir.path(),
        "src/main/kotlin/app/KotlinOrderController.kt",
        r#"package app

import javax.servlet.http.HttpServletResponse
import org.springframework.stereotype.Controller
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam

@Controller
class KotlinOrderController(private val repo: JavaOrderRepo) {
    @GetMapping("/orders")
    fun getOrder(@RequestParam orderId: String) {
        repo.findOrder(orderId)
    }

    @GetMapping("/orders/render")
    fun renderOrder(@RequestParam note: String, resp: HttpServletResponse) {
        val safe = repo.cleanForHtml(note)
        resp.writer.println(safe)
    }
}
"#,
    );

    let config = ScanConfig::default().with_interprocedural(true);
    let findings = SecurityScanner::new(config).scan_directory(dir.path());
    let sql = findings_of(&findings, VulnType::SqlInjection);
    let xss = findings_of(&findings, VulnType::Xss);

    assert!(
        sql.iter()
            .any(|f| f.source_location.file.ends_with("KotlinUserService.kt")),
        "expected Java -> Kotlin SQLi finding pointing to KotlinUserService.kt: {sql:?}"
    );
    assert!(
        sql.iter()
            .any(|f| f.source_location.file.ends_with("JavaOrderRepo.java")),
        "expected Kotlin -> Java SQLi finding pointing to JavaOrderRepo.java: {sql:?}"
    );
    assert!(
        xss.is_empty(),
        "cross-language Java <-> Kotlin HTML sanitizers must suppress XSS: {xss:?}"
    );
}

// =============================================================================
// 6. Fluent `Optional` & Java `Stream` Pipelines (Method References & Lambdas)
// =============================================================================

#[test]
fn fluent_optional_and_stream_propagate_taint_and_honor_sanitizer_method_refs() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/java/app/FluentController.java",
        r#"package app;

import java.io.PrintWriter;
import java.util.List;
import java.util.Optional;
import java.util.stream.Collectors;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import org.springframework.web.util.HtmlUtils;

public class FluentController {
    public void unsafeOptional(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String tainted = Optional.ofNullable(req.getParameter("q"))
            .map(String::trim)
            .orElse("default");
        PrintWriter out = resp.getWriter();
        out.println(tainted);
    }

    public void safeOptionalMethodRef(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String safe = Optional.ofNullable(req.getParameter("q"))
            .map(HtmlUtils::htmlEscape)
            .orElse("default");
        PrintWriter out = resp.getWriter();
        out.println(safe);
    }

    public void safeStreamLambda(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String safe = List.of(req.getParameter("q"))
            .stream()
            .map(s -> HtmlUtils.htmlEscape(s))
            .collect(Collectors.joining(","));
        PrintWriter out = resp.getWriter();
        out.println(safe);
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let xss = findings_of(&findings, VulnType::Xss);

    assert_eq!(
        xss.len(),
        1,
        "only unsafeOptional should fire; HtmlUtils::htmlEscape and lambda sanitizer must suppress XSS: {xss:?}"
    );
    assert_eq!(
        xss[0].source_location.line, 17,
        "expected XSS on line 17 (unsafeOptional), got: {:?}",
        xss[0].source_location
    );
}

// =============================================================================
// 7. Kotlin SAST Parity: Test Context, Constant Branch Pruning, Precise Collections
// =============================================================================

#[test]
fn kotlin_test_context_suppresses_hardcoded_secret_while_production_flags() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/test/kotlin/app/KweetApplicationTest.kt",
        r#"package app

class KweetApplicationTest {
    fun testLogin() {
        val password = "SuperSecretTestPassword123!"
    }
}
"#,
    );

    write_file(
        dir.path(),
        "src/main/kotlin/app/ProdAuthConfig.kt",
        r#"package app

class ProdAuthConfig {
    val apiSecretKey = "live_prod_secret_987654321"
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let secrets = findings_of(&findings, VulnType::HardcodedSecret);

    assert_eq!(
        secrets.len(),
        1,
        "only production Kotlin secret should be reported, test fixture suppressed: {secrets:?}"
    );
    assert!(
        secrets[0]
            .source_location
            .file
            .ends_with("ProdAuthConfig.kt"),
        "expected ProdAuthConfig.kt, got: {:?}",
        secrets[0].source_location
    );
}

#[test]
fn kotlin_constant_if_and_when_prune_dead_branches_and_precise_collections_track_slots() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    write_file(
        dir.path(),
        "src/main/kotlin/app/PrecisionController.kt",
        r#"package app

import java.sql.Connection
import org.springframework.stereotype.Controller
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam

@Controller
class PrecisionController(private val conn: Connection) {
    @GetMapping("/safe-branches")
    fun safeBranches(@RequestParam user: String) {
        val flag = 10 + 5
        val chosen = if (flag > 20) user else "safe_default"
        val mode = "readonly"
        val query = when (mode) {
            "readonly" -> "SELECT 1"
            else -> "SELECT * FROM users WHERE name = '$user'"
        }
        val st = conn.createStatement()
        st.executeQuery("SELECT * FROM t WHERE a = '$chosen'")
        st.executeQuery(query)
    }

    @GetMapping("/safe-collections")
    fun safeCollections(@RequestParam user: String) {
        val list = mutableListOf("safe_item", user)
        val safeElem = list[0]
        val map = mutableMapOf("ok" to "constant", "bad" to user)
        val safeVal = map["ok"]
        val st = conn.createStatement()
        st.executeQuery("SELECT * FROM t WHERE x = '$safeElem'")
        st.executeQuery("SELECT * FROM t WHERE y = '$safeVal'")
    }

    @GetMapping("/unsafe-collections")
    fun unsafeCollections(@RequestParam user: String) {
        val list = mutableListOf("safe_item", user)
        val taintedElem = list[1]
        val st = conn.createStatement()
        st.executeQuery("SELECT * FROM t WHERE z = '$taintedElem'")
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default()).scan_directory(dir.path());
    let sql = findings_of(&findings, VulnType::SqlInjection);

    assert_eq!(
        sql.len(),
        1,
        "only unsafeCollections (list[1]) should trigger SQLi; dead if/when branches and safe collection slots must be clean: {sql:?}"
    );
    assert_eq!(
        sql[0].source_location.line, 40,
        "expected SQLi on line 40 (unsafeCollections), got: {:?}",
        sql[0].source_location
    );
}

#[test]
fn cross_file_sanitized_helper_does_not_false_positive_or_panic_on_longer_helper_file() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    // Pad the helper file well past the caller file's line count to verify `is_suppressed`
    // and `anchor_findings` never index cross-file line numbers into the caller's source.
    let padding = "// padding line\n".repeat(120);
    let helper_src = format!(
        r#"package app;

import java.io.IOException;
import java.io.PrintWriter;
import java.sql.Connection;
import java.sql.Statement;
import javax.servlet.http.HttpServletResponse;
import org.owasp.esapi.ESAPI;

public class ResponseAndDbHelper {{
{padding}
    public static void printSafe(String sql, HttpServletResponse response) throws IOException {{
        PrintWriter out = response.getWriter();
        out.write("Results for query: " + ESAPI.encoder().encodeForHTML(sql));
    }}

    public static void executeRaw(Connection conn, String sql) throws Exception {{
        Statement stmt = conn.createStatement();
        stmt.executeUpdate(sql);
    }}
}}
"#
    );
    write_file(
        dir.path(),
        "src/main/java/app/ResponseAndDbHelper.java",
        &helper_src,
    );

    write_file(
        dir.path(),
        "src/main/java/app/ShortCallerServlet.java",
        r#"package app;

import java.sql.Connection;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;

public class ShortCallerServlet {
    private Connection conn;

    public void handle(HttpServletRequest req, HttpServletResponse resp) throws Exception {
        String sql = "SELECT * FROM users WHERE name = '" + req.getParameter("u") + "'";
        ResponseAndDbHelper.executeRaw(conn, sql);
        ResponseAndDbHelper.printSafe(sql, resp);
    }
}
"#,
    );

    let findings = SecurityScanner::new(ScanConfig::default().with_interprocedural(true))
        .scan_directory(dir.path());
    let xss = findings_of(&findings, VulnType::Xss);
    let sqli = findings_of(&findings, VulnType::SqlInjection);

    assert!(
        xss.is_empty(),
        "printSafe encodes sql with ESAPI.encoder().encodeForHTML and must not produce XSS: {xss:?}"
    );
    assert!(
        !sqli.is_empty(),
        "executeRaw passes unsanitized sql to stmt.executeUpdate on line >130 and must be detected without panicking: {findings:?}"
    );
}
