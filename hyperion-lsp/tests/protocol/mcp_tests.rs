// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! End-to-end integration tests for the native Hyperion MCP server (`hyperion-lsp mcp`).

use std::path::Path;
use std::time::Duration;

use hyperion_lsp::mcp::run_io;
use hyperion_lsp::mcp::session::McpConfig;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::task::JoinHandle;

struct McpTestClient {
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    next_id: i64,
    server_task: JoinHandle<anyhow::Result<()>>,
}

impl McpTestClient {
    fn start(root: &Path) -> Self {
        let (client_to_server, server_read) = tokio::io::duplex(256 * 1024);
        let (server_write, server_to_client) = tokio::io::duplex(256 * 1024);

        let config = McpConfig {
            root: Some(root.to_path_buf()),
            build_tool_classpath: false,
            index_wait_timeout: Duration::from_secs(30),
        };
        let server_task =
            tokio::spawn(
                async move { run_io(BufReader::new(server_read), server_write, config).await },
            );

        Self {
            writer: client_to_server,
            reader: BufReader::new(server_to_client),
            next_id: 1,
            server_task,
        }
    }

    async fn send_raw(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("write raw line");
        self.writer.flush().await.expect("flush raw line");
    }

    async fn read_response(&mut self) -> Value {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .await
            .expect("read response line");
        assert!(n > 0, "MCP server closed stdout unexpectedly");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC response")
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.send_raw(&payload.to_string()).await;
        let resp = self.read_response().await;
        assert_eq!(resp["id"], json!(id));
        resp
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        self.send_raw(&payload.to_string()).await;
    }

    async fn initialize(&mut self) -> Value {
        let resp = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "mcp-test", "version": "1.0.0" }
                }),
            )
            .await;
        assert!(resp.get("error").is_none(), "initialize failed: {resp}");
        self.notify("notifications/initialized", json!({})).await;
        resp["result"].clone()
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments
                }),
            )
            .await;
        assert!(
            resp.get("error").is_none(),
            "JSON-RPC error calling {name}: {resp}"
        );
        let result = &resp["result"];
        assert_eq!(
            result["isError"],
            json!(false),
            "MCP tool {name} returned error: {result}"
        );
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool content[0].text string");
        serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("tool {name} returned non-JSON text ({e}): {text}"))
    }

    async fn close(self) {
        drop(self.writer);
        drop(self.reader);
        let res = self.server_task.await.expect("server task joined");
        res.expect("MCP server exited cleanly");
    }
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    std::fs::write(&path, content).expect("write fixture file");
}

fn create_sample_java_workspace(root: &Path) {
    write_file(
        root,
        "src/main/java/com/example/Greeter.java",
        r#"package com.example;

public interface Greeter {
    String greet(String name);
}
"#,
    );

    write_file(
        root,
        "src/main/java/com/example/FormalGreeter.java",
        r#"package com.example;

public class FormalGreeter implements Greeter {
    @Override
    public String greet(String name) {
        return "Hello, " + name;
    }
}
"#,
    );

    write_file(
        root,
        "src/main/java/com/example/App.java",
        r#"package com.example;

public class App {
    public static void main(String[] args) {
        Greeter greeter = new FormalGreeter();
        String msg = greeter.greet("World");
        System.out.println(msg);
    }
}
"#,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_initialize_ping_and_tools_list() {
    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());

    let mut client = McpTestClient::start(tmp.path());
    let init = client.initialize().await;
    assert_eq!(init["protocolVersion"], json!("2025-03-26"));
    assert_eq!(init["serverInfo"]["name"], json!("hyperion"));
    assert!(init["capabilities"]["tools"].is_object());
    assert!(init["instructions"].as_str().is_some_and(|s| !s.is_empty()));

    let ping = client.request("ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    let listed = client.request("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    let expected = [
        "hyperion_workspace_status",
        "hyperion_diagnostics",
        "hyperion_symbols",
        "hyperion_definition",
        "hyperion_references",
        "hyperion_hover",
        "hyperion_implementations",
        "hyperion_call_hierarchy",
        "hyperion_rename",
        "hyperion_change_signature",
        "hyperion_security_scan",
        "hyperion_resolve_launch",
        "hyperion_format",
        "hyperion_code_actions",
        "hyperion_security_fix",
        "hyperion_type_hierarchy",
        "hyperion_run_main",
        "hyperion_run_test",
        "hyperion_run_impacted_tests",
        "hyperion_verify_change",
        "hyperion_debug_start",
        "hyperion_debug_stop",
        "hyperion_debug_state",
        "hyperion_debug_breakpoint",
        "hyperion_debug_watchpoint",
        "hyperion_debug_step",
        "hyperion_debug_eval",
        "hyperion_debug_set_variable",
        "hyperion_debug_reload",
        "hyperion_debug_trace",
        "hyperion_debug_runtime_info",
    ];
    assert_eq!(tools.len(), expected.len());
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    for expected in expected {
        assert!(names.contains(&expected), "missing MCP tool {expected}");
    }
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], json!("object"));
    }

    // Unknown method -> -32601
    let unknown = client.request("nonexistent/method", json!({})).await;
    assert_eq!(unknown["error"]["code"], json!(-32601));

    // Malformed JSON -> -32700
    client.send_raw("{not valid json").await;
    let parse_err = client.read_response().await;
    assert_eq!(parse_err["error"]["code"], json!(-32700));

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_diagnostics_navigation_hover_hierarchy_and_live_disk_resync() {
    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Workspace status with wait_ready
    let status = client
        .call_tool("hyperion_workspace_status", json!({ "wait_ready": true }))
        .await;
    assert_eq!(status["workspace_ready"], json!(true));
    assert_eq!(status["build_system"], json!("plain"));

    // 2. Clean file diagnostics
    let clean_diag = client
        .call_tool(
            "hyperion_diagnostics",
            json!({
                "file": "src/main/java/com/example/App.java",
                "min_severity": "error"
            }),
        )
        .await;
    assert_eq!(
        clean_diag["summary"]["errors"],
        json!(0),
        "expected 0 errors on valid App.java: {clean_diag}"
    );

    // 3. Edit App.java on disk with a real type/method error -> live resync must catch it
    write_file(
        tmp.path(),
        "src/main/java/com/example/App.java",
        r#"package com.example;

public class App {
    public static void main(String[] args) {
        Greeter greeter = new FormalGreeter();
        int broken = greeter.greet("World");
        System.out.println(broken);
    }
}
"#,
    );
    let broken_diag = client
        .call_tool(
            "hyperion_diagnostics",
            json!({
                "file": "src/main/java/com/example/App.java",
                "min_severity": "error"
            }),
        )
        .await;
    assert!(
        broken_diag["summary"]["errors"].as_u64().unwrap_or(0) >= 1,
        "expected type mismatch error after live disk edit: {broken_diag}"
    );

    // Restore valid App.java on disk -> errors clear immediately
    create_sample_java_workspace(tmp.path());
    let restored_diag = client
        .call_tool(
            "hyperion_diagnostics",
            json!({
                "file": "src/main/java/com/example/App.java",
                "min_severity": "error"
            }),
        )
        .await;
    assert_eq!(
        restored_diag["summary"]["errors"],
        json!(0),
        "expected 0 errors after restoring App.java: {restored_diag}"
    );

    // 4. Document outline & workspace symbols
    let doc_syms = client
        .call_tool(
            "hyperion_symbols",
            json!({ "file": "src/main/java/com/example/FormalGreeter.java" }),
        )
        .await;
    assert_eq!(doc_syms["mode"], json!("document"));
    let top_syms = doc_syms["symbols"].as_array().expect("document symbols");
    assert!(
        top_syms.iter().any(|s| s["name"] == json!("FormalGreeter")),
        "expected FormalGreeter in document outline: {doc_syms}"
    );

    let ws_syms = client
        .call_tool("hyperion_symbols", json!({ "query": "FormalGreeter" }))
        .await;
    assert_eq!(ws_syms["mode"], json!("workspace"));
    assert!(
        ws_syms["symbols"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|s| s["name"] == json!("FormalGreeter"))),
        "expected FormalGreeter in workspace symbols: {ws_syms}"
    );

    // 5. Definition: position mode (App.java line 6 col 31 = `greet` in `greeter.greet("World")`)
    let def_pos = client
        .call_tool(
            "hyperion_definition",
            json!({
                "file": "src/main/java/com/example/App.java",
                "line": 6,
                "column": 31
            }),
        )
        .await;
    assert!(
        def_pos["definitions"]
            .as_array()
            .is_some_and(|defs| defs.iter().any(|d| d["file"]
                .as_str()
                .is_some_and(|f| f.ends_with("Greeter.java")))),
        "expected definition in Greeter.java: {def_pos}"
    );

    // Definition: query mode
    let def_query = client
        .call_tool(
            "hyperion_definition",
            json!({ "query": "FormalGreeter.greet" }),
        )
        .await;
    assert_eq!(def_query["status"], json!("ok"));
    assert!(
        def_query["total"].as_u64().unwrap_or(0) >= 1,
        "expected query definition hit: {def_query}"
    );

    // 6. Hover at `greeter.greet("World")`
    let hover = client
        .call_tool(
            "hyperion_hover",
            json!({
                "file": "src/main/java/com/example/App.java",
                "line": 6,
                "column": 31
            }),
        )
        .await;
    assert_eq!(hover["found"], json!(true));
    assert!(
        hover["contents"]
            .as_str()
            .is_some_and(|text| text.contains("greet")),
        "expected hover text to mention greet: {hover}"
    );

    // 7. Implementations of Greeter (query mode and position mode)
    let impls_query = client
        .call_tool("hyperion_implementations", json!({ "query": "Greeter" }))
        .await;
    assert_eq!(impls_query["status"], json!("ok"));
    assert!(
        impls_query["implementations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|item| item["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("FormalGreeter.java")))),
        "expected FormalGreeter implementation: {impls_query}"
    );

    // 8. References (position mode on Greeter.greet line 4 col 13)
    let refs = client
        .call_tool(
            "hyperion_references",
            json!({
                "file": "src/main/java/com/example/Greeter.java",
                "line": 4,
                "column": 13
            }),
        )
        .await;
    assert!(
        refs["references"].as_array().is_some_and(|arr| arr
            .iter()
            .any(|r| r["file"].as_str().is_some_and(|f| f.ends_with("App.java")))),
        "expected reference in App.java: {refs}"
    );

    // 9. Call hierarchy on Greeter.greet -> incoming caller should include App.main
    let hierarchy = client
        .call_tool(
            "hyperion_call_hierarchy",
            json!({
                "file": "src/main/java/com/example/Greeter.java",
                "line": 4,
                "column": 13,
                "direction": "incoming"
            }),
        )
        .await;
    assert_eq!(hierarchy["found"], json!(true));
    assert!(
        hierarchy["incoming"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["caller"]["name"] == json!("main"))),
        "expected incoming caller `main`: {hierarchy}"
    );

    // 10. Resolve launch for App.java
    let launch = client
        .call_tool(
            "hyperion_resolve_launch",
            json!({
                "file": "src/main/java/com/example/App.java",
                "target": "main"
            }),
        )
        .await;
    assert_eq!(launch["found"], json!(true));
    assert_eq!(launch["launch"]["mainClass"], json!("com.example.App"));

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_rename_dry_run_and_apply_across_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // Dry-run rename Greeter.greet -> welcome
    let preview = client
        .call_tool(
            "hyperion_rename",
            json!({
                "file": "src/main/java/com/example/Greeter.java",
                "line": 4,
                "column": 13,
                "new_name": "welcome",
                "apply": false
            }),
        )
        .await;
    assert_eq!(
        preview["can_rename"],
        json!(true),
        "rename preview: {preview}"
    );
    assert_eq!(preview["applied"], json!(false));
    assert!(
        preview["preview"]["file_count"].as_u64().unwrap_or(0) >= 2,
        "expected multi-file rename preview: {preview}"
    );

    // Disk must still have original name after dry run
    let app_before =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/App.java")).unwrap();
    assert!(app_before.contains("greeter.greet("));

    // Apply rename to disk
    let applied = client
        .call_tool(
            "hyperion_rename",
            json!({
                "file": "src/main/java/com/example/Greeter.java",
                "line": 4,
                "column": 13,
                "new_name": "welcome",
                "apply": true
            }),
        )
        .await;
    assert_eq!(
        applied["can_rename"],
        json!(true),
        "rename apply: {applied}"
    );
    assert_eq!(applied["applied"], json!(true));

    let greeter_after =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Greeter.java")).unwrap();
    let formal_after = std::fs::read_to_string(
        tmp.path()
            .join("src/main/java/com/example/FormalGreeter.java"),
    )
    .unwrap();
    let app_after =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/App.java")).unwrap();

    assert!(
        greeter_after.contains("String welcome(String name)"),
        "Greeter: {greeter_after}"
    );
    assert!(
        formal_after.contains("String welcome(String name)"),
        "FormalGreeter: {formal_after}"
    );
    assert!(
        app_after.contains("greeter.welcome(\"World\")"),
        "App: {app_after}"
    );

    // Post-rename diagnostics must stay completely clean
    let post_diag = client
        .call_tool(
            "hyperion_diagnostics",
            json!({
                "files": [
                    "src/main/java/com/example/Greeter.java",
                    "src/main/java/com/example/FormalGreeter.java",
                    "src/main/java/com/example/App.java"
                ],
                "min_severity": "error"
            }),
        )
        .await;
    assert_eq!(
        post_diag["summary"]["errors"],
        json!(0),
        "expected 0 compile errors after rename: {post_diag}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_security_scan_and_format() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/main/java/com/example/VulnController.java",
        r#"package com.example;
import java.sql.Statement;
import javax.servlet.http.HttpServletRequest;
public class VulnController{
public void findUser(HttpServletRequest request,Statement stmt) throws Exception{
String id=request.getParameter("id");
stmt.executeQuery("SELECT * FROM users WHERE id = " + id);
}
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Security scan detects SQL injection (CWE-89)
    let scan = client
        .call_tool(
            "hyperion_security_scan",
            json!({
                "path": "src/main/java/com/example/VulnController.java",
                "min_severity": "low"
            }),
        )
        .await;
    let findings = scan["findings"].as_array().expect("findings array");
    assert!(
        findings
            .iter()
            .any(|f| f["vuln_type"] == json!("sql_injection") && f["cwe"] == json!("CWE-89")),
        "expected SQL injection finding: {scan}"
    );

    // 2. Format check (dry run) reports file needs formatting
    let fmt_check = client
        .call_tool(
            "hyperion_format",
            json!({
                "file": "src/main/java/com/example/VulnController.java",
                "apply": false
            }),
        )
        .await;
    assert_eq!(fmt_check["files_needing_formatting"], json!(1));
    assert_eq!(fmt_check["applied"], json!(false));

    // 3. Format apply writes formatted source, then check reports 0 needing formatting
    let fmt_apply = client
        .call_tool(
            "hyperion_format",
            json!({
                "file": "src/main/java/com/example/VulnController.java",
                "apply": true
            }),
        )
        .await;
    assert_eq!(fmt_apply["applied"], json!(true));
    assert_eq!(fmt_apply["files_needing_formatting"], json!(1));

    let fmt_recheck = client
        .call_tool(
            "hyperion_format",
            json!({
                "file": "src/main/java/com/example/VulnController.java",
                "apply": false
            }),
        )
        .await;
    assert_eq!(fmt_recheck["files_needing_formatting"], json!(0));

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_binary_stdio_smoke_test() {
    use std::process::Stdio;
    use tokio::process::Command;

    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());

    let bin = env!("CARGO_BIN_EXE_hyperion-lsp");
    let mut child = Command::new(bin)
        .args(["mcp", "--root"])
        .arg(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hyperion-lsp mcp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "binary-smoke", "version": "1.0.0" }
        }
    });
    stdin
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .expect("write initialize");
    stdin.flush().await.expect("flush initialize");

    let mut line = String::new();
    let n = reader.read_line(&mut line).await.expect("read initialize");
    assert!(n > 0, "binary exited before responding to initialize");
    let init_resp: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("stdout emitted non-JSON line ({e}): {line:?}"));
    assert_eq!(init_resp["id"], json!(1));
    assert_eq!(init_resp["result"]["serverInfo"]["name"], json!("hyperion"));

    let status_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "hyperion_workspace_status",
            "arguments": { "wait_ready": true }
        }
    });
    stdin
        .write_all(format!("{status_req}\n").as_bytes())
        .await
        .expect("write status");
    stdin.flush().await.expect("flush status");

    line.clear();
    let n = reader.read_line(&mut line).await.expect("read status");
    assert!(n > 0, "binary exited before responding to tools/call");
    let status_resp: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("stdout emitted non-JSON line ({e}): {line:?}"));
    assert_eq!(status_resp["id"], json!(2));
    assert_eq!(status_resp["result"]["isError"], json!(false));
    let payload: Value = serde_json::from_str(
        status_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .expect("status payload JSON");
    assert_eq!(payload["workspace_ready"], json!(true));

    // Closing stdin should cleanly terminate the MCP server with exit code 0.
    drop(stdin);
    let exit_status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("hyperion-lsp mcp exited promptly after stdin EOF")
        .expect("wait child");
    assert!(
        exit_status.success(),
        "expected exit code 0, got {exit_status}"
    );
}

#[tokio::test]
async fn cli_scan_sarif_fail_on_reachability_and_autofix_e2e() {
    let tmp = tempfile::TempDir::new().expect("tempdir");

    // POM with reachable commons-text CVE + unreachable xstream CVE
    std::fs::write(
        tmp.path().join("pom.xml"),
        r#"
<project>
  <dependencies>
    <dependency>
      <groupId>org.apache.commons</groupId>
      <artifactId>commons-text</artifactId>
      <version>1.9</version>
    </dependency>
    <dependency>
      <groupId>com.thoughtworks.xstream</groupId>
      <artifactId>xstream</artifactId>
      <version>1.4.17</version>
    </dependency>
  </dependencies>
</project>
"#,
    )
    .expect("write pom");

    let kt_dir = tmp.path().join("src/main/kotlin/com/example");
    std::fs::create_dir_all(&kt_dir).expect("mkdir kt");
    let kt_file = kt_dir.join("Service.kt");
    std::fs::write(
        &kt_file,
        r#"
package com.example

import org.apache.commons.text.StringSubstitutor
import org.springframework.web.bind.annotation.GetMapping
import org.springframework.web.bind.annotation.RequestParam
import java.sql.Statement
import javax.crypto.Cipher

class Service {
    @GetMapping("/search")
    fun search(@RequestParam q: String, stmt: Statement): String {
        val c = Cipher.getInstance("AES/ECB/PKCS5Padding")
        stmt.executeQuery("SELECT * FROM items WHERE name = '$q'")
        return StringSubstitutor.createInterpolator().replace(q)
    }
}
"#,
    )
    .expect("write kt");

    // 1. Run `hyperion-lsp scan <dir> --format sarif --fail-on high`
    let sarif_out = std::process::Command::new(env!("CARGO_BIN_EXE_hyperion-lsp"))
        .args([
            "scan",
            tmp.path().to_str().expect("utf8 path"),
            "--format",
            "sarif",
            "--fail-on",
            "high",
        ])
        .output()
        .expect("run hyperion-lsp scan sarif");

    assert_eq!(
        sarif_out.status.code(),
        Some(1),
        "expected exit code 1 with --fail-on high when High/Critical findings exist; stderr: {}",
        String::from_utf8_lossy(&sarif_out.stderr)
    );
    let sarif: Value = serde_json::from_slice(&sarif_out.stdout).expect("valid SARIF JSON");
    assert_eq!(sarif["version"], json!("2.1.0"));
    let results = sarif["runs"][0]["results"]
        .as_array()
        .expect("sarif results");
    assert!(
        results
            .iter()
            .any(|r| r["properties"]["cwe"] == json!("CWE-89")
                && r["codeFlows"].as_array().is_some_and(|cf| !cf.is_empty())),
        "expected Kotlin SQLi with SARIF codeFlows: {sarif}"
    );
    assert!(
        results
            .iter()
            .any(|r| r["ruleId"] == json!("reachable-cve:CVE-2022-42889")),
        "expected reachable commons-text CVE in SARIF: {sarif}"
    );
    assert!(
        results
            .iter()
            .any(|r| r["ruleId"] == json!("transitive-cve:CVE-2021-39139")),
        "expected transitive-only xstream CVE in SARIF: {sarif}"
    );

    // 2. Verify MCP `hyperion_security_scan` surfaces `cve_reachability` and `proposed_fixes`
    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;
    let mcp_scan = client
        .call_tool(
            "hyperion_security_scan",
            json!({
                "reachability": true,
                "include_fixes": true
            }),
        )
        .await;
    assert_eq!(mcp_scan["cve_reachability"]["reachable_count"], json!(1));
    assert_eq!(
        mcp_scan["cve_reachability"]["transitive_only_count"],
        json!(1)
    );
    assert!(
        mcp_scan["proposed_fixes"]
            .as_array()
            .is_some_and(|fixes| fixes.iter().any(|f| f["replacement_line"]
                .as_str()
                .is_some_and(|s| s.contains("AES/GCM/NoPadding")))),
        "expected proposed AES/GCM/NoPadding autofix in MCP response: {mcp_scan}"
    );
    client.close().await;

    // 3. Run `hyperion-lsp scan <dir> --fix --format json` and verify AES/ECB was patched on disk
    let fix_out = std::process::Command::new(env!("CARGO_BIN_EXE_hyperion-lsp"))
        .args([
            "scan",
            tmp.path().to_str().expect("utf8 path"),
            "--fix",
            "--format",
            "json",
        ])
        .output()
        .expect("run hyperion-lsp scan --fix");
    assert_eq!(
        fix_out.status.code(),
        Some(0),
        "expected exit code 0 without --fail-on; stderr: {}",
        String::from_utf8_lossy(&fix_out.stderr)
    );
    let updated_kt = std::fs::read_to_string(&kt_file).expect("read patched kt");
    assert!(
        updated_kt.contains("Cipher.getInstance(\"AES/GCM/NoPadding\")"),
        "expected --fix to upgrade AES/ECB to AES/GCM/NoPadding: {updated_kt}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_scan_osv_advisory_db_and_call_graph_reachability_e2e() {
    let tmp = tempfile::tempdir().expect("tempdir");

    std::fs::write(
        tmp.path().join("gradle.lockfile"),
        "# lockfile\ncom.acme:legacy-xml:2.1.0=compileClasspath,runtimeClasspath\n",
    )
    .expect("write lockfile");

    let osv_file = tmp.path().join("osv-feed.json");
    std::fs::write(
        &osv_file,
        r#"{
            "vulns": [{
                "id": "GHSA-xml-9999",
                "summary": "LegacyXmlParser XXE remote file disclosure",
                "aliases": ["CVE-2026-55555"],
                "database_specific": { "severity": "CRITICAL" },
                "affected": [{
                    "package": { "ecosystem": "Maven", "name": "com.acme:legacy-xml" },
                    "ranges": [{
                        "type": "ECOSYSTEM",
                        "events": [{ "introduced": "2.0.0" }, { "fixed": "2.2.0" }]
                    }],
                    "ecosystem_specific": {
                        "imports": [{
                            "path": "com.acme.xml",
                            "symbols": ["LegacyXmlParser.parse"]
                        }]
                    }
                }]
            }]
        }"#,
    )
    .expect("write osv json");

    let src = tmp.path().join("src/main/java/com/demo");
    std::fs::create_dir_all(&src).expect("mkdir src");
    std::fs::write(
        src.join("XmlController.java"),
        r#"
package com.demo;
import org.springframework.web.bind.annotation.PostMapping;

public class XmlController {
    @PostMapping("/xml")
    public Object ingest(String body) {
        return XmlHelper.decode(body);
    }
}
"#,
    )
    .expect("write controller");
    std::fs::write(
        src.join("XmlHelper.java"),
        r#"
package com.demo;
import com.acme.xml.LegacyXmlParser;

public class XmlHelper {
    public static Object decode(String xml) {
        return LegacyXmlParser.parse(xml);
    }
}
"#,
    )
    .expect("write helper");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hyperion-lsp"))
        .args([
            "scan",
            tmp.path().to_str().expect("utf8 path"),
            "--advisory-db",
            osv_file.to_str().expect("utf8 osv path"),
            "--format",
            "sarif",
            "--fail-on",
            "critical",
        ])
        .output()
        .expect("run hyperion-lsp scan with advisory-db");

    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 for Critical reachable OSV CVE; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sarif: Value = serde_json::from_slice(&out.stdout).expect("valid SARIF");
    let results = sarif["runs"][0]["results"]
        .as_array()
        .expect("sarif results");
    let cve_res = results
        .iter()
        .find(|r| r["ruleId"] == json!("reachable-cve:CVE-2026-55555"))
        .expect("expected reachable OSV CVE-2026-55555 in SARIF");
    assert!(
        cve_res["message"]["text"]
            .as_str()
            .is_some_and(|m| m.contains("reachable from entry point")),
        "expected entry-point reachability message: {cve_res}"
    );
    let flow_locs = cve_res["codeFlows"][0]["threadFlows"][0]["locations"]
        .as_array()
        .expect("SARIF codeFlows for call-graph reachability");
    assert!(
        flow_locs.len() >= 3,
        "expected multi-hop call-graph codeFlow in SARIF, got: {flow_locs:#?}"
    );

    // Also verify MCP `hyperion_security_scan` accepts `advisory_db`
    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;
    let mcp = client
        .call_tool(
            "hyperion_security_scan",
            json!({
                "reachability": true,
                "advisory_db": ["osv-feed.json"]
            }),
        )
        .await;
    assert_eq!(
        mcp["cve_reachability"]["entry_point_reachable_count"],
        json!(1),
        "expected entry_point_reachable_count == 1 in MCP response: {mcp}"
    );
    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_code_actions_applies_java_extract_method_and_kotlin_implement_members() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/main/java/com/example/Calc.java",
        r#"package com.example;

public class Calc {
    public static int compute(int base) {
        int a = base + 1;
        int b = a * 2;
        return b;
    }
}
"#,
    );
    write_file(
        tmp.path(),
        "src/main/java/com/example/Greeter.java",
        r#"package com.example;

public interface Greeter {
    String greet(String name);
}
"#,
    );
    write_file(
        tmp.path(),
        "src/main/kotlin/com/example/KtGreeter.kt",
        "package com.example\n\nclass KtGreeter : Greeter\n",
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Preview & apply semantic Extract Method on Java statements via MCP.
    let preview = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/java/com/example/Calc.java",
                "line": 5,
                "column": 9,
                "end_line": 6,
                "end_column": 23,
                "kind": "refactor.extract"
            }),
        )
        .await;
    assert_eq!(preview["applied"], json!(false));
    let extract_titles: Vec<&str> = preview["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        extract_titles.iter().any(|t| t.contains("Extract method")),
        "expected Extract method action, got: {extract_titles:?}"
    );

    let applied_java = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/java/com/example/Calc.java",
                "line": 5,
                "column": 9,
                "end_line": 6,
                "end_column": 23,
                "kind": "refactor.extract",
                "action_title": "Extract method",
                "apply": true
            }),
        )
        .await;
    assert_eq!(applied_java["applied"], json!(true));
    let updated_java =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Calc.java"))
            .expect("read Calc.java");
    assert!(
        updated_java.contains("private static int extractedMethod(int base)")
            && updated_java.contains("int b = extractedMethod(base);")
            && updated_java.contains("return b;"),
        "Calc.java should be semantically refactored on disk:\n{updated_java}"
    );

    // 2. Apply Kotlin "Implement missing member" for cross-language Java interface.
    let applied_kt = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/KtGreeter.kt",
                "line": 3,
                "column": 10,
                "kind": "source.generate.implement",
                "apply": true
            }),
        )
        .await;
    assert_eq!(applied_kt["applied"], json!(true));
    let updated_kt =
        std::fs::read_to_string(tmp.path().join("src/main/kotlin/com/example/KtGreeter.kt"))
            .expect("read KtGreeter.kt");
    assert!(
        updated_kt.contains("override fun greet(arg0: String): String")
            && updated_kt.contains("TODO(\"Not yet implemented\")"),
        "KtGreeter.kt should implement Java interface Greeter:\n{updated_kt}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_security_fix_plans_applies_and_verifies_reduction() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/main/java/com/example/CryptoService.java",
        r#"package com.example;

import javax.crypto.Cipher;

public class CryptoService {
    public Cipher makeCipher() throws Exception {
        return Cipher.getInstance("AES/ECB/PKCS5Padding");
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Dry-run plan (must not modify disk).
    let plan = client
        .call_tool(
            "hyperion_security_fix",
            json!({
                "path": "src/main/java/com/example/CryptoService.java",
                "apply": false
            }),
        )
        .await;
    assert_eq!(plan["applied"], json!(false));
    assert!(
        plan["fixable_count"].as_u64().unwrap_or(0) >= 1,
        "expected at least 1 deterministic crypto fix: {plan}"
    );

    // 2. Apply + verify scan reduction.
    let result = client
        .call_tool(
            "hyperion_security_fix",
            json!({
                "path": "src/main/java/com/example/CryptoService.java",
                "apply": true,
                "verify": true
            }),
        )
        .await;
    assert_eq!(result["applied"], json!(true));
    assert_eq!(result["verified"], json!(true));
    assert!(
        result["fixes_applied"].as_u64().unwrap_or(0) >= 1,
        "expected fixes_applied >= 1: {result}"
    );
    assert!(
        result["findings_resolved"].as_u64().unwrap_or(0) >= 1,
        "expected findings_resolved >= 1 after verify re-scan: {result}"
    );
    assert_eq!(result["findings_after"], json!(0));

    let patched = std::fs::read_to_string(
        tmp.path()
            .join("src/main/java/com/example/CryptoService.java"),
    )
    .expect("read patched CryptoService.java");
    assert!(
        patched.contains("AES/GCM/NoPadding"),
        "expected AES/GCM/NoPadding replacement on disk:\n{patched}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_type_hierarchy_walks_java_and_kotlin_supertypes_and_subtypes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());
    write_file(
        tmp.path(),
        "src/main/kotlin/com/example/CasualGreeter.kt",
        r#"package com.example

class CasualGreeter : Greeter {
    override fun greet(name: String): String = "Hey $name"
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Query by symbol name for subtypes across Java + Kotlin.
    let by_query = client
        .call_tool(
            "hyperion_type_hierarchy",
            json!({
                "query": "com.example.Greeter",
                "direction": "subtypes",
                "depth": 2
            }),
        )
        .await;
    assert_eq!(
        by_query["found"],
        json!(true),
        "hierarchy by query: {by_query}"
    );
    assert_eq!(by_query["root"]["name"], json!("Greeter"));
    let subtype_names: Vec<&str> = by_query["subtypes"]
        .as_array()
        .expect("subtypes array")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        subtype_names.contains(&"FormalGreeter") && subtype_names.contains(&"CasualGreeter"),
        "expected both Java FormalGreeter and Kotlin CasualGreeter subtypes, got: {subtype_names:?}"
    );

    // 2. Position-based supertype lookup from FormalGreeter.java.
    let by_pos = client
        .call_tool(
            "hyperion_type_hierarchy",
            json!({
                "file": "src/main/java/com/example/FormalGreeter.java",
                "line": 3,
                "column": 14,
                "direction": "supertypes"
            }),
        )
        .await;
    assert_eq!(by_pos["found"], json!(true), "hierarchy by pos: {by_pos}");
    let super_names: Vec<&str> = by_pos["supertypes"]
        .as_array()
        .expect("supertypes array")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        super_names.contains(&"Greeter"),
        "expected Greeter supertype, got: {super_names:?}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_run_main_executes_java_in_process_vm() {
    // Only require VM execution when a local `javac` is available to compile the fixture.
    if std::process::Command::new("javac")
        .arg("-version")
        .output()
        .is_err()
    {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    create_sample_java_workspace(tmp.path());

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    let result = client
        .call_tool(
            "hyperion_run_main",
            json!({
                "file": "src/main/java/com/example/App.java",
                "timeout_ms": 15000
            }),
        )
        .await;
    assert_eq!(result["main_class"], json!("com.example.App"));
    assert_eq!(result["timed_out"], json!(false));
    assert_eq!(
        result["success"],
        json!(true),
        "expected in-process VM run to succeed: {result}"
    );
    let stdout = result["stdout"].as_str().unwrap_or("");
    assert!(
        stdout.contains("Hello, World"),
        "expected 'Hello, World' in VM stdout, got: {result}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_kotlin_first_class_formatting_diagnostics_quick_fixes_and_extract() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/main/kotlin/com/example/Workflow.kt",
        r#"package com.example

sealed class Outcome {
    class Ok(val value: Int) : Outcome()
    class Err(val reason: String) : Outcome()
    object Pending : Outcome()
}

fun render(outcome: Outcome, nullable: String?, strict: String): String {
    val label = strict?.uppercase()
    val len = nullable.length
    val base = 10 + 20
    return when (outcome) {
        is Outcome.Ok -> "$label:$len:$base"
    }
}
"#,
    );
    write_file(
        tmp.path(),
        "src/main/kotlin/com/example/Messy.kt",
        "package com.example\nclass Messy(val x:Int){fun double():Int{return x*2}}\n",
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Native Kotlin formatting via `hyperion_format` (dry-run then apply).
    let fmt_check = client
        .call_tool(
            "hyperion_format",
            json!({
                "file": "src/main/kotlin/com/example/Messy.kt",
                "apply": false
            }),
        )
        .await;
    assert_eq!(
        fmt_check["files_needing_formatting"],
        json!(1),
        "expected formatting diff: {fmt_check}"
    );
    assert_eq!(fmt_check["results"][0]["changed"], json!(true));

    let fmt_apply = client
        .call_tool(
            "hyperion_format",
            json!({
                "file": "src/main/kotlin/com/example/Messy.kt",
                "apply": true
            }),
        )
        .await;
    assert_eq!(fmt_apply["applied"], json!(true));
    let formatted =
        std::fs::read_to_string(tmp.path().join("src/main/kotlin/com/example/Messy.kt"))
            .expect("read formatted kotlin file");
    assert!(
        formatted.contains("class Messy(val x: Int) {")
            && formatted.contains("fun double(): Int {")
            && formatted.contains("return x * 2"),
        "expected cleanly formatted Kotlin, got:\n{formatted}"
    );

    // 2. Kotlin diagnostics report non-exhaustive `when`, nullable deref, and unnecessary `?.`.
    let diags = client
        .call_tool(
            "hyperion_diagnostics",
            json!({ "file": "src/main/kotlin/com/example/Workflow.kt" }),
        )
        .await;
    let diag_codes: Vec<&str> = diags["files"][0]["diagnostics"]
        .as_array()
        .expect("diagnostics array")
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(
        diag_codes.contains(&"KT-UNNECESSARY-SAFE-CALL"),
        "expected KT-UNNECESSARY-SAFE-CALL in {diag_codes:?}"
    );
    assert!(
        diag_codes.contains(&"nullable-type-mismatch"),
        "expected nullable-type-mismatch in {diag_codes:?}"
    );
    assert!(
        diag_codes.contains(&"non-exhaustive-when"),
        "expected non-exhaustive-when in {diag_codes:?}"
    );

    // 3. One-click quick fix for `nullable-type-mismatch` on line 11 (`nullable.length`).
    let nullable_actions = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Workflow.kt",
                "line": 11,
                "column": 15
            }),
        )
        .await;
    let nullable_titles: Vec<&str> = nullable_actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        nullable_titles.iter().any(|t| t.contains("safe call")),
        "expected safe-call quick fix in {nullable_titles:?}"
    );

    // 4. One-click quick fix for `non-exhaustive-when` on line 13 (`when (outcome)`).
    let when_actions = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Workflow.kt",
                "line": 13,
                "column": 12
            }),
        )
        .await;
    let when_titles: Vec<&str> = when_actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        when_titles.contains(&"Add remaining branches")
            && when_titles.contains(&"Add 'else' branch"),
        "expected when-exhaustiveness quick fixes in {when_titles:?}"
    );

    // 5. Semantic Extract Variable & Extract Function on `10 + 20` (line 12, cols 16..23).
    let extract_actions = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Workflow.kt",
                "line": 12,
                "column": 16,
                "end_line": 12,
                "end_column": 23
            }),
        )
        .await;
    let extract_titles: Vec<&str> = extract_actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        extract_titles
            .iter()
            .any(|t| t.starts_with("Extract to variable "))
            && extract_titles
                .iter()
                .any(|t| t.starts_with("Extract to function ")),
        "expected Kotlin Extract Variable & Extract Function in {extract_titles:?}"
    );

    client.close().await;
}

#[tokio::test]
async fn mcp_kotlin_inline_convert_and_cleanup_quick_fixes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let kt_dir = tmp.path().join("src/main/kotlin/com/example");
    std::fs::create_dir_all(&kt_dir).expect("mkdir");
    let file_path = kt_dir.join("Polish.kt");
    std::fs::write(
        &file_path,
        "\
package com.example

import java.util.Date

fun add(a: Int, b: Int): Int {
    return a + b
}

fun calc(x: Int): Int {
    val doubled = x * 2
    return doubled + 1
}
",
    )
    .expect("write Polish.kt");

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Apply `Remove unused import` via MCP `hyperion_code_actions`.
    let import_fix = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Polish.kt",
                "line": 3,
                "column": 1,
                "apply": true,
                "title": "Remove unused import"
            }),
        )
        .await;
    assert_eq!(import_fix["applied"], json!(true), "{import_fix}");
    let after_import = std::fs::read_to_string(&file_path).expect("read Polish.kt");
    assert!(
        !after_import.contains("import java.util.Date"),
        "expected unused import removed, got:\n{after_import}"
    );

    // 2. Apply `Convert to expression body` on `fun add(a: Int, b: Int): Int` (now line 4).
    let convert_res = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Polish.kt",
                "line": 4,
                "column": 5,
                "apply": true,
                "title": "Convert to expression body"
            }),
        )
        .await;
    assert_eq!(convert_res["applied"], json!(true), "{convert_res}");
    let after_convert = std::fs::read_to_string(&file_path).expect("read Polish.kt");
    assert!(
        after_convert.contains("fun add(a: Int, b: Int): Int = a + b"),
        "expected expression body, got:\n{after_convert}"
    );

    // 3. Apply `Inline variable 'doubled'` on `val doubled = x * 2` (now line 7).
    let inline_res = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/kotlin/com/example/Polish.kt",
                "line": 7,
                "column": 9,
                "apply": true,
                "title": "Inline variable 'doubled'"
            }),
        )
        .await;
    assert_eq!(inline_res["applied"], json!(true), "{inline_res}");
    let after_inline = std::fs::read_to_string(&file_path).expect("read Polish.kt");
    assert!(
        !after_inline.contains("val doubled") && after_inline.contains("return (x * 2) + 1"),
        "expected inlined variable, got:\n{after_inline}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_run_test_executes_junit_lifecycle_assertions_and_reports_failures() {
    let javac_ok = std::process::Command::new("javac")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !javac_ok {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/test/java/com/example/CalcTest.java",
        r#"package com.example;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import static org.junit.jupiter.api.Assertions.*;

public class CalcTest {
    static int suiteInit = 0;
    int base;

    @BeforeAll
    static void beforeAll() {
        suiteInit = 10;
    }

    @BeforeEach
    void setUp() {
        base = suiteInit + 5;
    }

    @AfterEach
    void tearDown() {
        base = 0;
    }

    @Test
    void lifecycleAndAssertionsPass() {
        assertEquals(15, base);
        assertTrue(base > 10, "base should be > 10");
        assertArrayEquals(new int[] {1, 2, 3}, new int[] {1, 2, 3});
        IllegalArgumentException ex = assertThrows(IllegalArgumentException.class, () -> {
            throw new IllegalArgumentException("bad arg");
        });
        assertEquals("bad arg", ex.getMessage());
        System.out.println("calc ok");
    }

    @Test
    void failingAssertionReportsExpectedAndActual() {
        assertEquals(42, base, "mismatch");
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Run the whole test class: 1 pass + 1 fail with clear assertion diff.
    let class_res = client
        .call_tool(
            "hyperion_run_test",
            json!({
                "file": "src/test/java/com/example/CalcTest.java",
                "timeout_ms": 15000
            }),
        )
        .await;
    assert_eq!(
        class_res["class_name"],
        json!("com.example.CalcTest"),
        "{class_res}"
    );
    assert_eq!(class_res["timed_out"], json!(false), "{class_res}");
    assert_eq!(class_res["total"], json!(2), "{class_res}");
    assert_eq!(class_res["passed"], json!(1), "{class_res}");
    assert_eq!(class_res["failed"], json!(1), "{class_res}");
    assert_eq!(class_res["success"], json!(false), "{class_res}");

    let tests = class_res["tests"].as_array().expect("tests array");
    assert_eq!(tests[0]["method_name"], json!("lifecycleAndAssertionsPass"));
    assert_eq!(tests[0]["passed"], json!(true), "{:?}", tests[0]);
    assert!(
        tests[0]["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("calc ok"),
        "expected stdout captured for passing test: {:?}",
        tests[0]
    );
    assert_eq!(
        tests[1]["method_name"],
        json!("failingAssertionReportsExpectedAndActual")
    );
    assert_eq!(tests[1]["passed"], json!(false));
    let fail_msg = tests[1]["failure_message"].as_str().unwrap_or("");
    assert!(
        fail_msg.contains("mismatch") && fail_msg.contains("<42>") && fail_msg.contains("<15>"),
        "expected detailed assertion diff, got: {fail_msg}"
    );

    // 2. Run only the single passing method: 1/1 passed.
    let single_res = client
        .call_tool(
            "hyperion_run_test",
            json!({
                "file": "src/test/java/com/example/CalcTest.java",
                "method_name": "lifecycleAndAssertionsPass",
                "timeout_ms": 15000
            }),
        )
        .await;
    assert_eq!(single_res["total"], json!(1), "{single_res}");
    assert_eq!(single_res["passed"], json!(1), "{single_res}");
    assert_eq!(single_res["failed"], json!(0), "{single_res}");
    assert_eq!(single_res["success"], json!(true), "{single_res}");

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_change_signature_and_parameter_quick_refactors_preserve_sibling_overloads() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/main/java/com/example/Service.java",
        r#"package com.example;

public class Service {
    public static String compute(int count, String label) {
        return label + ":" + count;
    }

    public static String compute(int count) {
        return "only:" + count;
    }
}
"#,
    );
    write_file(
        tmp.path(),
        "src/main/java/com/example/Caller.java",
        r#"package com.example;

public class Caller {
    public static String run() {
        String a = Service.compute(3, "hi");
        String b = Service.compute(7);
        return a + "/" + b;
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // Wait for full workspace indexing so cross-file overload resolution is ready.
    let _ = client
        .call_tool("hyperion_workspace_status", json!({ "wait_ready": true }))
        .await;

    // 1. Place cursor on parameter `label` (line 4, column 53) and check quick-refactor actions.
    let actions = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/java/com/example/Service.java",
                "line": 4,
                "column": 53,
                "kind": "refactor.rewrite.signature"
            }),
        )
        .await;
    let titles: Vec<&str> = actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        titles
            .iter()
            .any(|t| t.contains("Remove parameter 'label'") && t.contains("1 call site")),
        "expected Remove parameter quick-refactor with 1 call site, got: {titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t.contains("Swap parameter 'label' with 'count'") && t.contains("1 call site")),
        "expected Swap parameter quick-refactor with 1 call site, got: {titles:?}"
    );

    // 2. Apply Swap parameter via code action and verify overload safety across files.
    let swapped = client
        .call_tool(
            "hyperion_code_actions",
            json!({
                "file": "src/main/java/com/example/Service.java",
                "line": 4,
                "column": 53,
                "kind": "refactor.rewrite.signature",
                "action_title": "Swap parameter 'label' with 'count'",
                "apply": true
            }),
        )
        .await;
    assert_eq!(swapped["applied"], json!(true), "{swapped}");

    let service_after_swap =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Service.java"))
            .expect("read Service.java");
    let caller_after_swap =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Caller.java"))
            .expect("read Caller.java");
    assert!(
        service_after_swap.contains("public static String compute(String label, int count)"),
        "declaration should swap parameters:\n{service_after_swap}"
    );
    assert!(
        caller_after_swap.contains("Service.compute(\"hi\", 3)")
            && caller_after_swap.contains("Service.compute(7)"),
        "only the 2-arg call site should swap args, 1-arg overload untouched:\n{caller_after_swap}"
    );

    // 3. Apply `hyperion_change_signature` to rename, add a parameter, and update call site.
    let changed = client
        .call_tool(
            "hyperion_change_signature",
            json!({
                "file": "src/main/java/com/example/Service.java",
                "line": 4,
                "column": 26,
                "new_name": "formatEntry",
                "add_parameters": [{
                    "name": "uppercase",
                    "type": "boolean",
                    "default_value": "false"
                }],
                "apply": true
            }),
        )
        .await;
    assert_eq!(changed["applied"], json!(true), "{changed}");
    assert_eq!(changed["call_sites_updated"], json!(1), "{changed}");

    let service_final =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Service.java"))
            .expect("read Service.java");
    let caller_final =
        std::fs::read_to_string(tmp.path().join("src/main/java/com/example/Caller.java"))
            .expect("read Caller.java");
    assert!(
        service_final.contains(
            "public static String formatEntry(String label, int count, boolean uppercase)"
        ) && service_final.contains("public static String compute(int count)"),
        "only targeted overload should be reshaped:\n{service_final}"
    );
    assert!(
        caller_final.contains("Service.formatEntry(\"hi\", 3, false)")
            && caller_final.contains("Service.compute(7)"),
        "only targeted overload call site should be updated:\n{caller_final}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_debug_live_jvm_breakpoint_eval_hcr_and_restart_frame() {
    let has_jdk = std::process::Command::new("javac")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
        && std::process::Command::new("java")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
    if !has_jdk {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let java_rel = "DebugDemo.java";
    write_file(
        tmp.path(),
        java_rel,
        r#"public class DebugDemo {
    static int compute(int x) {
        int y = x + 1;
        return y;
    }

    public static void main(String[] args) {
        int result = compute(10);
        System.out.println("RESULT=" + result);
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Set breakpoint on `return y;` (line 4) before launching.
    let bp = client
        .call_tool(
            "hyperion_debug_breakpoint",
            json!({
                "action": "add",
                "file": java_rel,
                "line": 4
            }),
        )
        .await;
    assert!(bp["breakpoints"].is_object(), "{bp}");

    // 2. Launch the JVM under the headless DAP session.
    let started = client
        .call_tool(
            "hyperion_debug_start",
            json!({
                "file": java_rel,
                "wait_ms": 10000
            }),
        )
        .await;
    assert_eq!(started["state"], json!("stopped"), "{started}");

    // 3. Evaluate expression while paused in `compute(10)`.
    let eval_res = client
        .call_tool("hyperion_debug_eval", json!({ "expression": "x + y" }))
        .await;
    assert_eq!(eval_res["result"], json!("21"), "{eval_res}");

    // 4. Edit `DebugDemo.java` on disk so `compute(x)` adds 100 instead of 1,
    //    then Hot Code Replace + Drop Frame (`restart_frame: true`).
    write_file(
        tmp.path(),
        java_rel,
        r#"public class DebugDemo {
    static int compute(int x) {
        int y = x + 100;
        return y;
    }

    public static void main(String[] args) {
        int result = compute(10);
        System.out.println("RESULT=" + result);
    }
}
"#,
    );

    // Clear breakpoint before re-running so `continue` finishes directly.
    let _ = client
        .call_tool(
            "hyperion_debug_breakpoint",
            json!({ "action": "clear", "file": java_rel }),
        )
        .await;

    let reloaded = client
        .call_tool(
            "hyperion_debug_reload",
            json!({
                "file": java_rel,
                "restart_frame": true
            }),
        )
        .await;
    assert_eq!(
        reloaded["redefine"]["changedClasses"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "{reloaded}"
    );
    assert_eq!(
        reloaded["redefine"]["frame_restarted"],
        json!(true),
        "{reloaded}"
    );

    // 5. Continue to completion and confirm the hot-swapped bytecode produced RESULT=110!
    let finished = client
        .call_tool(
            "hyperion_debug_step",
            json!({
                "action": "continue",
                "wait_ms": 10000
            }),
        )
        .await;
    let output_text = finished["output"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|line| line["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    assert!(
        output_text.contains("RESULT=110"),
        "expected hot-reloaded RESULT=110 in debug output, got: {finished}"
    );

    let _ = client.call_tool("hyperion_debug_stop", json!({})).await;
    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_change_signature_kotlin_and_cross_language_java_call_sites() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_file(
        tmp.path(),
        "src/com/example/Calculator.kt",
        r#"package com.example

class Calculator {
    fun compute(first: Int, second: Int): Int {
        return first + second
    }

    fun demo(): Int {
        return compute(second = 2, first = 1)
    }
}
"#,
    );
    write_file(
        tmp.path(),
        "src/com/example/JavaCaller.java",
        r#"package com.example;

public class JavaCaller {
    public int call() {
        Calculator calc = new Calculator();
        return calc.compute(10, 20);
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;
    let _ = client
        .call_tool("hyperion_workspace_status", json!({ "wait_ready": true }))
        .await;

    let res = client
        .call_tool(
            "hyperion_change_signature",
            json!({
                "file": "src/com/example/Calculator.kt",
                "line": 4,
                "column": 10,
                "new_name": "combine",
                "rename_parameters": [{ "index": 0, "name": "lhs" }],
                "reorder_parameters": [1, 0],
                "add_parameters": [{
                    "name": "scale",
                    "type": "Int",
                    "default_value": "1",
                    "default_expr": "1"
                }],
                "apply": true
            }),
        )
        .await;
    assert_eq!(res["applied"], json!(true), "{res}");
    assert!(
        res["call_sites_updated"].as_u64().unwrap_or(0) >= 2,
        "expected both Kotlin and Java call sites updated, got: {res}"
    );

    let kt_final =
        std::fs::read_to_string(tmp.path().join("src/com/example/Calculator.kt")).expect("read kt");
    let java_final = std::fs::read_to_string(tmp.path().join("src/com/example/JavaCaller.java"))
        .expect("read java");

    assert!(
        kt_final.contains("fun combine(second: Int, lhs: Int, scale: Int = 1): Int"),
        "expected updated Kotlin declaration:\n{kt_final}"
    );
    assert!(
        kt_final.contains("combine(second = 2, lhs = 1, scale = 1)"),
        "expected updated Kotlin named-arg call site:\n{kt_final}"
    );
    assert!(
        java_final.contains("calc.combine(20, 10, 1)"),
        "expected updated Java cross-language call site:\n{java_final}"
    );

    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_debug_watchpoint_and_run_to_cursor() {
    let has_jdk = std::process::Command::new("javac")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
        && std::process::Command::new("java")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
    if !has_jdk {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let java_rel = "WatchDemo.java";
    write_file(
        tmp.path(),
        java_rel,
        r#"public class WatchDemo {
    int balance = 0;

    void run() {
        int a = 1;
        this.balance = 42;
        int b = this.balance + a;
        int c = b * 2;
        System.out.println("FINAL=" + c);
    }

    public static void main(String[] args) {
        new WatchDemo().run();
    }
}
"#,
    );

    let mut client = McpTestClient::start(tmp.path());
    client.initialize().await;

    // 1. Launch and stop at line 5 (`int a = 1;`).
    let started = client
        .call_tool(
            "hyperion_debug_start",
            json!({
                "file": java_rel,
                "breakpoints": [{ "file": java_rel, "line": 5 }],
                "wait_ms": 10000
            }),
        )
        .await;
    assert_eq!(started["state"], json!("stopped"), "{started}");
    assert!(started["deadlocks"].is_array(), "{started}");

    // 2. Install a write watchpoint on `this.balance`.
    let wp = client
        .call_tool(
            "hyperion_debug_watchpoint",
            json!({
                "action": "add",
                "target": "balance",
                "access_type": "write"
            }),
        )
        .await;
    assert_eq!(
        wp["verified_watchpoints"][0]["verified"],
        json!(true),
        "{wp}"
    );

    // 3. Continue -> should hit the field modification watchpoint on line 6 (`this.balance = 42;`).
    let stopped_on_wp = client
        .call_tool(
            "hyperion_debug_step",
            json!({
                "action": "continue",
                "wait_ms": 10000
            }),
        )
        .await;
    assert_eq!(stopped_on_wp["state"], json!("stopped"), "{stopped_on_wp}");
    assert_eq!(
        stopped_on_wp["reason"],
        json!("data breakpoint"),
        "{stopped_on_wp}"
    );
    assert_eq!(
        stopped_on_wp["stack_frames"][0]["line"],
        json!(6),
        "{stopped_on_wp}"
    );

    // 4. Clear watchpoints and run_to_cursor directly to line 9 (`System.out.println`).
    let cleared = client
        .call_tool("hyperion_debug_watchpoint", json!({ "action": "clear" }))
        .await;
    assert_eq!(cleared["cleared"], json!(1), "{cleared}");

    let at_cursor = client
        .call_tool(
            "hyperion_debug_step",
            json!({
                "action": "run_to_cursor",
                "file": java_rel,
                "line": 9,
                "wait_ms": 10000
            }),
        )
        .await;
    assert_eq!(at_cursor["state"], json!("stopped"), "{at_cursor}");
    assert_eq!(
        at_cursor["stack_frames"][0]["line"],
        json!(9),
        "{at_cursor}"
    );
    // One-shot temporary breakpoint must be cleaned up after stopping!
    let bps = at_cursor["breakpoints"][java_rel]
        .as_array()
        .expect("breakpoints array");
    assert!(
        bps.iter().all(|b| b["line"] != json!(9)),
        "temporary run_to_cursor breakpoint should have been removed: {at_cursor}"
    );

    let _ = client.call_tool("hyperion_debug_stop", json!({})).await;
    client.close().await;
}
