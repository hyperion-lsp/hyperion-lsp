// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: PolyForm-Shield-1.0.0

//! Maven profile activation evaluation.
//!
//! This module evaluates Maven profile activation conditions to determine
//! which profiles should be active based on the current environment.

use super::model::{MavenProfile, ProfileActivation};
use crate::io::read_utf8_file_bounded;
use std::collections::HashMap;
use std::path::Path;
use tracing::debug;

const MAX_JDK_RELEASE_BYTES: usize = 1024 * 1024;

/// Context for evaluating profile activation conditions
#[derive(Debug, Clone)]
pub struct ProfileActivationContext {
    /// Java version (e.g., "17.0.8", "11", "1.8")
    pub java_version: String,

    /// Operating system name (e.g., "Linux", "Windows", "Mac OS X")
    pub os_name: String,

    /// Operating system architecture (e.g., "x86_64", "aarch64")
    pub os_arch: String,

    /// Operating system version, as the JVM reports it in `os.version`.
    /// Empty when it cannot be determined on this platform.
    pub os_version: String,

    /// System and user properties
    pub properties: HashMap<String, String>,

    /// Base directory for file existence checks
    pub base_dir: std::path::PathBuf,
}

impl ProfileActivationContext {
    /// Create a new activation context with current system information
    pub fn new(base_dir: std::path::PathBuf) -> Self {
        let java_version = detect_java_version();
        let os_name = normalize_os_name(std::env::consts::OS);
        let os_arch = std::env::consts::ARCH.to_string();
        let os_version = detect_os_version();

        Self {
            java_version,
            os_name,
            os_arch,
            os_version,
            properties: HashMap::new(),
            base_dir,
        }
    }

    /// Set a property value
    pub fn set_property(&mut self, key: String, value: String) {
        self.properties.insert(key, value);
    }

    /// Get a property value
    pub fn get_property(&self, key: &str) -> Option<&String> {
        self.properties.get(key)
    }
}

/// The Java version Maven would see, detected once per process. Every
/// activation context needs it, and detecting it can start `java -version`.
fn detect_java_version() -> String {
    static JAVA_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    JAVA_VERSION
        .get_or_init(detect_java_version_uncached)
        .clone()
}

fn detect_java_version_uncached() -> String {
    // Try JAVA_HOME first
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        if let Some(version) = extract_java_version_from_home(&java_home) {
            return version;
        }
    }

    // Try java.version system property
    if let Ok(version) = std::env::var("java.version") {
        return version;
    }

    // Try JAVA_VERSION env var
    if let Ok(version) = std::env::var("JAVA_VERSION") {
        return version;
    }

    // Try running `java -version`
    if let Some(version) = detect_java_version_from_command() {
        return version;
    }

    // Default fallback
    debug!("Could not detect Java version, defaulting to 17");
    "17".to_string()
}

/// Extract Java version from JAVA_HOME/release file
fn extract_java_version_from_home(java_home: &str) -> Option<String> {
    let release_file = Path::new(java_home).join("release");

    if let Ok(content) = read_utf8_file_bounded(&release_file, MAX_JDK_RELEASE_BYTES) {
        // Parse release file for JAVA_VERSION="17.0.8"
        for line in content.lines() {
            if line.starts_with("JAVA_VERSION=") {
                let version = line
                    .trim_start_matches("JAVA_VERSION=")
                    .trim_matches('"')
                    .to_string();
                debug!("Detected Java version from JAVA_HOME/release: {}", version);
                return Some(version);
            }
        }
    }

    None
}

/// Detect Java version by running `java -version`
fn detect_java_version_from_command() -> Option<String> {
    use std::process::Command;

    if let Ok(output) = Command::new("java").arg("-version").output() {
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Parse output like: openjdk version "17.0.8" 2023-07-18
        for line in stderr.lines() {
            if line.contains("version") {
                if let Some(start) = line.find('"') {
                    if let Some(end) = line[start + 1..].find('"') {
                        let version = line[start + 1..start + 1 + end].to_string();
                        debug!("Detected Java version from java -version: {}", version);
                        return Some(version);
                    }
                }
            }
        }
    }

    None
}

/// Normalize OS name to match Maven conventions
/// Kernel release, which is what the JVM reports as `os.version` on Linux.
///
/// Other platforms return an empty string. The standard library does not expose
/// their `os.version`, and an unknown version never satisfies a positive
/// `<version>` condition.
fn detect_os_version() -> String {
    if std::env::consts::OS != "linux" {
        return String::new();
    }
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|release| release.trim().to_string())
        .unwrap_or_default()
}

fn normalize_os_name(os: &str) -> String {
    match os {
        "macos" => "Mac OS X".to_string(),
        "linux" => "Linux".to_string(),
        "windows" => "Windows".to_string(),
        other => other.to_string(),
    }
}

/// The first three numbers of a Java version, as Maven compares them in a
/// range: `1.8.0_292` is `[1, 8, 0]` and `21` is `[21, 0, 0]`. Characters
/// other than digits and separators are ignored, as Maven does. `None` for a
/// version with an empty part, such as `11.`.
fn java_version_numbers(version: &str) -> Option<[u64; 3]> {
    let digits: String = version
        .chars()
        .filter(|character| character.is_ascii_digit() || matches!(character, '.' | '-' | '_'))
        .collect();
    let mut numbers = [0; 3];
    if digits.is_empty() {
        return Some(numbers);
    }
    for (slot, part) in numbers.iter_mut().zip(digits.split(['.', '-', '_'])) {
        *slot = part.parse().ok()?;
    }
    Some(numbers)
}

/// Evaluates Maven profile activation conditions
pub struct ProfileEvaluator;

impl ProfileEvaluator {
    /// Evaluate the implicit conditions of one profile. Use `select_active`
    /// when applying profiles so `activeByDefault` has its POM-wide semantics.
    pub fn evaluate(profile: &MavenProfile, ctx: &ProfileActivationContext) -> bool {
        Self::evaluate_activation(&profile.activation, ctx)
    }

    /// Select profiles from one POM. Defaults apply only when none of that
    /// POM's profiles activates through its conditions, never across parents
    /// or sibling modules. A default can itself have implicit conditions.
    pub fn select_active<'a>(
        profiles: &'a [MavenProfile],
        ctx: &ProfileActivationContext,
    ) -> Vec<&'a MavenProfile> {
        let active: Vec<_> = profiles
            .iter()
            .filter(|profile| Self::evaluate(profile, ctx))
            .collect();
        if active.is_empty() {
            profiles
                .iter()
                .filter(|profile| profile.active_by_default)
                .collect()
        } else {
            active
        }
    }

    /// Evaluate a specific activation condition
    fn evaluate_activation(activation: &ProfileActivation, ctx: &ProfileActivationContext) -> bool {
        match activation {
            ProfileActivation::Never => false,
            ProfileActivation::Always => true,

            ProfileActivation::ByProperty { name, value } => {
                Self::evaluate_property(name, value.as_deref(), ctx)
            }

            ProfileActivation::ByOS {
                name,
                arch,
                version,
            } => Self::evaluate_os(name.as_deref(), arch.as_deref(), version.as_deref(), ctx),

            ProfileActivation::ByJDK(version_spec) => Self::evaluate_jdk(version_spec, ctx),

            ProfileActivation::ByFile { exists, missing } => {
                Self::evaluate_file(exists.as_deref(), missing.as_deref(), ctx)
            }

            ProfileActivation::All(conditions) => conditions
                .iter()
                .all(|cond| Self::evaluate_activation(cond, ctx)),
        }
    }

    /// Evaluate property-based activation like Maven's
    /// `PropertyProfileActivator`. With a value, the property must equal it,
    /// or differ from it when the value starts with `!`. Without one, the
    /// property must be set to something non-empty, or be unset or empty when
    /// the name starts with `!`.
    fn evaluate_property(name: &str, value: Option<&str>, ctx: &ProfileActivationContext) -> bool {
        let (name, unset) = match name.strip_prefix('!') {
            Some(name) => (name, true),
            None => (name, false),
        };
        if name.is_empty() {
            return false;
        }
        let actual = ctx.get_property(name).map(String::as_str);
        match value.filter(|value| !value.is_empty()) {
            Some(expected) => match expected.strip_prefix('!') {
                Some(expected) => actual != Some(expected),
                None => actual == Some(expected),
            },
            None => actual.is_some_and(|actual| !actual.is_empty()) != unset,
        }
    }

    /// Evaluate OS-based activation
    fn evaluate_os(
        name: Option<&str>,
        arch: Option<&str>,
        version: Option<&str>,
        ctx: &ProfileActivationContext,
    ) -> bool {
        let name_matches = if let Some(expected_name) = name {
            Self::os_name_matches(&ctx.os_name, expected_name)
        } else {
            true
        };

        let arch_matches = if let Some(expected_arch) = arch {
            Self::os_arch_matches(&ctx.os_arch, expected_arch)
        } else {
            true
        };

        let version_matches =
            version.is_none_or(|expected| Self::os_version_matches(&ctx.os_version, expected));

        name_matches && arch_matches && version_matches
    }

    /// Check an OS version the way Maven does: a literal comparison, with a leading
    /// `!` inverting the result. Maven does not treat the value as a pattern.
    ///
    /// Source: `OperatingSystemProfileActivator` in Maven 3.9.16,
    /// <https://maven.apache.org/ref/3.9.16/xref/org/apache/maven/profiles/activation/OperatingSystemProfileActivator.html>
    fn os_version_matches(actual: &str, expected: &str) -> bool {
        match expected.strip_prefix('!') {
            Some(negated) => actual != negated,
            None => !actual.is_empty() && actual == expected,
        }
    }

    /// Check an OS name like Maven: equal to `os.name` ignoring case, or
    /// different from it when the value starts with `!`. On macOS `os.name`
    /// is "Mac OS X", so `<name>mac</name>` does not match there.
    fn os_name_matches(actual: &str, expected: &str) -> bool {
        if let Some(negated) = expected.strip_prefix('!') {
            return !Self::os_name_matches(actual, negated);
        }
        let actual_lower = actual.to_lowercase();
        let expected_lower = expected.to_lowercase();
        // Windows reports a versioned name such as "Windows 11", which this
        // context only knows as "Windows".
        actual_lower == expected_lower
            || (actual_lower == "windows" && expected_lower.starts_with("windows"))
    }

    /// Check if OS architecture matches, or does not match after a `!`.
    fn os_arch_matches(actual: &str, expected: &str) -> bool {
        if let Some(negated) = expected.strip_prefix('!') {
            return !Self::os_arch_matches(actual, negated);
        }
        let actual_lower = actual.to_lowercase();
        let expected_lower = expected.to_lowercase();

        // Exact match
        if actual_lower == expected_lower {
            return true;
        }

        // Common aliases (amd64 = x86_64)
        if (expected_lower == "amd64" && actual_lower == "x86_64")
            || (expected_lower == "x86_64" && actual_lower == "amd64")
        {
            return true;
        }

        false
    }

    /// Evaluate JDK activation like Maven's `JdkVersionProfileActivator`: a
    /// range compares the first three numbers of the version, `!x` is "does
    /// not start with x", and anything else is "starts with".
    fn evaluate_jdk(version_spec: &str, ctx: &ProfileActivationContext) -> bool {
        let version_spec = version_spec.trim();
        let actual = ctx.java_version.as_str();
        if let Some(negated) = version_spec.strip_prefix('!') {
            return !actual.starts_with(negated);
        }
        if version_spec.starts_with('[') || version_spec.starts_with('(') {
            return Self::evaluate_version_range(version_spec, actual);
        }
        actual.starts_with(version_spec)
            // Kept from earlier releases: a bare `8` also selects a `1.8`
            // runtime, which Maven does not do.
            || (version_spec.bytes().all(|byte| byte.is_ascii_digit())
                && actual.strip_prefix("1.").is_some_and(|rest| {
                    rest.split('.').next() == Some(version_spec)
                }))
    }

    /// Evaluate a version range such as `[11,17)`, `(,1.8]` or `[21]`.
    fn evaluate_version_range(range: &str, actual_version: &str) -> bool {
        let range = range.trim();
        let inclusive_min = range.starts_with('[');
        let inclusive_max = range.ends_with(']');
        let Some(inner) = range
            .strip_prefix('[')
            .or_else(|| range.strip_prefix('('))
            .and_then(|inner| inner.strip_suffix(']').or_else(|| inner.strip_suffix(')')))
        else {
            return false;
        };
        // Like Maven, a single version such as `[17]` is a lower bound.
        let (min, max) = match inner.split_once(',') {
            Some((min, max)) => (min.trim(), max.trim()),
            None => (inner.trim(), ""),
        };
        if max.contains(',') || (min.is_empty() && max.is_empty()) {
            debug!("Invalid version range format: {}", range);
            return false;
        }
        let (Some(actual), Some(lower), Some(upper)) = (
            java_version_numbers(actual_version),
            java_version_numbers(min),
            java_version_numbers(max),
        ) else {
            debug!("Invalid version range format: {}", range);
            return false;
        };
        let above_min = min.is_empty() || actual > lower || (inclusive_min && actual == lower);
        let below_max = max.is_empty() || actual < upper || (inclusive_max && actual == upper);
        above_min && below_max
    }

    /// Evaluate file-based activation
    fn evaluate_file(
        exists: Option<&Path>,
        missing: Option<&Path>,
        ctx: &ProfileActivationContext,
    ) -> bool {
        let exists_matches = if let Some(path) = exists {
            let full_path = ctx.base_dir.join(path);
            full_path.exists()
        } else {
            true
        };

        let missing_matches = if let Some(path) = missing {
            let full_path = ctx.base_dir.join(path);
            !full_path.exists()
        } else {
            true
        };

        exists_matches && missing_matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(java_version: &str, os_name: &str) -> ProfileActivationContext {
        let mut context = ProfileActivationContext::new(std::env::temp_dir());
        context.java_version = java_version.to_string();
        context.os_name = os_name.to_string();
        context
    }

    fn jdk(spec: &str, java_version: &str) -> bool {
        ProfileEvaluator::evaluate_activation(
            &ProfileActivation::ByJDK(spec.to_string()),
            &context(java_version, "Linux"),
        )
    }

    #[test]
    fn jdk_conditions_compare_like_maven() {
        assert!(jdk("[1.8,11)", "1.8.0_292"));
        assert!(jdk("(,1.8]", "1.8.0_292"));
        assert!(!jdk("(,1.8]", "17.0.2"));
        assert!(jdk("[1.8,)", "17.0.2"));
        assert!(!jdk("[11,17)", "17.0.2"));
        assert!(jdk("[17]", "17.0.2"));
        assert!(jdk("!1.8", "17.0.2"));
        assert!(!jdk("!17", "17.0.2"));
        // Maven's plain condition is a string prefix, so `1` selects 17.
        assert!(jdk("1", "17.0.2"));
    }

    #[test]
    fn os_names_compare_like_maven() {
        let os = |name: &str, actual: &str| {
            ProfileEvaluator::evaluate_activation(
                &ProfileActivation::ByOS {
                    name: Some(name.to_string()),
                    arch: None,
                    version: None,
                },
                &context("21", actual),
            )
        };
        assert!(os("mac os x", "Mac OS X"));
        assert!(!os("mac", "Mac OS X"));
        assert!(os("!windows", "Mac OS X"));
        assert!(!os("!Linux", "Linux"));
    }

    #[test]
    fn property_conditions_support_negation() {
        let property = |name: &str, value: Option<&str>, set: Option<&str>| {
            let mut context = context("21", "Linux");
            if let Some(set) = set {
                context.set_property("flag".to_string(), set.to_string());
            }
            ProfileEvaluator::evaluate_activation(
                &ProfileActivation::ByProperty {
                    name: name.to_string(),
                    value: value.map(str::to_string),
                },
                &context,
            )
        };
        assert!(property("!flag", None, None));
        assert!(property("!flag", None, Some("")));
        assert!(!property("!flag", None, Some("on")));
        assert!(property("flag", Some("!on"), Some("off")));
        assert!(property("flag", Some("!on"), None));
        assert!(!property("flag", Some("!on"), Some("on")));
    }
}
