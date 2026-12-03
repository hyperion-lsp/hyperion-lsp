// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

use hyperion_security::{ScanConfig, SecurityScanner, Severity, VulnType};
use std::path::Path;

const fn sql_injection_source() -> &'static str {
    r#"
public class UserRepository {
    public void query(@RequestParam String name) {
        String sql = "SELECT * FROM users WHERE name = '" + name + "'";
        em.createQuery(sql);
    }
}
"#
}

#[test]
fn test_test_path_severity_downgrade() {
    let scanner = SecurityScanner::new(ScanConfig::default().with_min_severity(Severity::Info));
    let findings = scanner.scan_source(
        sql_injection_source(),
        Path::new("src/test/java/UserRepositoryTest.java"),
    );

    let finding = findings
        .iter()
        .find(|f| f.vuln_type == VulnType::SqlInjection)
        .expect("Expected SQL injection finding");
    assert_eq!(finding.severity, Severity::Info);
}

#[test]
fn test_internal_path_severity_downgrade() {
    let scanner = SecurityScanner::new(ScanConfig::default().with_min_severity(Severity::Info));
    let findings = scanner.scan_source(
        sql_injection_source(),
        Path::new("src/internal/UserRepository.java"),
    );

    let finding = findings
        .iter()
        .find(|f| f.vuln_type == VulnType::SqlInjection)
        .expect("Expected SQL injection finding");
    assert_eq!(finding.severity, Severity::High);
}

#[test]
fn test_deprecated_severity_downgrade() {
    let source = r#"
@Deprecated
public class UserRepository {
    public void query(@RequestParam String name) {
        String sql = "SELECT * FROM users WHERE name = '" + name + "'";
        em.createQuery(sql);
    }
}
"#;

    let scanner = SecurityScanner::new(ScanConfig::default().with_min_severity(Severity::Info));
    let findings = scanner.scan_source(source, Path::new("UserRepository.java"));

    let finding = findings
        .iter()
        .find(|f| f.vuln_type == VulnType::SqlInjection)
        .expect("Expected SQL injection finding");
    assert_eq!(finding.severity, Severity::Info);
}

#[test]
fn test_deprecated_comment_and_sibling_method_do_not_downgrade_active_method() {
    let source = r#"
// Note: old helper is deprecated and scheduled for removal
public class UserRepository {
    @Deprecated
    public void legacyQuery(@RequestParam String name) {
        String sql = "SELECT * FROM legacy WHERE name = '" + name + "'";
        em.createQuery(sql);
    }

    public void activeQuery(@RequestParam String name) {
        String sql = "SELECT * FROM users WHERE name = '" + name + "'";
        em.createQuery(sql);
    }
}
"#;

    let scanner = SecurityScanner::new(ScanConfig::default().with_min_severity(Severity::Info));
    let findings = scanner.scan_source(source, Path::new("UserRepository.java"));
    let sql_findings: Vec<_> = findings
        .iter()
        .filter(|f| f.vuln_type == VulnType::SqlInjection)
        .collect();
    assert_eq!(
        sql_findings.len(),
        2,
        "Expected both SQL injection findings"
    );

    let legacy = sql_findings
        .iter()
        .find(|f| f.source_location.line <= 8)
        .expect("Expected finding in @Deprecated legacyQuery");
    let active = sql_findings
        .iter()
        .find(|f| f.source_location.line >= 10)
        .expect("Expected finding in activeQuery");

    assert_eq!(legacy.severity, Severity::Info);
    assert_ne!(
        active.severity,
        Severity::Info,
        "Non-deprecated method must not be downgraded by a comment or sibling @Deprecated method"
    );
}
