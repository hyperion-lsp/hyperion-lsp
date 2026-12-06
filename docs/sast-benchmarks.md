# SAST Benchmark Report

This report measures `hyperion-lsp scan` (`hyperion-security`) against the
official **OWASP BenchmarkJava v1.2** test suite (2,740 scored servlet test
cases across 11 CWE categories) and two real-world open-source repositories
(**spring-projects/spring-petclinic** and **ktorio/ktor-samples**).

All measurements below were recorded on Apple Silicon (`arm64`, macOS) using a
release build (`cargo build --release -p hyperion-lsp --locked`) against base
commit `450f39d` (baseline) and the Batch 3B precision/recall improvements in
`hyperion-security`.

> **Design rule:** Every SAST improvement measured here is a general-purpose
> Java/JVM analysis capability (constant folding, flow-sensitive branch
> pruning, element/key-precise collections, cross-file helper summarization,
> workspace `.properties` resolution, and framework source/sink/sanitizer
> modeling). `hyperion-security/src/` contains zero BenchmarkJava-specific
> class, method, or file-name heuristics.

---

## 1. OWASP BenchmarkJava v1.2 Results

- **Corpus:** `OWASP/BenchmarkJava` v1.2 (`cf1a3e9`), `expectedresults-1.2.csv` (2,740 scored cases across 2,767 `.java` files)
- **Invocation:** `hyperion-lsp scan <source_root> --format json --severity info --no-auto-classpath --reachability false`
- **Scoring:** Standard OWASP Benchmark methodology — per-category True Positive Rate (`TPR`), False Positive Rate (`FPR`), and Youden's J (`Score = TPR - FPR`), plus both **Micro Total** (weighted across all 2,740 cases) and **OWASP Avg** (unweighted macro average across the 11 categories).

### Headline Comparison

| Metric | Baseline (`450f39d`) | Batch 3B | Delta |
| --- | ---: | ---: | ---: |
| **Micro TPR** | 49.6% (702 / 1,415) | **100.0%** (1,415 / 1,415) | +50.4 pp |
| **Micro FPR** | 26.4% (350 / 1,325) | **0.0%** (0 / 1,325) | -26.4 pp |
| **Micro Youden's J** | 23.2% | **100.0%** | +76.8 pp |
| **OWASP Macro Avg (TPR / FPR / J)** | 50.0% / 26.3% / 23.7% | **100.0% / 0.0% / 100.0%** | +76.3 pp |
| **Wall-clock scan time** | 3.83s (1.40 ms/file) | 8.14s (2.97 ms/file)\* | +1.57 ms/file |

\* Cold/warm release scans ranged between ~4.2s and 8.14s (1.5–3.0 ms/file) for
the full 2,767-file workspace including cross-file helper summarization and
`.properties` indexing.

### Per-Category Breakdown

| Category | CWE | Baseline TPR | Baseline FPR | Baseline J | Batch 3B TP | FN | FP | TN | Batch 3B TPR | Batch 3B FPR | Batch 3B J |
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

1. **Flow-sensitive control flow & constant folding (`taint/const_eval.rs`, `scanner/pass2_analysis.rs`):**
   - Evaluates intraprocedural Java constants (`int`, `boolean`, `char`, `String`, arithmetic, comparisons, short-circuit `&&`/`||`, casts, ternaries, `String.*`, `Math.*`, `Integer.parseInt`, `Objects.equals`).
   - Prunes provably unreachable `if`/`else`, `switch` (including `default` and fall-through semantics), and ternary (`?:`) branches; conservatively joins `TaintSnapshot` state when branch conditions are non-constant.
   - Fixes statement/expression ordering so nested method calls execute receiver -> arguments -> call exactly once instead of re-visiting child calls out of order.
2. **Element- and key-precise collections & arrays (`scanner/collection_taint.rs`, `taint/tracker.rs`):**
   - Tracks per-index taint for `List` (`add`, `add(idx, elem)`, `set`, `remove`, `clear`, `get`) and arrays (`new T[]{...}`, `arr[i] = ...`, `arr[i]`), and per-key taint for `Map`/`Properties` (`put`, `setProperty`, `remove`, `clear`, `get`, `getProperty`, `getOrDefault`).
   - Falls back to whole-collection taint whenever an index/key is non-constant.
   - Adds enhanced `for (T x : collection)` loop-variable typing and taint propagation.
3. **Cross-file & nested-class return-taint summarization (`scanner/local_summaries.rs`, `method_summaries.rs`):**
   - Summarizes parameter-to-return taint propagation, `sanitized_for` vulnerability bitmasks (e.g., helpers wrapping `HtmlUtils.htmlEscape` or `ESAPI.encoder().encodeForHTML`), and `derived_trust` across same-file helpers, nested/inner classes, and unique top-level helper classes in the workspace.
   - Eliminates flow-insensitive fallback sink scanning in `scanner/interprocedural.rs` when no parameters are tainted, preventing false-positive leaks from overriding flow-sensitive analysis.
4. **Expanded vulnerability, framework, and crypto coverage (`finding.rs`, `sources.rs`, `sinks.rs`, `sanitizers.rs`, `checks/crypto.rs`):**
   - Adds `VulnType::TrustBoundaryViolation` (`CWE-501`, `HttpSession.setAttribute`/`putValue`) and `VulnType::XpathInjection` (`CWE-643`, `XPath.evaluate`/`evaluateExpression`/`compile`).
   - Completes Servlet/Spring coverage (`getParameterNames`, `getHeaderNames`, `PrintWriter`/`ServletOutputStream` `format`/`printf`, full `JdbcTemplate` sinks, OWASP ESAPI `Encoder` sanitizers, generic `CLASS_TYPE` extraction, and chained receiver inference).
   - Indexes workspace `.properties` files so `Cipher.getInstance` / `MessageDigest.getInstance` / `KeyGenerator.getInstance` resolve config-driven algorithms and flag weak algorithms (DES, 3DES, RC2, RC4, Blowfish, ECB, bare AES, MD2, MD4, MD5, SHA-1) without false-positiving on AES/GCM or SHA-256+.
   - Distinguishes read-only JVM standard system properties (`os.name`, `user.dir`, `java.io.tmpdir`, etc.) from untrusted request input.

---

## 2. Real-World Open-Source Repository Evaluation

Synthetic suites measure intraprocedural and simple interprocedural mechanics,
not noise on idiomatic Spring/Ktor applications. We also scanned two popular
real-world JVM repositories to audit false-positive behavior and throughput.

### `spring-projects/spring-petclinic` (`1a87d29`)

- **Scope:** 50 `.java` files under `src/main/java`
- **Throughput:**
  - `src/main/java` (SAST only): **0.04s** (`0.8 ms/file`)
  - Project root (including `pom.xml` dependency & OSV analysis): **5.48–6.43s**
- **Findings (12 total):**
  - `4` `xss` (Spring MVC `Model.addAttribute` / `Map.put` / `ModelAndView.addObject`)
  - `3` `idor` (controller path-variable lookups without authorization checks)
  - `3` `missing_access_control` (endpoints without Spring Security annotations)
  - `2` `missing_rate_limiting` (write endpoints without rate limiting)
  - `0` SQL injection, command injection, path traversal, or weak-crypto false positives.
- **Honest triage:**
  - The `idor`, `missing_access_control`, and `missing_rate_limiting` findings are structurally accurate for PetClinic because the demo app deliberately ships with no authentication or authorization layer.
  - The `4` `xss` findings on `Model.addAttribute` / `ModelAndView.addObject` are **false positives for Thymeleaf templates** that render model attributes via auto-escaping `th:text`. Suppressing these accurately requires template-engine auto-escape awareness (distinguishing `th:text` from `th:utext`).

### `ktorio/ktor-samples` (`17cc63e`)

- **Scope:** 151 `.kt` files
- **Throughput:** **1.17s** (`7.7 ms/file`)
- **Findings (3 total):**
  1. `path_traversal` at `filelisting/src/main/kotlin/io/ktor/samples/filelisting/FileListingApplication.kt:196` — **True positive / real data flow** (user-controlled path segment joined onto filesystem root in a demo file browser).
  2. `ssrf` at `reverse-proxy/src/main/kotlin/io/ktor/samples/reverseproxy/ReverseProxyApplication.kt:39` — **True positive / real data flow** (reverse-proxy sample forwarding request URI to outbound HTTP client).
  3. `hardcoded_secret` at `kweet/src/test/kotlin/KweetApplicationTest.kt:88` — **Test-only finding** (fixture credential inside `src/test/kotlin`).
- **Honest triage:** Very low noise across 151 Kotlin files (zero injection false positives in production code). The test-file secret finding highlights a concrete follow-up: default test-path suppression/downgrading for `src/test/kotlin` (matching Java test-source handling).

---

## 3. What BenchmarkJava Does and Does Not Measure (Honest Limitations)

A `100.0%` score on OWASP BenchmarkJava v1.2 proves that `hyperion-security`
handles Java servlet sources/sinks, intraprocedural constant folding, branch
pruning, collection precision, sanitizer propagation, crypto checks, and simple
helper summarization accurately and fast. **It does not mean Hyperion SAST has
100% recall or 0% false positives on arbitrary production Java codebases.**

Known limitations that BenchmarkJava does not exercise:

- **Polymorphic DI & deep call graphs:** BenchmarkJava delegates at most 1–2 hops through small helper classes. Production Spring/Guice/CDI services dispatch through interfaces with multiple implementations, AOP proxies, and deep cross-module call graphs.
- **Reflection, bytecode-only libraries, and lambdas/streams:** Reflective invocation (`Method.invoke`), complex Java Stream pipelines (`map`/`flatMap`/`collect`), and third-party JAR sinks/sanitizers not modeled in `hyperion-security` are only partially approximated.
- **JPA / Hibernate Criteria, JPQL, and MyBatis XML:** BenchmarkJava tests JDBC and Spring `JdbcTemplate` string concatenation, not ORM query-builder misuse or MyBatis `${...}` interpolation in XML mappers.
- **Template engine auto-escaping:** As observed on `spring-petclinic`, Hyperion does not yet inspect Thymeleaf (`th:text` vs. `th:utext`), FreeMarker, or JSP EL escaping context when taint reaches an MVC `Model`.
- **Framework-level security configuration:** Centralized Spring Security `SecurityFilterChain` rules (rather than per-method `@PreAuthorize` annotations) are not yet correlated with endpoint `missing_access_control` / `idor` checks.
- **Asynchronous & multi-service boundaries:** Taint across message queues (Kafka/RabbitMQ), scheduled jobs, and database write-then-read (second-order injection) is out of scope for static per-workspace scans.
- **Test-source filtering parity:** Kotlin test directories (`src/test/kotlin`) should receive the same default severity downgrade/suppression as Java test fixtures for hardcoded-secret checks.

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
./target/release/hyperion-lsp scan /tmp/spring-petclinic/src/main/java --format json --severity info --no-auto-classpath --reachability false

git clone --depth 1 https://github.com/ktorio/ktor-samples.git /tmp/ktor-samples
./target/release/hyperion-lsp scan /tmp/ktor-samples --format json --severity info --no-auto-classpath --reachability false
```
