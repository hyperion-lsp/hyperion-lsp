// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Centralized Spring Security `SecurityFilterChain` / `HttpSecurity` route policy parser.
//!
//! Real-world Spring Boot applications commonly enforce authentication and role-based
//! access control centrally in a `@Configuration` / `@EnableWebSecurity` class via
//! `HttpSecurity.authorizeHttpRequests(...)` (Spring Security 6 Lambda DSL, Kotlin DSL, or
//! legacy `authorizeRequests()` / `antMatchers(...)`), rather than repeating `@PreAuthorize`
//! on every controller method.
//!
//! This module extracts ordered authorization rules from workspace Java and Kotlin security
//! configuration files and correlates them with controller endpoint routes (`@RequestMapping`,
//! `@GetMapping`, `@PostMapping`, etc.) so `MissingAccessControlCheck` and `IdorCheck`
//! respect centralized policies instead of emitting false positives.

use hyperion_parser::syntax::{SyntaxKind, SyntaxNode};
use std::path::PathBuf;

/// Effective authorization requirement for an HTTP route matched by `SecurityFilterChain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAuthAction {
    /// Route explicitly allows unauthenticated access (`permitAll()` / `anonymous()`).
    PermitAll,
    /// Route is unconditionally denied (`denyAll()`).
    DenyAll,
    /// Route requires an authenticated principal (`authenticated()` / `fullyAuthenticated()`).
    Authenticated,
    /// Route requires specific role(s) (`hasRole(...)` / `hasAnyRole(...)`).
    HasRole(Vec<String>),
    /// Route requires specific authority/authorities (`hasAuthority(...)` / `hasAnyAuthority(...)`).
    HasAuthority(Vec<String>),
}

impl RouteAuthAction {
    /// Returns `true` if this rule enforces at least authentication (prevents unauthenticated access).
    #[must_use]
    pub const fn enforces_authentication(&self) -> bool {
        matches!(
            self,
            Self::Authenticated | Self::HasRole(_) | Self::HasAuthority(_) | Self::DenyAll
        )
    }

    /// Returns `true` if this rule restricts the route to privileged roles/authorities
    /// (e.g. `ADMIN`, `STAFF`, `OPERATOR`, `MANAGER`, or explicit `denyAll`).
    #[must_use]
    pub fn enforces_privileged_role(&self) -> bool {
        match self {
            Self::DenyAll => true,
            Self::HasRole(roles) | Self::HasAuthority(roles) => roles.iter().any(|r| {
                let upper = r.to_ascii_uppercase();
                upper.contains("ADMIN")
                    || upper.contains("SUPER")
                    || upper.contains("MANAGER")
                    || upper.contains("STAFF")
                    || upper.contains("OPERATOR")
                    || upper.contains("MODERATOR")
                    || upper.contains("INTERNAL")
                    || upper.contains("SYSTEM")
            }),
            Self::PermitAll | Self::Authenticated => false,
        }
    }
}

/// A single ordered authorization rule extracted from a `SecurityFilterChain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRouteRule {
    /// Optional HTTP method restriction (`GET`, `POST`, `PUT`, `DELETE`, `PATCH`). `None` = any method.
    pub http_method: Option<String>,
    /// Ant-style path patterns (empty when `anyRequest()`).
    pub patterns: Vec<String>,
    /// True if this rule comes from `anyRequest()` / `anyExchange()`.
    pub is_any_request: bool,
    /// Authorization action applied when matched.
    pub action: RouteAuthAction,
}

/// Aggregated Spring Security route policies discovered across a workspace.
#[derive(Debug, Default, Clone)]
pub struct SpringSecurityPolicy {
    pub rules: Vec<SecurityRouteRule>,
    pub config_files: Vec<PathBuf>,
}

impl SpringSecurityPolicy {
    /// Scan workspace Java and Kotlin files for Spring Security configuration classes and
    /// extract ordered route authorization rules.
    #[must_use]
    pub fn from_files(files: &[PathBuf]) -> Self {
        let mut policy = Self::default();

        for path in files {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext != "java" && ext != "kt" {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(path) else {
                continue;
            };
            if !looks_like_spring_security_config(&source) {
                continue;
            }
            let extracted = parse_security_rules(&source);
            if !extracted.is_empty() {
                policy.config_files.push(path.clone());
                policy.rules.extend(extracted);
            }
        }

        policy
    }

    /// Parse rules directly from a source string (useful for unit tests).
    #[must_use]
    pub fn from_source(source: &str) -> Self {
        Self {
            rules: parse_security_rules(source),
            config_files: Vec::new(),
        }
    }

    /// Returns `true` if no `SecurityFilterChain` rules were discovered.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Evaluate the first matching `SecurityFilterChain` rule for an HTTP method and route path
    /// (Spring Security evaluates matchers in declaration order, first match wins).
    #[must_use]
    pub fn authorization_for_route(
        &self,
        http_method: Option<&str>,
        route_path: &str,
    ) -> Option<&RouteAuthAction> {
        let norm_path = normalize_route_path(route_path);
        for rule in &self.rules {
            if let (Some(rule_m), Some(req_m)) = (rule.http_method.as_deref(), http_method) {
                if !rule_m.eq_ignore_ascii_case(req_m) {
                    continue;
                }
            } else if rule.http_method.is_some() && http_method.is_none() {
                // Method-scoped rule does not protect arbitrary methods when method is unknown.
                continue;
            }

            if rule.is_any_request
                || rule
                    .patterns
                    .iter()
                    .any(|pat| ant_path_matches(pat, &norm_path))
            {
                return Some(&rule.action);
            }
        }
        None
    }
}

fn looks_like_spring_security_config(source: &str) -> bool {
    source.contains("SecurityFilterChain")
        || source.contains("authorizeHttpRequests")
        || source.contains("authorizeRequests")
        || source.contains("authorizeExchange")
        || source.contains("WebSecurityConfigurerAdapter")
}

/// Extract ordered `SecurityRouteRule`s from Java or Kotlin Spring Security configuration text.
fn parse_security_rules(source: &str) -> Vec<SecurityRouteRule> {
    let mut rules = Vec::new();
    let stripped = strip_comments(source);

    // 1. Java / Spring Security 5 & 6 chained calls:
    //    .requestMatchers("/admin/**").hasRole("ADMIN")
    //    .requestMatchers(HttpMethod.POST, "/api/**").authenticated()
    //    .antMatchers("/public/**").permitAll()
    //    .anyRequest().authenticated()
    let matcher_tokens = [
        ("requestMatchers(", false),
        ("antMatchers(", false),
        ("mvcMatchers(", false),
        ("pathMatchers(", false),
        ("anyRequest(", true),
        ("anyExchange(", true),
    ];

    let mut cursor = 0usize;
    while cursor < stripped.len() {
        let mut next_match: Option<(usize, &str, bool)> = None;
        for &(tok, is_any) in &matcher_tokens {
            if let Some(rel) = stripped[cursor..].find(tok) {
                let abs = cursor + rel;
                if next_match.is_none_or(|(best, _, _)| abs < best) {
                    next_match = Some((abs, tok, is_any));
                }
            }
        }

        // Also check Kotlin Spring Security DSL: `authorize("/admin/**", hasRole("ADMIN"))`
        // or `authorize(anyRequest, authenticated)`.
        if let Some(rel) = stripped[cursor..].find("authorize(") {
            let abs = cursor + rel;
            let prev_char = stripped[..abs].chars().next_back();
            let valid_boundary =
                prev_char.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '.');
            if valid_boundary && next_match.is_none_or(|(best, _, _)| abs < best) {
                if let Some((args, end_pos)) =
                    extract_balanced_parens(&stripped, abs + "authorize(".len() - 1)
                {
                    if let Some(rule) = parse_kotlin_authorize_call(&args) {
                        rules.push(rule);
                    }
                    cursor = end_pos;
                    continue;
                }
            }
        }

        let Some((pos, tok, is_any)) = next_match else {
            break;
        };

        let open_paren = pos + tok.len() - 1;
        let Some((args_str, after_matcher)) = extract_balanced_parens(&stripped, open_paren) else {
            cursor = pos + tok.len();
            continue;
        };

        let (http_method, patterns) = if is_any {
            (None, Vec::new())
        } else {
            parse_matcher_args(&args_str)
        };

        // Parse the immediately chained `.action(...)` after the matcher call.
        let rest = stripped[after_matcher..].trim_start();
        if let Some(after_dot) = rest.strip_prefix('.') {
            if let Some((action, consumed)) = parse_chained_action(after_dot) {
                if is_any || !patterns.is_empty() {
                    rules.push(SecurityRouteRule {
                        http_method,
                        patterns,
                        is_any_request: is_any,
                        action,
                    });
                }
                let offset_in_stripped = stripped.len() - rest.len() + 1 + consumed;
                cursor = offset_in_stripped.max(after_matcher);
                continue;
            }
        }

        cursor = after_matcher;
    }

    rules
}

fn parse_kotlin_authorize_call(args: &str) -> Option<SecurityRouteRule> {
    // Examples:
    //   authorize("/admin/**", hasRole("ADMIN"))
    //   authorize(anyRequest, authenticated)
    //   authorize("/public/**", permitAll)
    let trimmed = args.trim();
    let is_any = trimmed.starts_with("anyRequest") || trimmed.starts_with("anyExchange");
    let patterns = if is_any {
        Vec::new()
    } else {
        extract_string_literals_before_action(trimmed)
    };
    let http_method = extract_http_method(trimmed);

    let action = if trimmed.contains("permitAll") || trimmed.contains("anonymous") {
        RouteAuthAction::PermitAll
    } else if trimmed.contains("denyAll") {
        RouteAuthAction::DenyAll
    } else if let Some(idx) = trimmed.find("hasAnyRole(") {
        let (inner, _) = extract_balanced_parens(trimmed, idx + "hasAnyRole".len())?;
        RouteAuthAction::HasRole(extract_all_string_literals(&inner))
    } else if let Some(idx) = trimmed.find("hasRole(") {
        let (inner, _) = extract_balanced_parens(trimmed, idx + "hasRole".len())?;
        RouteAuthAction::HasRole(extract_all_string_literals(&inner))
    } else if let Some(idx) = trimmed.find("hasAnyAuthority(") {
        let (inner, _) = extract_balanced_parens(trimmed, idx + "hasAnyAuthority".len())?;
        RouteAuthAction::HasAuthority(extract_all_string_literals(&inner))
    } else if let Some(idx) = trimmed.find("hasAuthority(") {
        let (inner, _) = extract_balanced_parens(trimmed, idx + "hasAuthority".len())?;
        RouteAuthAction::HasAuthority(extract_all_string_literals(&inner))
    } else if trimmed.contains("authenticated") || trimmed.contains("fullyAuthenticated") {
        RouteAuthAction::Authenticated
    } else {
        return None;
    };

    if is_any || !patterns.is_empty() {
        Some(SecurityRouteRule {
            http_method,
            patterns,
            is_any_request: is_any,
            action,
        })
    } else {
        None
    }
}

fn extract_string_literals_before_action(args: &str) -> Vec<String> {
    // Stop before `hasRole(` / `hasAuthority(` so role names aren't confused with path patterns.
    let cutoff = [
        "hasRole(",
        "hasAnyRole(",
        "hasAuthority(",
        "hasAnyAuthority(",
    ]
    .iter()
    .filter_map(|kw| args.find(kw))
    .min()
    .unwrap_or(args.len());
    extract_all_string_literals(&args[..cutoff])
}

fn parse_matcher_args(args: &str) -> (Option<String>, Vec<String>) {
    let http_method = extract_http_method(args);
    let patterns = extract_all_string_literals(args);
    (http_method, patterns)
}

fn extract_http_method(args: &str) -> Option<String> {
    for method in ["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"] {
        if args.contains(&format!("HttpMethod.{method}")) {
            return Some(method.to_string());
        }
    }
    None
}

fn parse_chained_action(after_dot: &str) -> Option<(RouteAuthAction, usize)> {
    let paren_idx = after_dot.find('(')?;
    let method_name = after_dot[..paren_idx].trim();
    if !method_name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let (inner, end_pos) = extract_balanced_parens(after_dot, paren_idx)?;
    let action = match method_name {
        "permitAll" | "anonymous" => RouteAuthAction::PermitAll,
        "denyAll" => RouteAuthAction::DenyAll,
        "authenticated" | "fullyAuthenticated" | "rememberMe" => RouteAuthAction::Authenticated,
        "hasRole" | "hasAnyRole" => RouteAuthAction::HasRole(extract_all_string_literals(&inner)),
        "hasAuthority" | "hasAnyAuthority" => {
            RouteAuthAction::HasAuthority(extract_all_string_literals(&inner))
        }
        _ => return None,
    };
    Some((action, end_pos))
}

/// Extract content inside balanced `(...)` starting at `open_idx`. Returns `(inner, index_after_close)`.
fn extract_balanced_parens(s: &str, open_idx: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_idx) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (rel, &b) in bytes[open_idx..].iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let close_idx = open_idx + rel;
                    return Some((s[open_idx + 1..close_idx].to_string(), close_idx + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_all_string_literals(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut val = String::new();
            let mut esc = false;
            for c in chars.by_ref() {
                if esc {
                    val.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            out.push(val);
        }
    }
    out
}

fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            let b = bytes[i];
            out.push(b as char);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn normalize_route_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let with_leading = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    let mut collapsed = String::with_capacity(with_leading.len());
    let mut prev_slash = false;
    for ch in with_leading.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    if collapsed.len() > 1 && collapsed.ends_with('/') {
        collapsed.pop();
    }
    collapsed
}

/// Match a Spring Ant-style route pattern (`/admin/**`, `/api/*/owners`, `/owners/{id}`)
/// against a concrete or template controller route path (`/admin/users/{id}`).
#[must_use]
pub fn ant_path_matches(pattern: &str, path: &str) -> bool {
    let p_norm = normalize_route_path(pattern);
    let t_norm = normalize_route_path(path);

    let p_segs: Vec<&str> = p_norm.split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> = t_norm.split('/').filter(|s| !s.is_empty()).collect();

    ant_segs_match(&p_segs, &t_segs)
}

fn ant_segs_match(p: &[&str], t: &[&str]) -> bool {
    match (p.first().copied(), t.first().copied()) {
        (None, None) => true,
        (Some("**"), _) => {
            // `**` matches zero or more path segments.
            ant_segs_match(&p[1..], t) || (!t.is_empty() && ant_segs_match(p, &t[1..]))
        }
        (Some(_), None) | (None, Some(_)) => false,
        (Some(p_seg), Some(t_seg)) => {
            segment_matches(p_seg, t_seg) && ant_segs_match(&p[1..], &t[1..])
        }
    }
}

fn segment_matches(pattern_seg: &str, target_seg: &str) -> bool {
    if pattern_seg == "*"
        || (pattern_seg.starts_with('{') && pattern_seg.ends_with('}'))
        || (target_seg.starts_with('{') && target_seg.ends_with('}'))
    {
        return true;
    }
    if pattern_seg.contains('*') {
        // Simple glob within a single segment (e.g. `*.html`).
        let parts: Vec<&str> = pattern_seg.split('*').collect();
        let mut rest = target_seg;
        for (idx, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            if idx == 0 {
                let Some(after) = rest.strip_prefix(part) else {
                    return false;
                };
                rest = after;
            } else if idx + 1 == parts.len() {
                return rest.ends_with(part);
            } else if let Some(pos) = rest.find(part) {
                rest = &rest[pos + part.len()..];
            } else {
                return false;
            }
        }
        true
    } else {
        pattern_seg == target_seg
    }
}

/// Extract `(Option<http_method>, full_route_path)` pairs for all Spring MVC endpoints
/// declared inside a Java class or method node.
#[must_use]
pub fn extract_java_endpoint_routes(node: &SyntaxNode) -> Vec<(Option<String>, String)> {
    let class_prefix = find_class_request_mapping_prefix(node).unwrap_or_default();
    let mut routes = Vec::new();

    if node.kind() == SyntaxKind::METHOD_DECL {
        collect_method_routes(node, &class_prefix, &mut routes);
    } else {
        for desc in node.descendants() {
            if desc.kind() == SyntaxKind::METHOD_DECL {
                collect_method_routes(&desc, &class_prefix, &mut routes);
            }
        }
    }

    routes
}

fn collect_decl_annotations(
    node: &SyntaxNode,
    body_start: Option<rowan::TextSize>,
) -> Vec<SyntaxNode> {
    let mut anns = Vec::new();
    if let Some(prev) = node.prev_sibling() {
        if prev.kind() == SyntaxKind::MODIFIER_LIST {
            for desc in prev.descendants() {
                if desc.kind() == SyntaxKind::ANNOTATION {
                    anns.push(desc);
                }
            }
        }
    }
    for desc in node.descendants() {
        if desc.kind() != SyntaxKind::ANNOTATION {
            continue;
        }
        if let Some(bs) = body_start {
            if desc.text_range().start() >= bs {
                continue;
            }
        }
        anns.push(desc);
    }
    anns
}

fn find_class_request_mapping_prefix(node: &SyntaxNode) -> Option<String> {
    let class_node = if node.kind() == SyntaxKind::CLASS_DECL {
        Some(node.clone())
    } else {
        let mut cur = node.parent();
        let mut found = None;
        while let Some(p) = cur {
            if p.kind() == SyntaxKind::CLASS_DECL {
                found = Some(p);
                break;
            }
            cur = p.parent();
        }
        found
    }?;

    // Inspect annotations directly on the class (outside the class body).
    let class_body_start = class_node
        .children_with_tokens()
        .filter_map(rowan::NodeOrToken::into_token)
        .find(|t| t.kind() == SyntaxKind::L_BRACE)
        .map(|b| b.text_range().start());

    for desc in collect_decl_annotations(&class_node, class_body_start) {
        let text = desc.text().to_string();
        if text.contains("RequestMapping") {
            if let Some(path) = extract_all_string_literals(&text).into_iter().next() {
                return Some(path);
            }
        }
    }
    None
}

fn collect_method_routes(
    method_node: &SyntaxNode,
    class_prefix: &str,
    out: &mut Vec<(Option<String>, String)>,
) {
    let body_start = method_node
        .children()
        .find(|c| c.kind() == SyntaxKind::BLOCK_STMT)
        .map(|b| b.text_range().start());

    for desc in collect_decl_annotations(method_node, body_start) {
        let text = desc.text().to_string();
        let http_method = if text.contains("GetMapping") {
            Some("GET".to_string())
        } else if text.contains("PostMapping") {
            Some("POST".to_string())
        } else if text.contains("PutMapping") {
            Some("PUT".to_string())
        } else if text.contains("DeleteMapping") {
            Some("DELETE".to_string())
        } else if text.contains("PatchMapping") {
            Some("PATCH".to_string())
        } else if text.contains("RequestMapping") {
            extract_request_method(&text)
        } else {
            continue;
        };

        let paths = extract_all_string_literals(&text);
        if paths.is_empty() {
            let combined = join_route_paths(class_prefix, "");
            out.push((http_method, combined));
        } else {
            for p in paths {
                let combined = join_route_paths(class_prefix, &p);
                out.push((http_method.clone(), combined));
            }
        }
    }
}

fn extract_request_method(ann_text: &str) -> Option<String> {
    for m in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
        if ann_text.contains(&format!("RequestMethod.{m}")) {
            return Some(m.to_string());
        }
    }
    None
}

fn join_route_paths(prefix: &str, suffix: &str) -> String {
    if prefix.is_empty() {
        normalize_route_path(suffix)
    } else if suffix.is_empty() {
        normalize_route_path(prefix)
    } else {
        normalize_route_path(&format!(
            "{}/{}",
            prefix.trim_end_matches('/'),
            suffix.trim_start_matches('/')
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spring_security_6_lambda_dsl_and_matches_ant_routes() {
        let cfg = r#"
            @Configuration
            @EnableWebSecurity
            public class SecurityConfig {
                @Bean
                public SecurityFilterChain securityFilterChain(HttpSecurity http) throws Exception {
                    return http
                        .authorizeHttpRequests(auth -> auth
                            .requestMatchers("/public/**", "/health").permitAll()
                            .requestMatchers("/admin/**").hasRole("ADMIN")
                            .requestMatchers(HttpMethod.POST, "/api/orders/**").authenticated()
                            .anyRequest().authenticated()
                        )
                        .build();
                }
            }
        "#;

        let policy = SpringSecurityPolicy::from_source(cfg);
        assert_eq!(policy.rules.len(), 4);

        assert_eq!(
            policy.authorization_for_route(Some("GET"), "/public/logo.png"),
            Some(&RouteAuthAction::PermitAll)
        );
        assert_eq!(
            policy.authorization_for_route(Some("GET"), "/admin/users/{id}"),
            Some(&RouteAuthAction::HasRole(vec!["ADMIN".to_string()]))
        );
        assert!(policy
            .authorization_for_route(Some("GET"), "/admin/users/{id}")
            .is_some_and(RouteAuthAction::enforces_privileged_role));
        assert_eq!(
            policy.authorization_for_route(Some("POST"), "/api/orders/{id}"),
            Some(&RouteAuthAction::Authenticated)
        );
        assert_eq!(
            policy.authorization_for_route(Some("GET"), "/api/profile/{userId}"),
            Some(&RouteAuthAction::Authenticated)
        );
    }

    #[test]
    fn parses_kotlin_spring_security_dsl() {
        let kt_cfg = r#"
            @Configuration
            class SecurityConfig {
                @Bean
                fun filterChain(http: HttpSecurity): SecurityFilterChain {
                    http {
                        authorizeHttpRequests {
                            authorize("/actuator/health", permitAll)
                            authorize("/internal/**", hasRole("ADMIN"))
                            authorize(anyRequest, authenticated)
                        }
                    }
                    return http.build()
                }
            }
        "#;

        let policy = SpringSecurityPolicy::from_source(kt_cfg);
        assert_eq!(policy.rules.len(), 3);
        assert_eq!(
            policy.authorization_for_route(Some("GET"), "/actuator/health"),
            Some(&RouteAuthAction::PermitAll)
        );
        assert_eq!(
            policy.authorization_for_route(Some("DELETE"), "/internal/accounts/{id}"),
            Some(&RouteAuthAction::HasRole(vec!["ADMIN".to_string()]))
        );
        assert_eq!(
            policy.authorization_for_route(Some("GET"), "/users/{id}"),
            Some(&RouteAuthAction::Authenticated)
        );
    }
}
