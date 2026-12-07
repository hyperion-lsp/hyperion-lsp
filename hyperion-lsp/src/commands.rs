// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! LSP command identifiers and parsing helpers.

use serde_json::Value;

pub const RUN_COMMAND: &str = "hyperion.run";
pub const RUN_TEST_COMMAND: &str = "hyperion.runTest";
pub const SHOW_IMPLEMENTATIONS_COMMAND: &str = "hyperion.showImplementations";
pub const RUN_CONFIGS_COMMAND: &str = "hyperion.runConfigurations";
pub const SAFE_DELETE_COMMAND: &str = "hyperion.safeDelete";
/// Re-read the Gradle/Maven model (and, when the user allowed it, re-run the
/// build tool to resolve classpaths).
pub const RELOAD_PROJECT_COMMAND: &str = "hyperion.reloadProject";
/// Resolve how to build and launch (or test) the entry point at a position.
pub const RESOLVE_LAUNCH_COMMAND: &str = "hyperion.resolveLaunch";
/// Execute an overload-safe Change Method Signature refactoring across all call sites.
pub const CHANGE_SIGNATURE_COMMAND: &str = "hyperion.changeSignature";
/// Discover and run all impacted tests in-process inside Hyperion's bytecode VM.
pub const RUN_IMPACTED_TESTS_COMMAND: &str = "hyperion.runImpactedTests";
/// Atomic proof-carrying verification: diagnostics + impacted tests + security delta.
pub const VERIFY_CHANGE_COMMAND: &str = "hyperion.verifyChange";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    /// "▶ Run" lens on a `public static void main(String[] args)` method.
    /// `uri` is the originating document, injected into the lens's command
    /// arguments by `handle_code_lens` (the `CodeLens`/`Command` payload
    /// itself only carries the class name).
    Run {
        class_name: Option<String>,
        uri: Option<String>,
    },
    /// "▶ Run Test" / "▶ Run Tests" lens on a JUnit / `kotlin.test` test
    /// method or test class. Runs in-process inside Hyperion's bytecode VM.
    RunTest {
        class_name: Option<String>,
        method_name: Option<String>,
        uri: Option<String>,
    },
    /// Discover and execute all tests impacted by editing `uri`.
    RunImpactedTests {
        uri: Option<String>,
        max_depth: Option<u32>,
        max_files: Option<u32>,
    },
    /// Run atomic change verification (diagnostics + impacted tests + security).
    VerifyChange {
        uri: Option<String>,
        include_security: bool,
        run_tests: bool,
    },
    ShowImplementations {
        class_name: Option<String>,
    },
    RunConfigurations,
    ReloadProject,
    /// `uri`, optional LSP `position` and `target` (`auto`/`main`/`test`).
    ResolveLaunch {
        uri: Option<String>,
        position: Option<(u32, u32)>,
        target: Option<String>,
    },
    SafeDelete {
        uri: Option<String>,
        line: Option<u32>,
        character: Option<u32>,
        version: Option<i32>,
    },
    ChangeSignature {
        uri: Option<String>,
        line: Option<u32>,
        character: Option<u32>,
        payload: Option<Value>,
    },
}

pub fn supported_commands() -> Vec<String> {
    vec![
        RUN_COMMAND.to_string(),
        RUN_TEST_COMMAND.to_string(),
        RUN_IMPACTED_TESTS_COMMAND.to_string(),
        VERIFY_CHANGE_COMMAND.to_string(),
        RUN_CONFIGS_COMMAND.to_string(),
        SAFE_DELETE_COMMAND.to_string(),
        RELOAD_PROJECT_COMMAND.to_string(),
        RESOLVE_LAUNCH_COMMAND.to_string(),
        CHANGE_SIGNATURE_COMMAND.to_string(),
    ]
}

pub fn parse_command(command: &str, args: Option<&[Value]>) -> Option<CommandAction> {
    match command {
        RUN_COMMAND => Some(CommandAction::Run {
            class_name: extract_arg_string(args, "className"),
            uri: extract_arg_string(args, "uri"),
        }),
        RUN_TEST_COMMAND => Some(CommandAction::RunTest {
            class_name: extract_arg_string(args, "className"),
            method_name: extract_arg_string(args, "methodName"),
            uri: extract_arg_string(args, "uri"),
        }),
        RUN_IMPACTED_TESTS_COMMAND => Some(CommandAction::RunImpactedTests {
            uri: extract_arg_string(args, "uri"),
            max_depth: extract_arg_u32(args, "maxDepth"),
            max_files: extract_arg_u32(args, "maxFiles"),
        }),
        VERIFY_CHANGE_COMMAND => Some(CommandAction::VerifyChange {
            uri: extract_arg_string(args, "uri"),
            include_security: extract_arg_bool(args, "includeSecurity").unwrap_or(true),
            run_tests: extract_arg_bool(args, "runTests").unwrap_or(true),
        }),
        SHOW_IMPLEMENTATIONS_COMMAND => Some(CommandAction::ShowImplementations {
            class_name: extract_arg_string(args, "className"),
        }),
        RUN_CONFIGS_COMMAND => Some(CommandAction::RunConfigurations),
        RELOAD_PROJECT_COMMAND => Some(CommandAction::ReloadProject),
        RESOLVE_LAUNCH_COMMAND => Some(CommandAction::ResolveLaunch {
            uri: extract_arg_string(args, "uri"),
            position: extract_position(args),
            target: extract_arg_string(args, "target"),
        }),
        SAFE_DELETE_COMMAND => Some(CommandAction::SafeDelete {
            uri: extract_arg_string(args, "uri"),
            line: extract_arg_u32(args, "line"),
            character: extract_arg_u32(args, "character"),
            version: extract_arg_i32(args, "version"),
        }),
        CHANGE_SIGNATURE_COMMAND => {
            let pos = extract_position(args);
            let line = pos.map(|p| p.0).or_else(|| extract_arg_u32(args, "line"));
            let character = pos
                .map(|p| p.1)
                .or_else(|| extract_arg_u32(args, "character"));
            Some(CommandAction::ChangeSignature {
                uri: extract_arg_string(args, "uri"),
                line,
                character,
                payload: args.and_then(|a| a.first().cloned()),
            })
        }
        _ => None,
    }
}

fn extract_position(args: Option<&[Value]>) -> Option<(u32, u32)> {
    let position = args?.first()?.as_object()?.get("position")?.as_object()?;
    let line = u32::try_from(position.get("line")?.as_u64()?).ok()?;
    let character = u32::try_from(position.get("character")?.as_u64()?).ok()?;
    Some((line, character))
}

fn extract_arg_u32(args: Option<&[Value]>, key: &str) -> Option<u32> {
    u32::try_from(args?.first()?.as_object()?.get(key)?.as_u64()?).ok()
}

fn extract_arg_i32(args: Option<&[Value]>, key: &str) -> Option<i32> {
    i32::try_from(args?.first()?.as_object()?.get(key)?.as_i64()?).ok()
}

fn extract_arg_string(args: Option<&[Value]>, key: &str) -> Option<String> {
    let obj = args?.first()?.as_object()?;
    obj.get(key)?.as_str().map(str::to_string)
}

fn extract_arg_bool(args: Option<&[Value]>, key: &str) -> Option<bool> {
    args?.first()?.as_object()?.get(key)?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_commands() {
        let commands = supported_commands();
        assert!(commands.contains(&RUN_COMMAND.to_string()));
        assert!(commands.contains(&RUN_TEST_COMMAND.to_string()));
        assert!(!commands.contains(&SHOW_IMPLEMENTATIONS_COMMAND.to_string()));
        assert!(commands.contains(&RUN_CONFIGS_COMMAND.to_string()));
        assert!(commands.contains(&SAFE_DELETE_COMMAND.to_string()));
        assert!(commands.contains(&RELOAD_PROJECT_COMMAND.to_string()));
        assert!(commands.contains(&RESOLVE_LAUNCH_COMMAND.to_string()));
        assert_eq!(
            parse_command(RELOAD_PROJECT_COMMAND, None),
            Some(CommandAction::ReloadProject)
        );
    }

    #[test]
    fn test_parse_run_test_command_extracts_class_method_and_uri() {
        let args = vec![serde_json::json!({
            "methodName": "testFoo",
            "className": "MyTest",
            "hasMain": false,
            "uri": "file:///workspace/MyTest.java",
        })];
        let parsed = parse_command(RUN_TEST_COMMAND, Some(&args));
        assert_eq!(
            parsed,
            Some(CommandAction::RunTest {
                class_name: Some("MyTest".to_string()),
                method_name: Some("testFoo".to_string()),
                uri: Some("file:///workspace/MyTest.java".to_string()),
            })
        );
    }

    #[test]
    fn test_parse_run_test_command_without_optional_fields() {
        let args = vec![serde_json::json!({ "methodName": "testFoo" })];
        let parsed = parse_command(RUN_TEST_COMMAND, Some(&args));
        assert_eq!(
            parsed,
            Some(CommandAction::RunTest {
                class_name: None,
                method_name: Some("testFoo".to_string()),
                uri: None,
            })
        );
    }

    #[test]
    fn test_parse_run_command() {
        let args = vec![serde_json::json!({
            "className": "Main",
            "uri": "file:///workspace/Main.java",
        })];
        let parsed = parse_command(RUN_COMMAND, Some(&args));
        assert_eq!(
            parsed,
            Some(CommandAction::Run {
                class_name: Some("Main".to_string()),
                uri: Some("file:///workspace/Main.java".to_string()),
            })
        );
    }

    #[test]
    fn test_parse_safe_delete_command() {
        let args = vec![serde_json::json!({
            "uri": "file:///workspace/Entity.java",
            "line": 4,
            "character": 12,
            "version": 7,
        })];
        assert_eq!(
            parse_command(SAFE_DELETE_COMMAND, Some(&args)),
            Some(CommandAction::SafeDelete {
                uri: Some("file:///workspace/Entity.java".to_string()),
                line: Some(4),
                character: Some(12),
                version: Some(7),
            })
        );
    }

    #[test]
    fn test_parse_show_implementations_command() {
        let args = vec![serde_json::json!({ "className": "MyInterface" })];
        let parsed = parse_command(SHOW_IMPLEMENTATIONS_COMMAND, Some(&args));
        assert_eq!(
            parsed,
            Some(CommandAction::ShowImplementations {
                class_name: Some("MyInterface".to_string())
            })
        );
    }

    #[test]
    fn test_parse_impacted_and_verify_commands() {
        let commands = supported_commands();
        assert!(commands.contains(&RUN_IMPACTED_TESTS_COMMAND.to_string()));
        assert!(commands.contains(&VERIFY_CHANGE_COMMAND.to_string()));

        let impacted_args = vec![serde_json::json!({
            "uri": "file:///workspace/Calc.java",
            "maxDepth": 3,
            "maxFiles": 12,
        })];
        assert_eq!(
            parse_command(RUN_IMPACTED_TESTS_COMMAND, Some(&impacted_args)),
            Some(CommandAction::RunImpactedTests {
                uri: Some("file:///workspace/Calc.java".to_string()),
                max_depth: Some(3),
                max_files: Some(12),
            })
        );

        let verify_args = vec![serde_json::json!({
            "uri": "file:///workspace/Calc.java",
            "includeSecurity": false,
            "runTests": true,
        })];
        assert_eq!(
            parse_command(VERIFY_CHANGE_COMMAND, Some(&verify_args)),
            Some(CommandAction::VerifyChange {
                uri: Some("file:///workspace/Calc.java".to_string()),
                include_security: false,
                run_tests: true,
            })
        );
    }
}
