// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end tests for bytecode-derived library taint summaries and transitive JAR sinks.

use hyperion_bytecode::java_producer::JavaBytecodeProducer;
use hyperion_bytecode::producer::{BytecodeProducer, CompilationContext};
use hyperion_security::{ScanConfig, SecurityScanner, VulnType};
use std::path::Path;

fn compile_library_classes(source: &str, file_name: &str) -> Vec<(String, Vec<u8>)> {
    let producer = JavaBytecodeProducer::new();
    let ctx = CompilationContext::default();
    let _ = producer
        .compile(source, file_name, &ctx)
        .expect("compile library java");
    producer
        .produce_all_classes()
        .expect("produce compiled classes")
}

#[test]
fn catches_transitive_sql_injection_through_compiled_library_without_yaml_rules() {
    let library_java = r#"
        import java.sql.Statement;

        public class LegacyDb {
            public static void runRaw(Statement stmt, String sql) throws Exception {
                stmt.executeQuery(sql);
            }

            public static void findUserByName(Statement stmt, String userName) throws Exception {
                String q = "SELECT * FROM users WHERE name = '" + userName + "'";
                runRaw(stmt, q);
            }
        }
    "#;
    let classes = compile_library_classes(library_java, "LegacyDb.java");
    let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();

    let app_java = r#"
        import java.sql.Statement;
        import javax.servlet.http.HttpServletRequest;

        public class UserController {
            public void handle(HttpServletRequest request, Statement stmt) throws Exception {
                String user = request.getParameter("user");
                LegacyDb.findUserByName(stmt, user);
            }
        }
    "#;

    // Without bytecode summaries, LegacyDb.findUserByName is completely unknown.
    let baseline_scanner = SecurityScanner::new(ScanConfig::default());
    let baseline_findings =
        baseline_scanner.scan_source(app_java, Path::new("UserController.java"));
    assert!(
        !baseline_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "baseline scanner should not know about unknown library sink LegacyDb.findUserByName"
    );

    // With bytecode ingestion, Hyperion discovers the transitive SQL sink automatically.
    let mut scanner = SecurityScanner::new(ScanConfig::default());
    let stats = scanner.load_class_bytes(&slices);
    assert_eq!(stats.classes_analyzed, 1);
    assert!(
        stats.transitive_sinks_discovered >= 2,
        "expected both runRaw and findUserByName sinks, got {stats:?}"
    );

    let findings = scanner.scan_source(app_java, Path::new("UserController.java"));
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected SQL injection via bytecode-discovered transitive sink, got: {findings:?}"
    );
}

#[test]
fn eliminates_false_positives_using_exact_bytecode_method_summaries() {
    let library_java = r#"
        public class AuditLib {
            public static String constantTag(String untrusted) {
                return "AUDIT_OK";
            }

            public static String pickSecond(String ignored, String chosen) {
                return chosen;
            }
        }
    "#;
    let classes = compile_library_classes(library_java, "AuditLib.java");
    let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();

    let mut scanner = SecurityScanner::new(ScanConfig::default());
    let stats = scanner.load_class_bytes(&slices);
    assert!(stats.methods_summarized >= 2);

    // Safe call: untrusted input is discarded by constantTag() and by pickSecond()'s arg 0.
    let safe_java = r#"
        import java.sql.Statement;
        import javax.servlet.http.HttpServletRequest;

        public class SafeController {
            public void handle(HttpServletRequest request, Statement stmt) throws Exception {
                String user = request.getParameter("user");
                String tag = AuditLib.constantTag(user);
                String chosen = AuditLib.pickSecond(user, "fixed_col");
                stmt.executeQuery("SELECT " + chosen + " FROM logs WHERE tag = '" + tag + "'");
            }
        }
    "#;
    let safe_findings = scanner.scan_source(safe_java, Path::new("SafeController.java"));
    assert!(
        !safe_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected 0 SQLi false positives with exact bytecode summaries, got: {safe_findings:?}"
    );

    // Vulnerable call: untrusted input passed as arg 1 to pickSecond() DOES flow out.
    let vuln_java = r#"
        import java.sql.Statement;
        import javax.servlet.http.HttpServletRequest;

        public class VulnController {
            public void handle(HttpServletRequest request, Statement stmt) throws Exception {
                String user = request.getParameter("user");
                String chosen = AuditLib.pickSecond("ignored", user);
                stmt.executeQuery("SELECT * FROM users WHERE name = '" + chosen + "'");
            }
        }
    "#;
    let vuln_findings = scanner.scan_source(vuln_java, Path::new("VulnController.java"));
    assert!(
        vuln_findings
            .iter()
            .any(|f| f.vuln_type == VulnType::SqlInjection),
        "expected SQLi when tainted arg flows through pickSecond arg 1, got: {vuln_findings:?}"
    );
}

#[test]
fn catches_command_injection_and_path_traversal_through_compiled_library_wrappers() {
    let library_java = r#"
        import java.io.File;
        import java.lang.Runtime;

        public class SysWrapper {
            public static void runShell(Runtime rt, String cmd) throws Exception {
                rt.exec(cmd);
            }

            public static File resolveUpload(String name) {
                return new File(name);
            }
        }
    "#;
    let classes = compile_library_classes(library_java, "SysWrapper.java");
    let slices: Vec<&[u8]> = classes.iter().map(|(_, b)| b.as_slice()).collect();

    let mut scanner = SecurityScanner::new(ScanConfig::default());
    let stats = scanner.load_class_bytes(&slices);
    assert!(stats.transitive_sinks_discovered >= 2);

    let app_java = r#"
        import javax.servlet.http.HttpServletRequest;

        public class OpsController {
            public void run(HttpServletRequest req, Runtime rt) throws Exception {
                String cmd = req.getParameter("cmd");
                String file = req.getParameter("file");
                SysWrapper.runShell(rt, cmd);
                SysWrapper.resolveUpload(file);
            }
        }
    "#;
    let findings = scanner.scan_source(app_java, Path::new("OpsController.java"));
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::CommandInjection),
        "expected CommandInjection via SysWrapper.runShell, got: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.vuln_type == VulnType::PathTraversal),
        "expected PathTraversal via SysWrapper.resolveUpload, got: {findings:?}"
    );
}
