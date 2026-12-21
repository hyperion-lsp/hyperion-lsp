// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Console output is not an HTML context.
//!
//! `System.out` reaches the sink registry through its field name `out`, which
//! is also the usual name of a servlet `PrintWriter`. Only the writer may be
//! reported as cross-site scripting.

use hyperion_security::{Finding, ScanConfig, SecurityScanner, VulnType};
use tempfile::TempDir;

fn scan_java_code(source: &str) -> Vec<Finding> {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("Test.java");
    std::fs::write(&file_path, source).unwrap();
    SecurityScanner::new(ScanConfig::default()).scan_file(&file_path)
}

fn xss_findings(findings: &[Finding]) -> Vec<&Finding> {
    findings
        .iter()
        .filter(|finding| finding.vuln_type == VulnType::Xss)
        .collect()
}

#[test]
fn printing_input_to_the_console_is_not_xss() {
    let findings = scan_java_code(
        r#"
        import java.io.*;
        import java.util.*;

        public class Cli {
            public static void main(String[] args) throws Exception {
                String arg = args[0];
                System.out.println(arg);
                System.out.printf("%s%n", arg);
                System.out.print(arg);
                System.err.println(arg);
                BufferedReader reader = new BufferedReader(new InputStreamReader(System.in));
                String line = reader.readLine();
                System.out.println("you said " + line);
                Scanner scanner = new Scanner(System.in);
                System.out.println(scanner.nextLine());
                java.lang.System.out.println(line);
            }
        }
        "#,
    );

    assert!(
        xss_findings(&findings).is_empty(),
        "console output flagged as XSS: {findings:#?}"
    );
}

#[test]
fn writing_request_data_to_the_servlet_writer_is_still_xss() {
    let findings = scan_java_code(
        r#"
        import javax.servlet.http.*;
        import java.io.*;

        public class Echo extends HttpServlet {
            protected void doGet(HttpServletRequest request, HttpServletResponse response) throws IOException {
                String name = request.getParameter("name");
                PrintWriter out = response.getWriter();
                out.println(name);
                response.getWriter().println(name);
            }
        }
        "#,
    );

    assert!(
        !xss_findings(&findings).is_empty(),
        "the servlet writer must still be reported: {findings:#?}"
    );
}
