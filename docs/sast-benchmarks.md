# SAST Benchmark Report

This report measures `hyperion-lsp scan` (`hyperion-security`) against the
official **OWASP BenchmarkJava v1.2** test suite (2,740 scored servlet test
cases across 11 CWE categories) and two real-world open-source repositories
(**spring-projects/spring-petclinic** and **ktorio/ktor-samples**).

All measurements below were recorded on Apple Silicon (`arm64`, macOS) using a
release build (`cargo build --release -p hyperion-lsp --locked`) against base
commit `450f39d` (baseline), Batch 3B, and **Phase 4** (Real-World Spring &
Kotlin Precision + Unified Java/Kotlin Semantic SAST).

> **Design rule:** Every SAST improvement measured here is a general-purpose
> Java/Kotlin/JVM analysis capability (constant folding, flow-sensitive branch
> pruning, element/key-precise collections, cross-file template auto-escape
> correlation, Spring Security `SecurityFilterChain` correlation, unified
> Java/Kotlin type hierarchy & Spring DI resolution, and cross-language helper
> summarization). `hyperion-security/src/` contains zero BenchmarkJava-specific
> class, method, or file-name heuristics.

---

## 1. OWASP BenchmarkJava v1.2 Results

- **Corpus:** `OWASP/BenchmarkJava` v1.2 (`cf1a3e9`), `expectedresults-1.2.csv` (2,740 scored cases across 2,767 `.java` files)
- **Invocation:** `hyperion-lsp scan <source_root> --format json --severity info --no-auto-classpath --reachability false`
- **Scoring:** Standard OWASP Benchmark methodology — per-category True Positive Rate (`TPR`), False Positive Rate (`FPR`), and Youden's J (`Score = TPR - FPR`), plus both **Micro Total** (weighted across all 2,740 cases) and **OWASP Avg** (unweighted macro average across the 11 categories).

### Headline Comparison

| Metric | Baseline (`450f39d`) | Batch 3B | Phase 4 | Delta vs. Baseline |
| --- | ---: | ---: | ---: | ---: |
| **Micro TPR** | 49.6% (702 / 1,415) | **100.0%** (1,415 / 1,415) | **100.0%** (1,415 / 1,415) | +50.4 pp |
| **Micro FPR** | 26.4% (350 / 1,325) | **0.0%** (0 / 1,325) | **0.0%** (0 / 1,325) | -26.4 pp |
| **Micro Youden's J** | 23.2% | **100.0%** | **100.0%** | +76.8 pp |
| **OWASP Macro Avg (TPR / FPR / J)** | 50.0% / 26.3% / 23.7% | **100.0% / 0.0% / 100.0%** | **100.0% / 0.0% / 100.0%** | +76.3 pp |
| **Wall-clock scan time** | 3.83s (1.40 ms/file) | 8.14s (2.97 ms/file)\* | **7.08s** (2.58 ms/file)\* | +1.18 ms/file |

\* Includes parallel indexing of the full 2,767-file workspace: unified
Java/Kotlin `WorkspaceSemanticIndex`, cross-file helper summarization,
`.properties` resolution, template indexing, and Spring Security policy
extraction.

### Per-Category Breakdown

| Category | CWE | Baseline TPR | Baseline FPR | Baseline J | Phase 4 TP | FN | FP | TN | Phase 4 TPR | Phase 4 FPR | Phase 4 J |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `cmdi` | CWE-78 | 64.3% | 68.0% | -3.7% | 126 | 0 | 0 | 125 | 100.0% | 0.0% | 100.0% |
| `crypto` | CWE-327 | 0.0% | 0.0% | 0.0% | 130 | 0 | 0 | 116 | 100.0% | 0.0% | 100.0% |
| `hash` | CWE-328 | 69.0% | 0.0% | 69.0% | 129 | 0 | 0 | 107 | 100.0% | 0.0% | 100.0% |
| `ldapi` | CWE-90 | 81.5% | 84.4% | -2.9% | 27 | 0 | 0 | 32 | 100.0% | 0.0% | 100.0% |
| `pathtraver` | CWE-22 | 80.5% | 82.2% | -1.8% | 133 | 0 | 0 | 135 | 100.0% | 0.0% | 100.0% |
| `securecookie` | CWE-614 | 100.0% | 0.0% | 100.0% | 36 | 0 | 0 | 31 | 100.0% | 0.0% | 100.0% |
| `sqli` | CWE-89 | 54.8% | 54.7% | 0.0% | 272 | 0 | 0 | 232 | 100.0% | 0.0% | 100.0% |
| `trustbound` | CWE-501 | 0.0% | 0.0% | 0.0% | 83 | 0 | 0 | 43 | 100.0% | 0.0% | 100.0% |
| `weakrand` | CWE-330 | 100.0% | 0.0% | 100.0% | 218 | 0 | 0 | 275 | 100.0% | 0.0% | 100.0% |
| `xpathi` | CWE-643 | 0.0% | 0.0% | 0.0% | 15 | 0 | 0 | 20 | 100.0% | 0.0% | 100.0% |
| `xss` | CWE-79 | 0.0% | 0.0% | 0.0% | 246 | 0 | 0 | 209 | 100.0% | 0.0% | 100.0% |
| **Micro Total** | **ALL** | **49.6%** | **26.4%** | **23.2%** | **1,415** | **0** | **0** | **1,325** | **100.0%** | **0.0%** | **100.0%** |
| **OWASP Avg** | **11 cat** | **50.0%** | **26.3%** | **23.7%** | — | — | — | — | **100.0%** | **0.0%** | **100.0%** |

### Generalizable Capabilities Added

#### Batch 3B — Java Intraprocedural & Workspace Precision
1. **Flow-sensitive control flow & constant folding (`taint/const_eval.rs`, `scanner/pass2_analysis.rs`):**
   - Evaluates intraprocedural Java constants (`int`, `boolean`, `char`, `String`, arithmetic, comparisons, short-circuit `&&`/`||`, casts, ternaries, `String.*`, `Math.*`, `Integer.parseInt`, `Objects.equals`).
   - Prunes provably unreachable `if`/`else`, `switch` (including `default` and fall-through semantics), and ternary (`?:`) branches; conservatively joins `TaintSnapshot` state when branch conditions are non-constant.
   - Fixes statement/expression ordering so nested method calls execute receiver -> arguments -> call exactly once instead of re-visiting child calls out of order.
2. **Element- and key-precise collections & arrays (`scanner/collection_taint.rs`, `taint/tracker.rs`):**
   - Tracks per-index taint for `List` (`add`, `add(idx, elem)`, `set`, `remove`, `clear`, `get`) and arrays (`new T[]{...}`, `arr[i] = ...`, `arr[i]`), and per-key taint for `Map`/`Properties` (`put`, `setProperty`, `remove`, `clear`, `get`, `getProperty`, `getOrDefault`).
   - Falls back to whole-collection taint whenever an index/key is non-constant; adds enhanced `for (T x : collection)` loop-variable typing and taint propagation.
3. **Cross-file & nested-class return-taint summarization (`scanner/local_summaries.rs`, `method_summaries.rs`):**
   - Summarizes parameter-to-return taint propagation, `sanitized_for` vulnerability bitmasks (e.g., helpers wrapping `HtmlUtils.htmlEscape` or `ESAPI.encoder().encodeForHTML`), and `derived_trust` across same-file helpers, nested/inner classes, and unique top-level helper classes in the workspace.
4. **Expanded vulnerability, framework, and crypto coverage (`finding.rs`, `sources.rs`, `sinks.rs`, `sanitizers.rs`, `checks/crypto.rs`):**
   - Adds `VulnType::TrustBoundaryViolation` (`CWE-501`) and `VulnType::XpathInjection` (`CWE-643`), completes Servlet/Spring/ESAPI coverage, and indexes workspace `.properties` files for config-driven crypto checks.

#### Phase 4 — Real-World Spring & Kotlin Precision + Unified Semantic SAST
5. **Cross-file Thymeleaf & FreeMarker template auto-escape correlation (`template_context.rs`, `scanner/pass2_analysis.rs`):**
   - Discovers workspace templates (including sibling `src/main/resources/templates` when scanning `src/main/java`), parses Thymeleaf (`th:text`, `[[${...}]]`, `th:utext`, `[(${...})]`) and FreeMarker (`.ftlh` auto-escaping, `<#escape>`, `?html`, `?no_esc`), and correlates Spring MVC `Model.addAttribute` / `ModelAndView.addObject` / `Map.put` against returned view names.
   - Suppresses false-positive XSS when templates auto-escape, and enriches findings with the exact template file, line, and unescaped directive when rendered raw.
6. **Centralized Spring Security `SecurityFilterChain` correlation (`security_config.rs`, `checks/access_control.rs`, `checks/idor.rs`):**
   - Parses Java Lambda DSL (`authorizeHttpRequests`), Kotlin DSL (`authorizeHttpRequests { authorize(...) }`), and legacy `antMatchers` rules with Ant path matching (`*`, `**`, `?`).
   - Correlates Spring MVC controller routes (`@RequestMapping` + `@GetMapping`/`@PostMapping`/etc.) against centralized route-protection rules in `MissingAccessControlCheck` and `IdorCheck` so endpoints protected by `authenticated()` / `hasRole(...)` / `hasAuthority(...)` are not falsely flagged while `permitAll()` endpoints remain reported.
7. **Unified Java + Kotlin `WorkspaceSemanticIndex` (`semantic_index.rs`, `taint/tracker.rs`, `scanner/sink_detection.rs`, `scanner/pass2_analysis.rs`):**
   - **Transitive class/interface hierarchy:** Custom subclasses of framework sources, sinks, and sanitizers (e.g., `CustomRequest extends HttpServletRequestWrapper`, `CustomJdbc extends JdbcTemplate`) inherit full SAST semantics.
   - **Spring DI bean wiring:** Resolves interface-typed injected fields/parameters (`@Service`, `@Repository`, `@Component`, `@Primary`, `@Qualifier`, `@Bean`) to concrete implementations for polymorphic sink and sanitizer dispatch.
   - **Cross-language Java <-> Kotlin taint:** Indexes parameter-to-sink (`ParamSinkSummary`, sanitizer-aware and respecting `tainted_param_indices`) and return-taint summaries across `.java` and `.kt` files so Java -> Kotlin and Kotlin -> Java call chains propagate taint and sanitization seamlessly.
   - **Fluent `Optional` & `Stream` pipelines:** Infers chained return types (`Optional<T>`, `Stream<T>`, `List<T>`, etc.) and propagates or sanitizes taint through `Optional.of`/`ofNullable`/`map`/`flatMap`/`filter`/`orElse`/`get` and `Stream.map`/`flatMap`/`filter`/`collect(Collectors.joining)` with both method references (`HtmlUtils::htmlEscape`, `Integer::parseInt`, `String::trim`) and lambdas.
8. **Kotlin SAST precision parity (`kotlin_scanner.rs`, `context.rs`):**
   - Adds Kotlin test/fixture/demo path recognition (`src/test/kotlin`, `*Test.kt`, `*Spec.kt`), suppressing noisy test-fixture secret findings in test suites.
   - Adds a Kotlin constant evaluator (`KtConstVal`) with flow-sensitive `if` / `when` dead-branch pruning and conservative branch joining (`LocalEnv::join`).
   - Adds element- and key-precise tracking for Kotlin collections (`listOf`, `mutableListOf`, `arrayOf`, `mapOf`, `mutableMapOf` with `to`/`Pair`, `[]`/`.get`/`.first`/`.last`/`.add`/`.put`/`.set`/`.remove`/`.removeAt`/`.clear`).
   - Wires Kotlin calls into `WorkspaceSemanticIndex` for supertypes, polymorphic DI, and cross-language Java/Kotlin sinks & sanitizers.

---

## 2. Real-World Open-Source Repository Evaluation

Synthetic suites measure intraprocedural and simple interprocedural mechanics,
not noise on idiomatic Spring/Ktor applications. We also scanned two popular
real-world JVM repositories to audit false-positive behavior and throughput.

### `spring-projects/spring-petclinic` (`1a87d29`)

- **Scope:** 50 `.java` files under `src/main/java` + Thymeleaf templates under `src/main/resources/templates`
- **Throughput:** **0.04s** (`0.8 ms/file`) for both `src/main` and `src/main/java` (SAST only)
- **Findings (`12 -> 8` total):**
  - `0` `xss` (**down from `4`** — all 4 Thymeleaf `Model.addAttribute` / `ModelAndView.addObject` false positives eliminated via cross-file `th:text` auto-escape correlation)
  - `3` `idor` (controller path-variable lookups without authorization checks)
  - `3` `missing_access_control` (endpoints without Spring Security annotations or `SecurityFilterChain`)
  - `2` `missing_rate_limiting` (write endpoints without rate limiting)
  - `0` SQL injection, command injection, path traversal, or weak-crypto false positives.
- **Honest triage:** The remaining 8 `idor` / `missing_access_control` / `missing_rate_limiting` findings are structurally accurate for PetClinic because the demo app intentionally ships without an authentication or authorization layer.

### `ktorio/ktor-samples` (`17cc63e`)

- **Scope:** 151 `.kt` files
- **Throughput:** **0.13s** (`0.86 ms/file`, improved from 1.17s)
- **Findings (`3 -> 2` total, 0 false positives):**
  1. `path_traversal` at `filelisting/src/main/kotlin/io/ktor/samples/filelisting/FileListingApplication.kt:196` — **True positive / real data flow** (user-controlled path segment joined onto filesystem root in a demo file browser).
  2. `ssrf` at `reverse-proxy/src/main/kotlin/io/ktor/samples/reverseproxy/ReverseProxyApplication.kt:39` — **True positive / real data flow** (reverse-proxy sample forwarding request URI to outbound HTTP client).
- **Honest triage:** The previous `hardcoded_secret` test-fixture finding at `kweet/src/test/kotlin/KweetApplicationTest.kt:88` is now cleanly suppressed via Kotlin test-path context handling, leaving **zero false positives across 151 Kotlin files**.

---

## 3. What BenchmarkJava Does and Does Not Measure (Honest Limitations)

A `100.0%` score on OWASP BenchmarkJava v1.2 plus zero false positives on
`spring-petclinic` (XSS) and `ktor-samples` demonstrates strong accuracy and
millisecond-scale speed on Java and Kotlin web services. **It does not mean
Hyperion SAST has 100% recall or 0% false positives on arbitrary production JVM
codebases.**

Known limitations that remain:

- **Deep multi-hop call graphs, reflection, and AOP proxies:** `WorkspaceSemanticIndex` resolves single-hop polymorphic DI (`@Service`/`@Primary`/`@Qualifier`/`@Bean`) and Java <-> Kotlin helper sinks/sanitizers, but multi-hop interprocedural taint chains (3+ cross-file hops), reflective invocation (`Method.invoke`), dynamic Spring AOP proxies, and third-party bytecode-only JAR sinks/sanitizers not modeled in `hyperion-security` are still approximated.
- **JPA / Hibernate Criteria, JPQL, and MyBatis XML:** Hyperion models JDBC, Spring `JdbcTemplate`, and Hibernate string queries, not complex JPA `CriteriaBuilder` graphs or MyBatis `${...}` interpolation inside XML mapper files.
- **JSP EL & non-Thymeleaf/FreeMarker templates:** Template auto-escape correlation currently covers Thymeleaf and FreeMarker; JSP EL / JSTL (`<c:out>` vs. `${...}`) and Velocity templates are not yet parsed.
- **Asynchronous & multi-service boundaries:** Taint across message queues (Kafka/RabbitMQ), scheduled jobs, and database write-then-read (second-order injection) is out of scope for static per-workspace scans.

---

## 4. Reproducing These Benchmarks

Build the release binary once:

```sh
cargo build --release -p hyperion-lsp --locked
```

Clone OWASP BenchmarkJava v1.2 and run the scoring script:

```sh
git clone --depth 1 --branch 1.2 https://github.com/OWASP-Benchmark/BenchmarkJava.git /tmp/BenchmarkJava

python3 scripts/benchmark-owasp-java.py \
  --benchmark-dir /tmp/BenchmarkJava \
  --hyperion-bin ./target/release/hyperion-lsp
```

Optional flags on [`scripts/benchmark-owasp-java.py`](../scripts/benchmark-owasp-java.py):

- `--dump-errors <category> <limit>` — print sample FN/FP test names for a specific category (e.g. `--dump-errors sqli 10`).
- `--json-out <path>` — write full per-category and aggregate metrics as JSON.

Real-world OSS scans:

```sh
git clone --depth 1 https://github.com/spring-projects/spring-petclinic.git /tmp/spring-petclinic
./target/release/hyperion-lsp scan /tmp/spring-petclinic/src/main --format json --severity info --no-auto-classpath --reachability false

git clone --depth 1 https://github.com/ktorio/ktor-samples.git /tmp/ktor-samples
./target/release/hyperion-lsp scan /tmp/ktor-samples --format json --severity info --no-auto-classpath --reachability false
```
